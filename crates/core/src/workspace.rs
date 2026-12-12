//! Access to the local project directory: inspection, atomic writes and removals.
//!
//! Every path is a normalized `/`-separated string relative to the project root. Files are
//! written to a temporary sibling and renamed into place, so a symlink or file at the destination
//! is replaced itself and never followed. Directories that are symlinks are never traversed.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::git::{EntryKind, hash_local_file};
use crate::object::{HashAlgo, ObjectId, blob_id, blob_id_from_reader};
use crate::paths;

/// State of a local path as seen by the planner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalState {
	/// Nothing exists at the path.
	Missing,
	/// A file or symlink exists, including its kind and executable mode.
	Entry(LocalEntry),
	/// A directory (or another non-file entry) occupies the path, or a parent is not a directory.
	Blocked,
}

/// A local file or symlink in the same representation as an upstream tree entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalEntry {
	pub kind: EntryKind,
	pub id: ObjectId,
}

impl LocalEntry {
	/// Whether this entry has exactly the same content, kind and mode as `entry`.
	pub fn matches(&self, entry: &crate::git::TreeEntry) -> bool {
		self.id == entry.id && self.kind == entry.kind
	}
}

/// Returns the raw bytes of an OS string (lossy on platforms without a byte representation).
#[cfg(unix)]
pub fn os_str_bytes(value: &OsStr) -> Vec<u8> {
	use std::os::unix::ffi::OsStrExt;
	value.as_bytes().to_vec()
}

/// Returns the raw bytes of an OS string (lossy on platforms without a byte representation).
#[cfg(not(unix))]
pub fn os_str_bytes(value: &OsStr) -> Vec<u8> {
	value.to_string_lossy().into_owned().into_bytes()
}

/// The project directory that receives the extracted files.
#[derive(Debug, Clone)]
pub struct Workspace {
	root: PathBuf,
}

impl Workspace {
	pub fn new(root: PathBuf) -> Self {
		Self { root }
	}

	/// Project root used for recovery journals and Git attribute lookup.
	pub fn root(&self) -> &Path {
		&self.root
	}

	fn resolve(&self, rel: &str) -> PathBuf {
		rel
			.split('/')
			.filter(|component| !component.is_empty())
			.fold(self.root.clone(), |path, component| path.join(component))
	}

	/// Returns `true` when an existing parent of `rel` is not a real directory.
	fn parent_is_blocked(&self, rel: &str) -> Result<bool> {
		let mut current = self.root.clone();
		for component in paths::parent(rel).split('/').filter(|c| !c.is_empty()) {
			current.push(component);
			match parent_state(&current)? {
				ParentState::Directory => continue,
				ParentState::Blocked => return Ok(true),
				ParentState::Missing => return Ok(false),
			}
		}
		Ok(false)
	}

	/// Determines what currently exists at `rel`.
	pub fn inspect(&self, rel: &str, algo: HashAlgo) -> Result<LocalState> {
		if self.parent_is_blocked(rel)? {
			return Ok(LocalState::Blocked);
		}
		let path = self.resolve(rel);
		let metadata = match fs::symlink_metadata(&path) {
			Ok(metadata) => metadata,
			Err(error) if error.kind() == io::ErrorKind::NotFound => {
				return Ok(LocalState::Missing);
			}
			Err(error) if error.kind() == io::ErrorKind::NotADirectory => {
				return Ok(LocalState::Blocked);
			}
			Err(error) => return Err(Error::io(&path)(error)),
		};

		inspect_entry(&self.root, rel, &path, &metadata, algo)
	}

	/// Creates the parent directories of `rel` and returns the destination path.
	fn prepare_destination(&self, rel: &str) -> Result<PathBuf> {
		if self.parent_is_blocked(rel)? {
			return Err(Error::PathBlocked(rel.to_owned()));
		}
		let destination = self.resolve(rel);
		if let Some(parent) = destination.parent() {
			fs::create_dir_all(parent).map_err(Error::io(parent))?;
		}
		Ok(destination)
	}

	/// Atomically writes a regular file whose content is produced by `fill`.
	pub fn write_file<F>(&self, rel: &str, executable: bool, fill: F) -> Result<()>
	where
		F: FnOnce(&mut File) -> Result<()>,
	{
		let destination = self.prepare_destination(rel)?;
		let temporary = temporary_sibling(&destination);

		let mut file = OpenOptions::new()
			.write(true)
			.create_new(true)
			.open(&temporary)
			.map_err(Error::io(&temporary))?;
		let result = fill(&mut file)
			.and_then(|()| file.sync_all().map_err(Error::io(&temporary)))
			.and_then(|()| set_mode(&temporary, executable));
		drop(file);
		let result = result.and_then(|()| replace_file(&temporary, &destination));

		if result.is_err() {
			discard(&temporary);
		}
		result
	}

