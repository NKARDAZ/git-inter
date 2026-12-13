//! Crash recovery for project and lock-file modifications.
//!
//! Before the first write, every affected path is saved in a private journal directory. The
//! journal is atomically renamed to `active` before applying changes. A failed or interrupted
//! operation can therefore restore the exact previous state on the next invocation. Backups remain
//! in the journal during restoration, making recovery itself repeatable after an interruption.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::paths;
use crate::workspace::Workspace;

const PREPARING_DIR: &str = ".git-inter/journal.preparing";
const ACTIVE_DIR: &str = ".git-inter/journal.active";
const FILES_DIR: &str = "files";
const LOCK_FILE: &str = "lock";
const LOCK_PRESENT: &str = "lock.present";
const LOCK_PATH: &str = "lock.path";
const COMPLETE_MARKER: &str = "complete";
const COMMITTED_MARKER: &str = "committed";
const MISSING_MARKER: &str = ".missing";

/// A recoverable set of project and lock-file changes.
pub struct Journal {
	workspace: Workspace,
	root: PathBuf,
	lock_path: PathBuf,
	active: PathBuf,
	saved_paths: RefCell<BTreeSet<String>>,
}

impl Journal {
	/// Recovers an interrupted operation before configuration or lock files are read.
	pub fn recover_interrupted(root: &Path, lock_path: &Path) -> Result<()> {
		recover(root, lock_path)
	}

	/// Recovers an interrupted operation, if any, and prepares a new journal.
	pub fn begin(root: &Path, lock_path: &Path) -> Result<Self> {
		let workspace = Workspace::new(root.to_path_buf());
		recover(root, lock_path)?;
		let preparing = root.join(PREPARING_DIR);
		remove_directory(&preparing)?;
		fs::create_dir_all(preparing.join(FILES_DIR)).map_err(Error::io(&preparing))?;
		Ok(Self {
			workspace,
			root: root.to_path_buf(),
			lock_path: lock_path.to_path_buf(),
			active: root.join(ACTIVE_DIR),
			saved_paths: RefCell::new(BTreeSet::new()),
		})
	}

	/// Saves the original state of a project path before modifying it.
	pub fn save_project_path(&self, rel: &str) -> Result<()> {
		let mut saved_paths = self.saved_paths.borrow_mut();
		if saved_paths
			.iter()
			.any(|saved| paths::is_under(rel, saved))
		{
			return Ok(());
		}
		let nested: Vec<String> = saved_paths
			.iter()
			.filter(|saved| paths::is_under(saved, rel))
			.cloned()
			.collect();
		for path in &nested {
			remove_path(&self.root.join(PREPARING_DIR).join(FILES_DIR).join(path))?;
		}
		for path in nested {
			saved_paths.remove(&path);
		}
		drop(saved_paths);

		let destination = self.root.join(PREPARING_DIR).join(FILES_DIR).join(rel);
		let source = self.root.join(rel);
		match fs::symlink_metadata(&source) {
			Ok(_) => {}
			Err(error) if error.kind() == io::ErrorKind::NotFound => {
				fs::create_dir_all(&destination).map_err(Error::io(&destination))?;
				fs::write(destination.join(MISSING_MARKER), b"").map_err(Error::io(&destination))?;
				self.saved_paths.borrow_mut().insert(rel.to_owned());
				return Ok(());
			}
			Err(error) => return Err(Error::io(&source)(error)),
		}
		copy_path(&source, &destination)?;
		self.saved_paths.borrow_mut().insert(rel.to_owned());
		Ok(())
	}

	/// Saves the original lock file before modifying it.
	pub fn save_lock(&self) -> Result<()> {
		let preparing = self.root.join(PREPARING_DIR);
		let source = absolute_from(&self.root, &self.lock_path);
		let destination = preparing.join(LOCK_FILE);
		let present = match fs::symlink_metadata(&source) {
			Ok(_) => true,
			Err(error) if error.kind() == io::ErrorKind::NotFound => false,
			Err(error) => return Err(Error::io(&source)(error)),
		};
		if present {
			copy_path(&source, &destination)?;
		}
		fs::write(
			preparing.join(LOCK_PRESENT),
			if present { b"1" } else { b"0" },
		)
		.map_err(Error::io(preparing.join(LOCK_PRESENT)))?;
		fs::write(preparing.join(LOCK_PATH), path_bytes(&source))
			.map_err(Error::io(preparing.join(LOCK_PATH)))
	}

