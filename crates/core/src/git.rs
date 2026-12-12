//! Thin wrapper around the `git` command line tool.
//!
//! Each source gets its own cache directory:
//!
//! ```text
//! <cache>/<source>/git          bare repository configured as a partial clone
//! <cache>/<source>/pins         commits fetched so far, one hash per line
//! <cache>/<source>/stage        scratch work tree used by the sparse-checkout backend
//! <cache>/<source>/stage.index  index file that belongs to the scratch work tree
//! ```
//!
//! The repository is never cloned: only the requested commit (depth 1, without blobs) is fetched.
//! File contents are downloaded later, in one batch, and only for the files that really change.

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use crate::error::{Error, Result};
use crate::object::{HashAlgo, ObjectId};
use crate::paths;

const REMOTE: &str = "origin";
const PINS_FILE: &str = "pins";

/// Kind of a tree entry as far as this tool is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
	/// Regular file.
	File { executable: bool },
	/// Symbolic link; the blob content is the link target.
	Symlink,
	/// Gitlink (submodule); it cannot be extracted.
	Submodule,
}

/// One blob-like entry of a recursively listed tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeEntry {
	/// Path relative to the repository root.
	pub path: String,
	pub kind: EntryKind,
	pub id: ObjectId,
}

/// Cache repository of a single source.
#[derive(Debug)]
pub struct GitRepo {
	algo: HashAlgo,
	git_dir: PathBuf,
	pins_file: PathBuf,
	stage_dir: PathBuf,
	stage_index: PathBuf,
}

impl GitRepo {
	/// Opens the cache repository in `dir`, creating and configuring it when necessary.
	///
	/// A new repository gets the object format of the remote: the format of `pinned` when a
	/// commit is given, otherwise the one advertised by the remote itself.
	pub fn open(dir: &Path, url: &str, pinned: Option<&ObjectId>) -> Result<Self> {
		let dir = std::path::absolute(dir).map_err(Error::io(dir))?;
		fs::create_dir_all(&dir).map_err(Error::io(&dir))?;

		let git_dir = dir.join("git");
		if !git_dir.join("HEAD").is_file() {
			let algo = match pinned {
				Some(commit) => commit.algo(),
				None => detect_remote_algo(url)?,
			};
			let mut command = Command::new("git");
			command
				.args(["init", "--bare", "--quiet"])
				.arg(format!("--object-format={}", algo.git_name()))
				.arg(&git_dir);
			run_command(command, "init --bare", None)?;
		}

		let mut repo = Self {
			algo: HashAlgo::Sha1,
			git_dir,
			pins_file: dir.join(PINS_FILE),
			stage_dir: dir.join("stage"),
			stage_index: dir.join("stage.index"),
		};
		repo.algo = repo.read_algo()?;
		repo.configure(url)?;
		Ok(repo)
	}

	/// Hash algorithm of the cache repository.
	pub fn algo(&self) -> HashAlgo {
		self.algo
	}

	fn read_algo(&self) -> Result<HashAlgo> {
		let output = self.run(&[
			"config",
			"--default",
			"sha1",
			"--get",
			"extensions.objectformat",
		])?;
		match String::from_utf8_lossy(&output).trim() {
			"sha256" => Ok(HashAlgo::Sha256),
			_ => Ok(HashAlgo::Sha1),
		}
	}

	fn configure(&self, url: &str) -> Result<()> {
		let settings = [
			("core.repositoryformatversion", "1"),
			("extensions.partialclone", REMOTE),
			("remote.origin.url", url),
			("remote.origin.promisor", "true"),
			("remote.origin.partialclonefilter", "blob:none"),
			// Fetched commits are not referenced by any ref, so they must never be collected.
			("gc.auto", "0"),
		];
		for (key, value) in settings {
			self.run(&["config", key, value])?;
		}
		Ok(())
	}

	fn command(&self) -> Command {
		let mut command = Command::new("git");
		command
			.arg("--git-dir")
			.arg(&self.git_dir)
			.env("GIT_LITERAL_PATHSPECS", "1");
		command
	}

	fn run(&self, args: &[&str]) -> Result<Vec<u8>> {
		let mut command = self.command();
		command.args(args);
		run_command(command, &args.join(" "), None)
	}