	/// Atomically creates a symbolic link pointing to `target`.
	///
	/// On platforms without symlink support the target text is written to a regular file, which
	/// mirrors git's behaviour with `core.symlinks=false`.
	pub fn write_symlink(&self, rel: &str, target: &[u8]) -> Result<()> {
		#[cfg(unix)]
		{
			use std::os::unix::ffi::OsStrExt;

			let destination = self.prepare_destination(rel)?;
			let temporary = temporary_sibling(&destination);
			discard(&temporary);
			std::os::unix::fs::symlink(OsStr::from_bytes(target), &temporary)
				.map_err(Error::io(&temporary))?;
			fs::rename(&temporary, &destination).map_err(|error| {
				discard(&temporary);
				Error::io(&destination)(error)
			})
		}
		#[cfg(not(unix))]
		{
			write_symlink_fallback(self, rel, target)
		}
	}

	/// Removes a file or symlink and then prunes directories that became empty.
	///
	/// Pruning only happens inside `prune_within` and never touches the project root.
	pub fn remove(&self, rel: &str, prune_within: &str) -> Result<()> {
		let path = self.resolve(rel);
		match fs::remove_file(&path) {
			Ok(()) => {}
			Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
			Err(error) => return Err(Error::io(&path)(error)),
		}

		self.prune_empty_directories(paths::parent(rel), prune_within)
	}

	/// Prunes empty parents after recovery without crossing the project root.
	pub fn prune_empty_parents(&self, rel: &str) -> Result<()> {
		self.prune_empty_directories(paths::parent(rel), "")
	}

	fn prune_empty_directories(&self, start: &str, prune_within: &str) -> Result<()> {
		let mut current = start;
		while !current.is_empty() && paths::is_under(current, prune_within) {
			let directory = self.resolve(current);
			match remove_empty_directory(&directory)? {
				true => current = paths::parent(current),
				false => break,
			}
		}
		Ok(())
	}
}

enum ParentState {
	Directory,
	Blocked,
	Missing,
}

fn parent_state(path: &Path) -> Result<ParentState> {
	match fs::symlink_metadata(path) {
		Ok(metadata) if metadata.is_dir() => Ok(ParentState::Directory),
		Ok(_) => Ok(ParentState::Blocked),
		Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(ParentState::Missing),
		Err(error) => Err(Error::io(path)(error)),
	}
}

#[cfg(not(unix))]
fn write_symlink_fallback(workspace: &Workspace, rel: &str, target: &[u8]) -> Result<()> {
	use std::io::Write;

	workspace.write_file(rel, false, |file| {
		file.write_all(target).map_err(Error::io(rel))
	})
}

fn remove_empty_directory(directory: &Path) -> Result<bool> {
	match fs::remove_dir(directory) {
		Ok(()) => Ok(true),
		Err(error)
			if matches!(
				error.kind(),
				io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::NotFound
			) =>
		{
			Ok(false)
		}
		Err(error) => Err(Error::io(directory)(error)),
	}
}

fn inspect_entry(
	root: &Path,
	rel: &str,
	path: &Path,
	metadata: &fs::Metadata,
	algo: HashAlgo,
) -> Result<LocalState> {
	if metadata.is_symlink() {
		let target = fs::read_link(path).map_err(Error::io(path))?;
		return Ok(LocalState::Entry(LocalEntry {
			kind: EntryKind::Symlink,
			id: blob_id(algo, &os_str_bytes(target.as_os_str())),
		}));
	}
	if metadata.is_file() {
		let id = match hash_local_file(root, rel, path, algo) {
			Ok(id) => id,
			Err(error) => {
				log::warn!(
					"cannot apply Git clean filters to '{}': {error}; comparing raw content",
					path.display()
				);
				let file = File::open(path).map_err(Error::io(path))?;
				blob_id_from_reader(algo, file, metadata.len()).map_err(Error::io(path))?
			}
		};
		return Ok(LocalState::Entry(LocalEntry {
			kind: EntryKind::File {
				executable: is_executable(metadata),
			},
			id,
		}));
	}
	Ok(LocalState::Blocked)
}