	/// Makes the journal durable and starts the recoverable operation.
	pub fn activate(self) -> Result<ActiveJournal> {
		let preparing = self.root.join(PREPARING_DIR);
		sync_directory(&preparing.join(FILES_DIR))?;
		fs::write(preparing.join(COMPLETE_MARKER), b"").map_err(Error::io(&preparing))?;
		sync_directory(&preparing)?;
		sync_directory(&self.root.join(".git-inter"))?;
		remove_directory(&self.active)?;
		fs::rename(&preparing, &self.active).map_err(Error::io(&self.active))?;
		sync_directory(&self.root.join(".git-inter"))?;
		Ok(ActiveJournal {
			workspace: self.workspace,
			root: self.root,
			lock_path: self.lock_path,
			active: self.active,
			finished: false,
		})
	}
}

/// An activated journal. Dropping it without `commit` attempts an immediate rollback.
pub struct ActiveJournal {
	workspace: Workspace,
	root: PathBuf,
	lock_path: PathBuf,
	active: PathBuf,
	finished: bool,
}

impl ActiveJournal {
	/// Removes a destination before writing while keeping its backup in the journal.
	pub fn prepare_project_path(&self, rel: &str) -> Result<()> {
		remove_path(&self.root.join(rel))
	}

	/// Marks the operation complete and removes its recovery data.
	pub fn commit(mut self) -> Result<()> {
		fs::write(self.active.join(COMMITTED_MARKER), b"").map_err(Error::io(&self.active))?;
		sync_directory(&self.active)?;
		self.finished = true;
		match remove_directory(&self.active) {
			Ok(()) => Ok(()),
			Err(error) => {
				log::warn!("synchronization succeeded, but its recovery journal could not be removed: {error}");
				Ok(())
			}
		}
	}

	/// Restores every saved path and the lock file.
	pub fn rollback(&self) -> Result<()> {
		recover_from(&self.workspace, &self.root, &self.lock_path, &self.active)
	}
}

impl Drop for ActiveJournal {
	fn drop(&mut self) {
		if !self.finished
			&& let Err(error) = self
				.rollback()
				.and_then(|()| remove_directory(&self.active))
		{
			log::error!("automatic rollback failed: {error}; run sync again to recover");
		}
	}
}

fn recover(root: &Path, lock_path: &Path) -> Result<()> {
	let active = root.join(ACTIVE_DIR);
	if active.is_dir() {
		if active.join(COMMITTED_MARKER).is_file() {
			remove_directory(&active)?;
			return Ok(());
		}
		if !active.join(COMPLETE_MARKER).is_file() {
			return Err(Error::Config(
				"the active recovery journal is incomplete; restore it from .git-inter/journal.preparing or remove it only after checking the project manually".to_owned(),
			));
		}
		let workspace = Workspace::new(root.to_path_buf());
		recover_from(&workspace, root, lock_path, &active)?;
		remove_directory(&active)?;
		log::info!("recovered the interrupted synchronization");
	}
	Ok(())
}

fn recover_from(workspace: &Workspace, root: &Path, lock_path: &Path, active: &Path) -> Result<()> {
	let files = active.join(FILES_DIR);
	if files.is_dir() {
		let mut paths = Vec::new();
		collect_paths(&files, &files, &mut paths)?;
		paths.sort_by_key(|path| (path.matches('/').count(), path.len()));
		paths.dedup();
		for rel in paths {
			recover_project_path(workspace, root, &files, &rel)?;
		}
	}
	let lock = active.join(LOCK_FILE);
	let present = fs::read(active.join(LOCK_PRESENT)).map_err(Error::io(active.join(LOCK_PRESENT)))?;
	let destination = match fs::read(active.join(LOCK_PATH)) {
		Ok(path) => path_from_bytes(&path),
		Err(error) if error.kind() == io::ErrorKind::NotFound => absolute_from(root, lock_path),
		Err(error) => return Err(Error::io(active.join(LOCK_PATH))(error)),
	};
	if present == b"1" {
		restore_path(&lock, &destination, false)?;
	} else {
		remove_path(&destination)?;
	}
	Ok(())
}

fn recover_project_path(workspace: &Workspace, root: &Path, files: &Path, rel: &str) -> Result<()> {
	let saved = files.join(rel);
	let missing = saved.join(MISSING_MARKER).is_file();
	restore_path(&saved, &root.join(rel), missing)?;
	if missing {
		workspace.prune_empty_parents(rel)?;
	}
	Ok(())
}