	/// Fetches `revision` (branch, tag or `HEAD`) with depth 1 and no blobs and returns its commit.
	pub fn fetch_revision(&self, revision: &str) -> Result<ObjectId> {
		self.fetch_shallow(revision)?;
		let output = self.run(&["rev-parse", "--verify", "FETCH_HEAD^{commit}"])?;
		let commit = ObjectId::parse(&String::from_utf8_lossy(&output))?;
		self.pin(&commit)?;
		Ok(commit)
	}

	/// Makes sure that `commit` (with its trees, without blobs) is available locally.
	pub fn ensure_commit(&self, commit: &ObjectId) -> Result<()> {
		if commit.algo() != self.algo {
			return Err(Error::ObjectFormatMismatch(
				self.git_dir.display().to_string(),
			));
		}
		if self.is_pinned(commit)? {
			return Ok(());
		}
		self.fetch_shallow(commit.as_str())?;
		self.pin(commit)
	}

	fn fetch_shallow(&self, what: &str) -> Result<()> {
		self
			.run(&[
				"fetch",
				"--no-tags",
				"--depth=1",
				"--filter=blob:none",
				REMOTE,
				what,
			])
			.map(drop)
	}

	fn pinned_commits(&self) -> Result<String> {
		match fs::read_to_string(&self.pins_file) {
			Ok(text) => Ok(text),
			Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
			Err(error) => Err(Error::io(&self.pins_file)(error)),
		}
	}

	/// Records that `commit` (with its trees) is cached. Refs are deliberately not used: a ref
	/// to a shallow commit breaks git's connectivity check when blobs are fetched later.
	fn pin(&self, commit: &ObjectId) -> Result<()> {
		if self.is_pinned(commit)? {
			return Ok(());
		}
		let mut file = fs::OpenOptions::new()
			.create(true)
			.append(true)
			.open(&self.pins_file)
			.map_err(Error::io(&self.pins_file))?;
		writeln!(file, "{commit}").map_err(Error::io(&self.pins_file))
	}

	fn is_pinned(&self, commit: &ObjectId) -> Result<bool> {
		Ok(
			self
				.pinned_commits()?
				.lines()
				.any(|line| line == commit.as_str()),
		)
	}

	/// Lists all non-directory entries at or below `path` (empty string lists the whole tree).
	pub fn list_tree(&self, commit: &ObjectId, path: &str) -> Result<Vec<TreeEntry>> {
		let mut args = vec!["ls-tree", "-r", "-z", "--full-tree", commit.as_str()];
		if !path.is_empty() {
			args.push("--");
			args.push(path);
		}
		let output = self.run(&args)?;
		parse_ls_tree(&output, path)
	}

	/// Downloads the given blobs in a single request.
	pub fn fetch_blobs(&self, ids: &[ObjectId]) -> Result<()> {
		if ids.is_empty() {
			return Ok(());
		}
		let input: String = ids.iter().map(|id| format!("{id}\n")).collect();
		let mut command = self.command();
		command.args([
			"fetch",
			REMOTE,
			"--no-tags",
			"--no-write-fetch-head",
			"--recurse-submodules=no",
			"--filter=blob:none",
			"--stdin",
		]);
		run_command(command, "fetch (blobs)", Some(input.as_bytes())).map(drop)
	}

	/// Starts a long-living `git cat-file --batch` process for reading blob contents.
	pub fn blob_reader(&self) -> Result<BlobReader> {
		let mut child = self
			.command()
			.args(["cat-file", "--batch"])
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::inherit())
			.spawn()
			.map_err(Error::GitIo)?;
		match (child.stdin.take(), child.stdout.take()) {
			(Some(stdin), Some(stdout)) => Ok(BlobReader {
				child,
				stdin: Some(stdin),
				stdout: BufReader::new(stdout),
			}),
			_ => Err(Error::GitOutput("cannot capture cat-file pipes".to_owned())),
		}
	}

	/// Materializes exactly the files matching `patterns` of `commit` in the scratch work tree
	/// and returns its location. Patterns use the non-cone `sparse-checkout` syntax.
	pub fn checkout_sparse(&self, commit: &ObjectId, patterns: &[String]) -> Result<&Path> {
		fs::create_dir_all(&self.stage_dir).map_err(Error::io(&self.stage_dir))?;

		let input = patterns.join("\n") + "\n";
		let set = self.stage_command(&["sparse-checkout", "set", "--no-cone", "--stdin"]);
		run_command(set, "sparse-checkout set", Some(input.as_bytes()))?;

		let read_tree = self.stage_command(&["read-tree", "-u", "--reset", commit.as_str()]);
		run_command(read_tree, "read-tree -u --reset", None)?;
		Ok(&self.stage_dir)
	}

	fn stage_command(&self, args: &[&str]) -> Command {
		let mut command = self.command();
		command
			.current_dir(&self.stage_dir)
			.env("GIT_WORK_TREE", &self.stage_dir)
			.env("GIT_INDEX_FILE", &self.stage_index)
			.args(args);
		command
	}
}