#[cfg(unix)]
fn is_executable(metadata: &fs::Metadata) -> bool {
	use std::os::unix::fs::PermissionsExt;
	metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_metadata: &fs::Metadata) -> bool {
	false
}

#[cfg(windows)]
fn replace_file(temporary: &Path, destination: &Path) -> Result<()> {
	match fs::remove_file(destination) {
		Ok(()) => {}
		Err(error) if error.kind() == io::ErrorKind::NotFound => {}
		Err(error) => return Err(Error::io(destination)(error)),
	}
	fs::rename(temporary, destination).map_err(Error::io(destination))
}

#[cfg(not(windows))]
fn replace_file(temporary: &Path, destination: &Path) -> Result<()> {
	fs::rename(temporary, destination).map_err(Error::io(destination))
}

fn temporary_sibling(destination: &Path) -> PathBuf {
	let name = destination
		.file_name()
		.map(|name| name.to_string_lossy().into_owned())
		.unwrap_or_default();
	destination.with_file_name(format!(".{name}.git-inter-{}.tmp", std::process::id()))
}

fn discard(temporary: &Path) {
	match fs::remove_file(temporary) {
		Ok(()) => {}
		Err(error) if error.kind() == io::ErrorKind::NotFound => {}
		Err(error) => log::warn!(
			"cannot remove temporary file '{}': {error}",
			temporary.display()
		),
	}
}

#[cfg(unix)]
fn set_mode(path: &Path, executable: bool) -> Result<()> {
	use std::os::unix::fs::PermissionsExt;

	let mode = if executable { 0o755 } else { 0o644 };
	fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(Error::io(path))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _executable: bool) -> Result<()> {
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::io::Write;

	const SHA1: HashAlgo = HashAlgo::Sha1;

	fn workspace() -> (tempfile::TempDir, Workspace) {
		let dir = tempfile::tempdir().unwrap();
		let workspace = Workspace::new(dir.path().to_path_buf());
		(dir, workspace)
	}

	#[test]
	fn writes_and_inspects_files() {
		let (_dir, ws) = workspace();
		assert_eq!(ws.inspect("a/b.txt", SHA1).unwrap(), LocalState::Missing);
		ws
			.write_file("a/b.txt", false, |f| {
				f.write_all(b"hello\n").map_err(Error::io("x"))
			})
			.unwrap();
		assert_eq!(
			ws.inspect("a/b.txt", SHA1).unwrap(),
			LocalState::Entry(LocalEntry {
				kind: EntryKind::File { executable: false },
				id: blob_id(SHA1, b"hello\n"),
			})
		);
		assert_eq!(ws.inspect("a", SHA1).unwrap(), LocalState::Blocked);
		assert_eq!(ws.inspect("a/b.txt/c", SHA1).unwrap(), LocalState::Blocked);
	}

	#[test]
	fn remove_prunes_only_inside_boundary() {
		let (dir, ws) = workspace();
		ws
			.write_file("v/x/y/f.txt", false, |f| {
				f.write_all(b"1").map_err(Error::io("x"))
			})
			.unwrap();
		ws.remove("v/x/y/f.txt", "v/x").unwrap();
		assert!(dir.path().join("v").is_dir());
		assert!(!dir.path().join("v/x").exists());
	}

	#[cfg(unix)]
	#[test]
	fn symlinks_are_replaced_not_followed() {
		let (dir, ws) = workspace();
		let outside = tempfile::tempdir().unwrap();
		let victim = outside.path().join("victim");
		fs::write(&victim, "keep").unwrap();
		std::os::unix::fs::symlink(&victim, dir.path().join("f")).unwrap();

		ws
			.write_file("f", false, |f| f.write_all(b"new").map_err(Error::io("x")))
			.unwrap();
		assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
		assert_eq!(fs::read_to_string(dir.path().join("f")).unwrap(), "new");
	}

	#[cfg(unix)]
	#[test]
	fn refuses_to_write_through_symlinked_directories() {
		let (dir, ws) = workspace();
		let outside = tempfile::tempdir().unwrap();
		std::os::unix::fs::symlink(outside.path(), dir.path().join("d")).unwrap();
		assert_eq!(ws.inspect("d/f", SHA1).unwrap(), LocalState::Blocked);
		let result = ws.write_file("d/f", false, |_| Ok(()));
		assert!(matches!(result, Err(Error::PathBlocked(_))));
	}
}