fn collect_paths(root: &Path, directory: &Path, output: &mut Vec<String>) -> Result<()> {
	for entry in fs::read_dir(directory).map_err(Error::io(directory))? {
		let entry = entry.map_err(Error::io(directory))?;
		let path = entry.path();
		let metadata = fs::symlink_metadata(&path).map_err(Error::io(&path))?;
		if metadata.is_dir() && !path.join(MISSING_MARKER).is_file() {
			collect_paths(root, &path, output)?;
			let rel = path
				.strip_prefix(root)
				.map_err(|_| Error::GitOutput("journal path escaped its root".to_owned()))?
				.to_string_lossy()
				.replace('\\', "/");
			output.push(rel);
			continue;
		}
		let rel = path
			.strip_prefix(root)
			.map_err(|_| Error::GitOutput("journal path escaped its root".to_owned()))?
			.to_string_lossy()
			.replace('\\', "/");
		output.push(rel);
	}
	Ok(())
}

fn copy_path(source: &Path, destination: &Path) -> Result<()> {
	let metadata = match fs::symlink_metadata(source) {
		Ok(metadata) => metadata,
		Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
		Err(error) => return Err(Error::io(source)(error)),
	};
	if let Some(parent) = destination.parent() {
		fs::create_dir_all(parent).map_err(Error::io(parent))?;
	}
	if metadata.is_symlink() {
		let target = fs::read_link(source).map_err(Error::io(source))?;
		write_symlink(destination, &target)?;
	} else if metadata.is_file() {
		fs::copy(source, destination)
			.map(drop)
			.map_err(Error::io(source))?;
		fs::set_permissions(destination, metadata.permissions()).map_err(Error::io(destination))?;
		fs::File::open(destination)
			.and_then(|file| file.sync_all())
			.map_err(Error::io(destination))?;
	} else if metadata.is_dir() {
		if destination.join(MISSING_MARKER).is_file() {
			fs::remove_file(destination.join(MISSING_MARKER)).map_err(Error::io(destination))?;
		}
		fs::create_dir_all(destination).map_err(Error::io(destination))?;
		for entry in fs::read_dir(source).map_err(Error::io(source))? {
			let entry = entry.map_err(Error::io(source))?;
			copy_path(&entry.path(), &destination.join(entry.file_name()))?;
		}
	} else {
		return Err(Error::PathBlocked(source.display().to_string()));
	}
	Ok(())
}

fn restore_path(source: &Path, destination: &Path, missing: bool) -> Result<()> {
	remove_path(destination)?;
	if missing {
		return Ok(());
	}
	match fs::symlink_metadata(source) {
		Ok(_) => {}
		Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
		Err(error) => return Err(Error::io(source)(error)),
	}
	if let Some(parent) = destination.parent() {
		fs::create_dir_all(parent).map_err(Error::io(parent))?;
	}
	copy_path(source, destination)
}

fn remove_path(path: &Path) -> Result<()> {
	let metadata = match fs::symlink_metadata(path) {
		Ok(metadata) => metadata,
		Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
		Err(error) => return Err(Error::io(path)(error)),
	};
	if metadata.is_dir() && !metadata.is_symlink() {
		fs::remove_dir_all(path).map_err(Error::io(path))
	} else {
		fs::remove_file(path).map_err(Error::io(path))
	}
}

fn remove_directory(path: &Path) -> Result<()> {
	match fs::remove_dir_all(path) {
		Ok(()) => Ok(()),
		Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
		Err(error) => Err(Error::io(path)(error)),
	}
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> Result<()> {
	fs::File::open(path)
		.and_then(|directory| directory.sync_all())
		.map_err(Error::io(path))
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> Result<()> {
	Ok(())
}

fn absolute_from(root: &Path, path: &Path) -> PathBuf {
	if path.is_absolute() {
		path.to_path_buf()
	} else {
		root.join(path)
	}
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Vec<u8> {
	use std::os::unix::ffi::OsStrExt;
	path.as_os_str().as_bytes().to_vec()
}

#[cfg(windows)]
fn path_bytes(path: &Path) -> Vec<u8> {
	use std::os::windows::ffi::OsStrExt;
	path.as_os_str()
		.encode_wide()
		.flat_map(u16::to_le_bytes)
		.collect()
}

#[cfg(not(any(unix, windows)))]
fn path_bytes(path: &Path) -> Vec<u8> {
	path.as_os_str().to_string_lossy().into_owned().into_bytes()
}

#[cfg(unix)]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
	use std::os::unix::ffi::OsStringExt;
	PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec()))
}