/// Persistent `git cat-file --batch` session.
#[derive(Debug)]
pub struct BlobReader {
	child: Child,
	stdin: Option<ChildStdin>,
	stdout: BufReader<ChildStdout>,
}

impl BlobReader {
	/// Streams the content of blob `id` into `out`.
	pub fn read_into<W: Write>(&mut self, id: &ObjectId, out: &mut W) -> Result<()> {
		let stdin = self
			.stdin
			.as_mut()
			.ok_or_else(|| Error::GitOutput("blob reader is already closed".to_owned()))?;
		writeln!(stdin, "{id}")
			.and_then(|()| stdin.flush())
			.map_err(Error::GitIo)?;

		let mut header = String::new();
		self.stdout.read_line(&mut header).map_err(Error::GitIo)?;
		let size = parse_batch_header(&header, id)?;

		let copied = io::copy(&mut (&mut self.stdout).take(size), out).map_err(Error::GitIo)?;
		if copied != size {
			return Err(Error::GitOutput(format!(
				"blob {id} is truncated: expected {size} bytes, got {copied}"
			)));
		}
		let mut newline = [0u8; 1];
		self.stdout.read_exact(&mut newline).map_err(Error::GitIo)
	}
}

impl Drop for BlobReader {
	fn drop(&mut self) {
		// Closing stdin lets `cat-file` terminate; then the child is reaped.
		self.stdin.take();
		if let Err(error) = self.child.wait() {
			log::debug!("cannot reap git cat-file: {error}");
		}
	}
}

fn parse_batch_header(header: &str, id: &ObjectId) -> Result<u64> {
	let mut fields = header.split_whitespace();
	match (fields.next(), fields.next(), fields.next()) {
		(Some(_), Some("missing"), _) => Err(Error::ObjectMissing(id.to_string())),
		(Some(_), Some("blob"), Some(size)) => size
			.parse()
			.map_err(|_| Error::GitOutput(format!("bad object size in '{}'", header.trim()))),
		_ => Err(Error::GitOutput(format!(
			"unexpected cat-file header '{}'",
			header.trim()
		))),
	}
}

/// Runs a prepared command, optionally feeding `input` to stdin, and returns its stdout.
fn run_command(mut command: Command, label: &str, input: Option<&[u8]>) -> Result<Vec<u8>> {
	command
		.stdin(if input.is_some() {
			Stdio::piped()
		} else {
			Stdio::null()
		})
		.stdout(Stdio::piped())
		.stderr(Stdio::piped());
	log::debug!("running git {label}");

	let mut child = command.spawn().map_err(Error::GitIo)?;
	// A write error is only reported when git itself succeeded; otherwise git's own message is
	// more useful than a broken pipe.
	let write_result = match (input, child.stdin.take()) {
		(Some(data), Some(mut stdin)) => stdin.write_all(data),
		_ => Ok(()),
	};
	let output = child.wait_with_output().map_err(Error::GitIo)?;

	if !output.status.success() {
		return Err(Error::Git {
			command: label.to_owned(),
			status: output.status.to_string(),
			stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
		});
	}
	write_result.map_err(Error::GitIo)?;
	Ok(output.stdout)
}

/// Hashes a project file as Git would hash it on check-in, using the source repository's
/// object format. Attribute lookup is rooted at the project, not at the cache repository.
pub fn hash_local_file(root: &Path, rel: &str, path: &Path, algo: HashAlgo) -> Result<ObjectId> {
	let mut command = Command::new("git");
	command
		.arg("--git-dir")
		.arg(root.join(".git"))
		.arg("--work-tree")
		.arg(root)
		.args([
			"-c",
			&format!("extensions.objectformat={}", algo.git_name()),
		])
		.args(["hash-object", "--path"])
		.arg(rel)
		.arg(path);
	let output = run_command(command, "hash-object", None)?;
	ObjectId::parse(&String::from_utf8_lossy(&output))
}

