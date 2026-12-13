//! Editing of the configuration file: adding and removing sources and artifacts.
//!
//! The file is edited textually, so comments and formatting that the user wrote stay intact.
//! Every result is parsed and validated again before it replaces the original file.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::error::{Error, Result};
use crate::gitconfig::{self, Section};
use crate::lock::Lock;
use crate::object::ObjectId;
use crate::paths;

/// Arguments of `source` without `--remove`.
#[derive(Debug, Clone, Copy)]
pub struct SourceRequest<'a> {
	pub name: &'a str,
	pub repository: &'a str,
	pub branch: Option<&'a str>,
	pub commit: Option<&'a str>,
}

/// Arguments of `artifact` without `--remove`.
#[derive(Debug, Clone, Copy)]
pub struct ArtifactRequest<'a> {
	pub source_name: &'a str,
	/// Path of a file or directory inside the repository.
	pub source_path: &'a str,
	/// Destination inside the project.
	pub target_path: &'a str,
}

/// What `source --remove` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveSourceOutcome {
	pub artifacts_removed: usize,
}

/// Adds a named source to the configuration.
pub fn add_source(config_path: &Path, request: &SourceRequest<'_>) -> Result<()> {
	let text = read_or_empty(config_path)?;
	let config = Config::parse(&text, config_path)?;
	if config.sources.contains_key(request.name) {
		return Err(Error::Config(format!(
			"source '{}' is already defined",
			request.name
		)));
	}

	let repository = request.repository.trim();
	let branch = non_empty(request.branch);
	let commit = non_empty(request.commit).map(ObjectId::parse).transpose()?;
	let mut entries = vec![("repository", repository)];
	if let Some(branch) = branch {
		entries.push(("branch", branch));
	}
	if let Some(commit) = &commit {
		entries.push(("commit", commit.as_str()));
	}

	let mut block = String::new();
	gitconfig::write_section(&mut block, "source", Some(request.name), &entries);
	let updated = append_section(&text, &block);
	Config::parse(&updated, config_path)?;
	write_atomic(config_path, &updated)
}

/// Adds an artifact that references an existing source.
pub fn add_artifact(config_path: &Path, request: &ArtifactRequest<'_>) -> Result<()> {
	let text = fs::read_to_string(config_path).map_err(Error::io(config_path))?;
	let config = Config::parse(&text, config_path)?;
	if !config.sources.contains_key(request.source_name) {
		return Err(Error::Config(format!(
			"source '{}' is not defined; add it with `git-inter source` first",
			request.source_name
		)));
	}

	let mut block = String::new();
	gitconfig::write_section(
		&mut block,
		"artifact",
		Some(request.source_name),
		&[
			("source", request.source_path),
			("target", request.target_path),
		],
	);
	let updated = append_section(&text, &block);
	Config::parse(&updated, config_path)?;
	write_atomic(config_path, &updated)
}

/// Removes the artifact matching the source name and both paths exactly after normalization.
/// The source and files that were already synchronized stay untouched.
pub fn remove_artifact(
	config_path: &Path,
	source_name: &str,
	source_path: &str,
	target_path: &str,
) -> Result<()> {
	let text = fs::read_to_string(config_path).map_err(Error::io(config_path))?;
	let config = Config::parse(&text, config_path)?;
	let remote = paths::normalize_remote(source_path)?;
	let local = paths::normalize_local(target_path)?;

	let artifact = config
        .artifacts
        .iter()
        .find(|artifact| {
            artifact.source == source_name && artifact.remote == remote && artifact.local == local
        })
        .ok_or_else(|| {
            Error::Config(format!(
                "no artifact matches source '{source_name}', source path '{source_path}' and target '{target_path}'"
            ))
        })?;

	let sections = gitconfig::parse(&text, config_path)?;
	let doomed: Vec<&Section> = sections
		.iter()
		.filter(|section| section.line == artifact.line)
		.collect();
	let updated = delete_sections(&text, &doomed);
	Config::parse(&updated, config_path)?;
	write_atomic(config_path, &updated)
}