#[cfg(windows)]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
	use std::os::windows::ffi::OsStringExt;
	let wide: Vec<u16> = bytes
		.chunks_exact(2)
		.map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
		.collect();
	PathBuf::from(std::ffi::OsString::from_wide(&wide))
}

#[cfg(not(any(unix, windows)))]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
	PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

#[cfg(unix)]
fn write_symlink(path: &Path, target: &Path) -> Result<()> {
	std::os::unix::fs::symlink(target, path).map_err(Error::io(path))
}

#[cfg(windows)]
fn write_symlink(path: &Path, target: &Path) -> Result<()> {
	use std::io::Write;

	match std::os::windows::fs::symlink_file(target, path)
		.or_else(|_| std::os::windows::fs::symlink_dir(target, path))
	{
		Ok(()) => Ok(()),
		Err(error) if error.raw_os_error() == Some(1314) => {
			log::warn!(
				"cannot restore a symbolic link at '{}': {error}; writing its target as a regular file",
				path.display()
			);
			let mut file = fs::File::create(path).map_err(Error::io(path))?;
			file
				.write_all(target.as_os_str().to_string_lossy().as_bytes())
				.map_err(Error::io(path))
		}
		Err(error) => Err(Error::io(path)(error)),
	}
}

#[cfg(not(any(unix, windows)))]
fn write_symlink(path: &Path, target: &Path) -> Result<()> {
	use std::io::Write;
	let mut file = fs::File::create(path).map_err(Error::io(path))?;
	file
		.write_all(target.to_string_lossy().as_bytes())
		.map_err(Error::io(path))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn rollback_restores_existing_and_removes_new_files() {
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path();
		let lock = root.join("state.lock");
		fs::create_dir_all(root.join("vendor")).unwrap();
		fs::write(root.join("vendor/old.txt"), "old").unwrap();
		fs::write(&lock, "old lock").unwrap();

		let journal = Journal::begin(root, &lock).unwrap();
		journal.save_project_path("vendor/old.txt").unwrap();
		journal.save_project_path("vendor/new.txt").unwrap();
		journal.save_lock().unwrap();
		let journal = journal.activate().unwrap();
		fs::write(root.join("vendor/old.txt"), "changed").unwrap();
		fs::write(root.join("vendor/new.txt"), "new").unwrap();
		fs::write(&lock, "new lock").unwrap();

		journal.rollback().unwrap();
		assert_eq!(
			fs::read_to_string(root.join("vendor/old.txt")).unwrap(),
			"old"
		);
		assert!(!root.join("vendor/new.txt").exists());
		assert_eq!(fs::read_to_string(&lock).unwrap(), "old lock");

		fs::write(root.join("vendor/old.txt"), "changed again").unwrap();
		fs::write(root.join("vendor/new.txt"), "new again").unwrap();
		fs::write(&lock, "new lock again").unwrap();
		journal.rollback().unwrap();
		assert_eq!(
			fs::read_to_string(root.join("vendor/old.txt")).unwrap(),
			"old"
		);
		assert!(!root.join("vendor/new.txt").exists());
		assert_eq!(fs::read_to_string(&lock).unwrap(), "old lock");
	}

	#[test]
	fn rollback_restores_a_file_when_a_child_was_saved_first() {
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path();
		let lock = root.join("state.lock");
		fs::write(root.join("node"), "original file").unwrap();
		let journal = Journal::begin(root, &lock).unwrap();
		journal.save_project_path("node/child").unwrap();
		journal.save_project_path("node").unwrap();
		journal.save_lock().unwrap();
		let journal = journal.activate().unwrap();
		fs::remove_file(root.join("node")).unwrap();
		fs::create_dir(root.join("node")).unwrap();
		fs::write(root.join("node/child"), "new child").unwrap();
		journal.rollback().unwrap();
		assert_eq!(
			fs::read_to_string(root.join("node")).unwrap(),
			"original file"
		);
	}

	#[test]
	fn rollback_restores_a_replaced_directory_tree() {
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path();
		let lock = root.join("state.lock");
		fs::create_dir_all(root.join("vendor/tree/nested")).unwrap();
		fs::write(root.join("vendor/tree/nested/file"), "old").unwrap();
		let journal = Journal::begin(root, &lock).unwrap();
		journal.save_project_path("vendor/tree").unwrap();
		journal.save_lock().unwrap();
		let journal = journal.activate().unwrap();
		fs::remove_dir_all(root.join("vendor/tree")).unwrap();
		fs::write(root.join("vendor/tree"), "replacement").unwrap();
		journal.rollback().unwrap();
		assert_eq!(
			fs::read_to_string(root.join("vendor/tree/nested/file")).unwrap(),
			"old"
		);
		journal.rollback().unwrap();
		assert_eq!(
			fs::read_to_string(root.join("vendor/tree/nested/file")).unwrap(),
			"old"
		);
	}

	#[test]
	fn recovery_is_repeatable_after_a_partial_restore() {
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path();
		let lock = root.join("state.lock");
		fs::write(root.join("file.txt"), "before").unwrap();
		fs::write(&lock, "before lock").unwrap();
		let journal = Journal::begin(root, &lock).unwrap();
		journal.save_project_path("file.txt").unwrap();
		journal.save_lock().unwrap();
		let journal = journal.activate().unwrap();
		fs::write(root.join("file.txt"), "after").unwrap();
		fs::write(&lock, "after lock").unwrap();
		journal.rollback().unwrap();
		fs::write(root.join("file.txt"), "damaged after restore").unwrap();
		fs::write(&lock, "damaged lock").unwrap();
		drop(journal);
		assert_eq!(fs::read_to_string(root.join("file.txt")).unwrap(), "before");
		assert_eq!(fs::read_to_string(&lock).unwrap(), "before lock");
	}

	#[test]
	fn nested_missing_markers_restore_the_original_file() {
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path();
		let lock = root.join("state.lock");
		fs::write(root.join("node"), "original file").unwrap();
		let journal = Journal::begin(root, &lock).unwrap();
		journal.save_project_path("node").unwrap();
		journal.save_project_path("node/child").unwrap();
		journal.save_lock().unwrap();
		let journal = journal.activate().unwrap();
		fs::remove_file(root.join("node")).unwrap();
		fs::create_dir(root.join("node")).unwrap();
		fs::write(root.join("node/child"), "new child").unwrap();
		journal.rollback().unwrap();
		assert_eq!(
			fs::read_to_string(root.join("node")).unwrap(),
			"original file"
		);
	}

	#[test]
	fn lock_paths_round_trip_without_text_conversion() {
		let path = Path::new("state/custom.lock");
		assert_eq!(path_from_bytes(&path_bytes(path)), path);
	}

	#[cfg(unix)]
	#[test]
	fn non_utf8_lock_paths_round_trip() {
		use std::os::unix::ffi::OsStringExt;
		let path = PathBuf::from(std::ffi::OsString::from_vec(vec![b'x', 0xff]));
		assert_eq!(path_from_bytes(&path_bytes(&path)), path);
	}

	#[test]
	fn committed_journal_is_cleaned_without_rolling_back() {
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path();
		let lock = root.join("state.lock");
		fs::write(root.join("file.txt"), "before").unwrap();
		let journal = Journal::begin(root, &lock).unwrap();
		journal.save_project_path("file.txt").unwrap();
		journal.save_lock().unwrap();
		let journal = journal.activate().unwrap();
		fs::write(root.join("file.txt"), "after").unwrap();
		fs::write(root.join(ACTIVE_DIR).join(COMMITTED_MARKER), b"").unwrap();
		std::mem::forget(journal);
		Journal::recover_interrupted(root, &lock).unwrap();
		assert_eq!(fs::read_to_string(root.join("file.txt")).unwrap(), "after");
		assert!(!root.join(ACTIVE_DIR).exists());
	}

	#[test]
	fn begin_recovers_an_interrupted_operation() {
		let dir = tempfile::tempdir().unwrap();
		let root = dir.path();
		let lock = root.join("state.lock");
		fs::write(root.join("file.txt"), "before").unwrap();
		fs::write(&lock, "before lock").unwrap();
		let journal = Journal::begin(root, &lock).unwrap();
		journal.save_project_path("file.txt").unwrap();
		journal.save_lock().unwrap();
		let journal = journal.activate().unwrap();
		fs::write(root.join("file.txt"), "after").unwrap();
		fs::write(&lock, "after lock").unwrap();
		drop(journal);

		let _journal = Journal::begin(root, &lock).unwrap();
		assert_eq!(fs::read_to_string(root.join("file.txt")).unwrap(), "before");
		assert_eq!(fs::read_to_string(&lock).unwrap(), "before lock");
		assert!(!root.join(ACTIVE_DIR).exists());
	}
}