/// Asks the remote which object format it uses; an empty repository is assumed to be SHA-1.
fn detect_remote_algo(url: &str) -> Result<HashAlgo> {
	for pattern in [Some("HEAD"), None] {
		let mut command = Command::new("git");
		command.arg("ls-remote").arg(url);
		if let Some(pattern) = pattern {
			command.arg(pattern);
		}
		let output = run_command(command, "ls-remote", None)?;
		let text = String::from_utf8_lossy(&output);
		if let Some(first) = text.split_whitespace().next() {
			return HashAlgo::from_hex_len(first.len())
				.ok_or_else(|| Error::GitOutput(format!("unexpected ls-remote hash '{first}'")));
		}
	}
	Ok(HashAlgo::Sha1)
}

/// Parses the NUL-separated output of `git ls-tree -r -z`.
pub(crate) fn parse_ls_tree(raw: &[u8], remote: &str) -> Result<Vec<TreeEntry>> {
	let mut entries = Vec::new();
	for record in raw.split(|byte| *byte == 0).filter(|r| !r.is_empty()) {
		let Some(tab) = record.iter().position(|byte| *byte == b'\t') else {
			return Err(Error::GitOutput("ls-tree record without a tab".to_owned()));
		};
		let (meta, name) = record.split_at(tab);
		let name = name.get(1..).unwrap_or_default();

		let meta = std::str::from_utf8(meta)
			.map_err(|_| Error::GitOutput("ls-tree metadata is not UTF-8".to_owned()))?;
		let mut fields = meta.split(' ');
		let (Some(mode), Some(_kind), Some(id), None) =
			(fields.next(), fields.next(), fields.next(), fields.next())
		else {
			return Err(Error::GitOutput(format!(
				"malformed ls-tree record '{meta}'"
			)));
		};

		let Ok(path) = std::str::from_utf8(name) else {
			log::warn!(
				"skipping an entry with a non-UTF-8 path: {}",
				String::from_utf8_lossy(name)
			);
			continue;
		};
		if !paths::is_under(path, remote) {
			continue;
		}
		paths::check_repo_path(path)?;

		let kind = match mode {
			"100644" | "100664" => EntryKind::File { executable: false },
			"100755" => EntryKind::File { executable: true },
			"120000" => EntryKind::Symlink,
			"160000" => EntryKind::Submodule,
			other => {
				return Err(Error::GitOutput(format!(
					"unsupported mode {other} for '{path}'"
				)));
			}
		};
		entries.push(TreeEntry {
			path: path.to_owned(),
			kind,
			id: ObjectId::parse(id)?,
		});
	}
	Ok(entries)
}

#[cfg(test)]
mod tests {
	use super::*;

	const ID_A: &str = "78981922613b2afb6025042ff6bd878ac1994e85";
	const ID_B: &str = "8d14cbf983b3fad683171c9418998d9f68340823";

	#[test]
	fn parses_ls_tree_output() {
		let raw = format!(
			"100755 blob {ID_A}\tsrc/a.txt\0120000 blob {ID_B}\tsrc/link\0160000 commit {ID_A}\tsrc/mod\0100644 blob {ID_A}\tsrcfoo\0"
		);
		let entries = parse_ls_tree(raw.as_bytes(), "src").unwrap();
		let summary: Vec<_> = entries.iter().map(|e| (e.path.as_str(), e.kind)).collect();
		assert_eq!(
			summary,
			vec![
				("src/a.txt", EntryKind::File { executable: true }),
				("src/link", EntryKind::Symlink),
				("src/mod", EntryKind::Submodule),
			]
		);
	}

	#[test]
	fn rejects_dangerous_repository_paths() {
		let raw = format!("100644 blob {ID_A}\t.git/hooks/pre-commit\0");
		assert!(parse_ls_tree(raw.as_bytes(), "").is_err());
	}

	#[test]
	fn parses_batch_headers() {
		let id = ObjectId::parse(ID_A).unwrap();
		assert_eq!(
			parse_batch_header(&format!("{ID_A} blob 12\n"), &id).unwrap(),
			12
		);
		assert!(matches!(
			parse_batch_header(&format!("{ID_A} missing\n"), &id),
			Err(Error::ObjectMissing(_))
		));
		assert!(parse_batch_header("garbage\n", &id).is_err());
	}
}