/// Removes a source, all its artifacts and its lock entry. Synchronized files stay untouched.
pub fn remove_source(
	config_path: &Path,
	lock_path: &Path,
	source_name: &str,
) -> Result<RemoveSourceOutcome> {
	let text = fs::read_to_string(config_path).map_err(Error::io(config_path))?;
	let config = Config::parse(&text, config_path)?;
	if !config.sources.contains_key(source_name) {
		return Err(Error::Config(format!(
			"source '{source_name}' is not defined"
		)));
	}
	let artifacts_removed = config.artifacts_of(source_name).count();

	let sections = gitconfig::parse(&text, config_path)?;
	let doomed: Vec<&Section> = sections
		.iter()
		.filter(|section| {
			section.subsection.as_deref() == Some(source_name)
				&& matches!(section.name.as_str(), "source" | "artifact")
		})
		.collect();
	let updated = delete_sections(&text, &doomed);
	Config::parse(&updated, config_path)?;
	let mut lock = Lock::load(lock_path)?;
	lock.sources.remove(source_name);
	lock
		.artifacts
		.retain(|key, _| key.split('\u{1f}').next() != Some(source_name));
	let lock_body = lock.render();
	write_pair_atomic(config_path, &updated, lock_path, &lock_body)?;
	Ok(RemoveSourceOutcome { artifacts_removed })
}

fn append_section(text: &str, section: &str) -> String {
	let mut updated = text.trim_end().to_owned();
	if !updated.is_empty() {
		updated.push_str("\n\n");
	}
	updated.push_str(section);
	updated
}

fn non_empty(value: Option<&str>) -> Option<&str> {
	value.map(str::trim).filter(|value| !value.is_empty())
}

/// Removes the header and entry lines of the given sections, plus one blank line after each.
fn delete_sections(text: &str, sections: &[&Section]) -> String {
	let lines: Vec<&str> = text.split_inclusive('\n').collect();
	let mut deleted = vec![false; lines.len()];

	for section in sections {
		let last = section
			.entries
			.last()
			.map_or(section.line, |entry| entry.line);
		deleted
			.iter_mut()
			.take(last)
			.skip(section.line.saturating_sub(1))
			.for_each(|flag| *flag = true);
		if lines.get(last).is_some_and(|next| next.trim().is_empty())
			&& let Some(flag) = deleted.get_mut(last)
		{
			*flag = true;
		}
	}

	lines
		.iter()
		.zip(&deleted)
		.filter(|(_, deleted)| !**deleted)
		.map(|(line, _)| *line)
		.collect()
}

fn read_or_empty(path: &Path) -> Result<String> {
	match fs::read_to_string(path) {
		Ok(text) => Ok(text),
		Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
		Err(error) => Err(Error::io(path)(error)),
	}
}

fn write_atomic(path: &Path, text: &str) -> Result<()> {
	let mut content = text.trim_end().to_owned();
	content.push('\n');
	let temporary = temporary_path(path);
	fs::write(&temporary, content).map_err(Error::io(&temporary))?;
	fs::rename(&temporary, path).map_err(Error::io(path))
}

fn write_pair_atomic(
	first: &Path,
	first_text: &str,
	second: &Path,
	second_text: &str,
) -> Result<()> {
	let first_temp = temporary_path(first);
	let second_temp = temporary_path(second);
	fs::write(&first_temp, first_text).map_err(Error::io(&first_temp))?;
	if let Err(error) = fs::write(&second_temp, second_text).map_err(Error::io(&second_temp)) {
		discard(&first_temp);
		return Err(error);
	}
	let first_backup = backup_existing(first)?;
	let second_backup = match backup_existing(second) {
		Ok(backup) => backup,
		Err(error) => {
			restore_backup(first, &first_backup)?;
			discard(&first_temp);
			discard(&second_temp);
			return Err(error);
		}
	};
	let result = fs::rename(&first_temp, first)
		.map_err(Error::io(first))
		.and_then(|()| fs::rename(&second_temp, second).map_err(Error::io(second)));
	if let Err(error) = result {
		restore_backup(first, &first_backup)?;
		restore_backup(second, &second_backup)?;
		discard(&first_temp);
		discard(&second_temp);
		return Err(error);
	}
	discard(&first_backup);
	discard(&second_backup);
	Ok(())
}

fn temporary_path(path: &Path) -> PathBuf {
	let mut name = path.file_name().unwrap_or_default().to_os_string();
	name.push(format!(".{}.tmp", std::process::id()));
	path.with_file_name(name)
}

fn backup_existing(path: &Path) -> Result<PathBuf> {
	let backup = path.with_file_name(format!(
		"{}.{}.backup",
		path.file_name().unwrap_or_default().to_string_lossy(),
		std::process::id()
	));
	match fs::rename(path, &backup) {
		Ok(()) => Ok(backup),
		Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(PathBuf::new()),
		Err(error) => Err(Error::io(path)(error)),
	}
}

fn restore_backup(path: &Path, backup: &Path) -> Result<()> {
	if backup.as_os_str().is_empty() {
		match fs::remove_file(path) {
			Ok(()) => return Ok(()),
			Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
			Err(error) => return Err(Error::io(path)(error)),
		}
	}
	fs::rename(backup, path).map_err(Error::io(path))
}

fn discard(path: &Path) {
	if path.as_os_str().is_empty() {
		return;
	}
	match fs::remove_file(path) {
		Ok(()) => {}
		Err(error) if error.kind() == io::ErrorKind::NotFound => {}
		Err(error) => log::warn!("cannot remove temporary file '{}': {error}", path.display()),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const COMMIT: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678";

	struct Fixture {
		dir: tempfile::TempDir,
	}

	impl Fixture {
		fn new() -> Self {
			Self {
				dir: tempfile::tempdir().unwrap(),
			}
		}

		fn config(&self) -> PathBuf {
			self.dir.path().join(".gitinter")
		}

		fn lock(&self) -> PathBuf {
			self.dir.path().join(".gitinter.lock")
		}

		fn text(&self) -> String {
			fs::read_to_string(self.config()).unwrap()
		}

		fn source(
			&self,
			name: &str,
			repository: &str,
			branch: Option<&str>,
			commit: Option<&str>,
		) -> Result<()> {
			add_source(
				&self.config(),
				&SourceRequest {
					name,
					repository,
					branch,
					commit,
				},
			)
		}

		fn artifact(&self, source_name: &str, source: &str, target: &str) -> Result<()> {
			add_artifact(
				&self.config(),
				&ArtifactRequest {
					source_name,
					source_path: source,
					target_path: target,
				},
			)
		}
	}

	#[test]
	fn creates_a_source_and_an_artifact() {
		let fx = Fixture::new();
		fx
			.source(
				"Core",
				"https://github.com/Lampadion/Core.git",
				Some("main"),
				None,
			)
			.unwrap();
		fx.artifact("Core", "assets/ui", "assets/ui").unwrap();

		let config = Config::load(&fx.config()).unwrap();
		assert_eq!(
			config.sources.get("Core").unwrap().branch.as_deref(),
			Some("main")
		);
		assert_eq!(config.artifacts.len(), 1);
		assert_eq!(config.artifacts.first().unwrap().remote, "assets/ui");
	}

	#[test]
	fn adding_an_artifact_keeps_source_comments() {
		let fx = Fixture::new();
		fs::write(
            fx.config(),
            "# my comment\n[source \"Core\"]\n  repository = \"https://x/Core\"   # trailing\n  branch = main\n",
        )
        .unwrap();

		fx.artifact("Core", "a.txt", "out/a.txt").unwrap();

		let text = fx.text();
		assert!(text.starts_with("# my comment\n[source \"Core\"]"));
		assert!(text.contains("# trailing"));
		assert_eq!(Config::load(&fx.config()).unwrap().artifacts.len(), 1);
	}

	#[test]
	fn rejects_duplicate_sources_and_unknown_artifact_sources() {
		let fx = Fixture::new();
		fx.source("Core", "https://x/Core", None, None).unwrap();
		let before = fx.text();

		assert!(fx.source("Core", "https://x/Other", None, None).is_err());
		assert!(fx.artifact("Other", "a", "one").is_err());
		assert_eq!(fx.text(), before);
	}

	#[test]
	fn rejects_invalid_input_without_touching_the_file() {
		let fx = Fixture::new();
		fx.source("Core", "https://x/Core", None, None).unwrap();
		fx.artifact("Core", "a", "one").unwrap();
		let before = fx.text();

		assert!(fx.artifact("Core", "b", "one/inner").is_err());
		assert!(fx.artifact("Core", "b", "../escape").is_err());
		assert!(
			fx
				.source("Other", "https://x/Other", None, Some("abc"))
				.is_err()
		);
		assert!(
			fx
				.source("Other", "https://x/Other", Some("--bad"), None)
				.is_err()
		);
		assert_eq!(fx.text(), before);
	}

	#[test]
	fn empty_branch_and_commit_count_as_omitted() {
		let fx = Fixture::new();
		fx
			.source("Core", "https://x/Core", Some(""), Some(" "))
			.unwrap();
		let config = Config::load(&fx.config()).unwrap();
		let source = config.sources.get("Core").unwrap();
		assert!(source.branch.is_none());
		assert!(source.commit.is_none());
	}

	#[test]
	fn stores_the_commit() {
		let fx = Fixture::new();
		fx
			.source("Core", "https://x/Core", Some("main"), Some(COMMIT))
			.unwrap();
		let config = Config::load(&fx.config()).unwrap();
		assert_eq!(
			config
				.sources
				.get("Core")
				.unwrap()
				.commit
				.as_ref()
				.unwrap()
				.as_str(),
			COMMIT
		);
	}

	#[test]
	fn removes_one_artifact_and_keeps_its_source_and_the_rest() {
		let fx = Fixture::new();
		fs::write(
            fx.config(),
            "# header\n[source \"Core\"]\n  repository = r\n\n[artifact \"Core\"]\n  source = a\n  target = one\n\n# about two\n[artifact \"Core\"]\n  source = b\n  target = two   # keep me\n",
        )
        .unwrap();

		remove_artifact(&fx.config(), "Core", "/a/", "./one/").unwrap();

		let text = fx.text();
		assert!(text.contains("# header"));
		assert!(text.contains("# about two"));
		assert!(text.contains("# keep me"));
		assert!(!text.contains("target = one"));
		let config = Config::load(&fx.config()).unwrap();
		assert!(config.sources.contains_key("Core"));
		assert_eq!(config.artifacts.len(), 1);
		assert_eq!(config.artifacts.first().unwrap().local, "two");
	}

	#[test]
	fn removing_a_source_drops_its_artifacts_and_lock_entry() {
		let fx = Fixture::new();
		fx.source("Core", "https://x/Core", None, None).unwrap();
		fx.source("Other", "https://y/Other", None, None).unwrap();
		fx.artifact("Core", "a", "one").unwrap();
		fx.artifact("Core", "b", "two").unwrap();
		fx.artifact("Other", "c", "three").unwrap();
		let mut lock = Lock::default();
		lock
			.sources
			.insert("Core".to_owned(), ObjectId::parse(COMMIT).unwrap());
		lock
			.sources
			.insert("Other".to_owned(), ObjectId::parse(COMMIT).unwrap());
		lock.save(&fx.lock()).unwrap();

		let outcome = remove_source(&fx.config(), &fx.lock(), "Core").unwrap();

		assert_eq!(outcome.artifacts_removed, 2);
		let config = Config::load(&fx.config()).unwrap();
		assert!(!config.sources.contains_key("Core"));
		assert!(config.sources.contains_key("Other"));
		assert_eq!(config.artifacts.len(), 1);
		assert_eq!(config.artifacts.first().unwrap().source, "Other");
		let lock = Lock::load(&fx.lock()).unwrap();
		assert!(!lock.sources.contains_key("Core"));
		assert!(lock.sources.contains_key("Other"));
	}

	#[test]
	fn source_removal_validates_lock_before_changing_config() {
		let fx = Fixture::new();
		fx.source("Core", "https://x/Core", None, None).unwrap();
		fx.artifact("Core", "a", "one").unwrap();
		let before = fx.text();
		fs::write(fx.lock(), "not a valid lock").unwrap();
		assert!(remove_source(&fx.config(), &fx.lock(), "Core").is_err());
		assert_eq!(fx.text(), before);
	}

	#[test]
	fn removing_an_unknown_source_or_mismatched_artifact_fails() {
		let fx = Fixture::new();
		fx.source("Core", "https://x/Core", None, None).unwrap();
		fx.artifact("Core", "a", "one").unwrap();
		let before = fx.text();

		assert!(matches!(
			remove_source(&fx.config(), &fx.lock(), "Other"),
			Err(Error::Config(_))
		));
		assert!(matches!(
			remove_artifact(&fx.config(), "Core", "a", "other"),
			Err(Error::Config(_))
		));
		assert_eq!(fx.text(), before);
	}
}
