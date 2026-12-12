//! Backends that deliver file contents for entries selected by the planner.
//!
//! * [`ObjectsProvider`] downloads exactly the needed blobs in one batch and streams them out of
//!   `git cat-file --batch`.
//! * [`SparseProvider`] lets git materialize the selected paths through `sparse-checkout` in a
//!   scratch work tree and copies the files from there.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::git::{BlobReader, EntryKind, GitRepo, TreeEntry};
use crate::object::ObjectId;
use crate::workspace::os_str_bytes;

/// Source of file contents for already planned entries.
pub trait ContentProvider {
	/// Called once with every entry that is going to be written, so that content can be
	/// fetched in a single batch.
	fn prepare(&mut self, entries: &[&TreeEntry]) -> Result<()>;

	/// Streams the content of `entry` into `out`. For symlinks the content is the link target.
	fn copy_to<W: Write>(&mut self, entry: &TreeEntry, out: &mut W) -> Result<()>;
}

/// Backend that fetches blobs by id.
pub struct ObjectsProvider<'a> {
	repo: &'a GitRepo,
	reader: Option<BlobReader>,
}

impl<'a> ObjectsProvider<'a> {
	pub fn new(repo: &'a GitRepo) -> Self {
		Self { repo, reader: None }
	}
}

impl ContentProvider for ObjectsProvider<'_> {
	fn prepare(&mut self, entries: &[&TreeEntry]) -> Result<()> {
		let unique: BTreeSet<&ObjectId> = entries.iter().map(|entry| &entry.id).collect();
		let ids: Vec<ObjectId> = unique.into_iter().cloned().collect();
		log::debug!("downloading {} blob(s)", ids.len());
		if let Err(error) = self.repo.fetch_blobs(&ids) {
			// Correctness is preserved: git fetches missing blobs lazily, one by one.
			log::warn!("batch download failed ({error}); falling back to on-demand fetching");
		}
		Ok(())
	}

	fn copy_to<W: Write>(&mut self, entry: &TreeEntry, out: &mut W) -> Result<()> {
		let reader = match &mut self.reader {
			Some(reader) => reader,
			slot @ None => slot.insert(self.repo.blob_reader()?),
		};
		reader.read_into(&entry.id, out)
	}
}

/// Backend that relies on git's sparse checkout.
pub struct SparseProvider<'a> {
	repo: &'a GitRepo,
	commit: &'a ObjectId,
	stage: Option<PathBuf>,
}

impl<'a> SparseProvider<'a> {
	pub fn new(repo: &'a GitRepo, commit: &'a ObjectId) -> Self {
		Self {
			repo,
			commit,
			stage: None,
		}
	}
}

impl ContentProvider for SparseProvider<'_> {
	fn prepare(&mut self, entries: &[&TreeEntry]) -> Result<()> {
		let patterns: Vec<String> = entries
			.iter()
			.map(|entry| sparse_pattern(&entry.path))
			.collect();
		let stage = self.repo.checkout_sparse(self.commit, &patterns)?;
		self.stage = Some(stage.to_path_buf());
		Ok(())
	}

	fn copy_to<W: Write>(&mut self, entry: &TreeEntry, out: &mut W) -> Result<()> {
		let stage = self
			.stage
			.as_deref()
			.ok_or_else(|| Error::GitOutput("sparse checkout was not prepared".to_owned()))?;
		let path = entry
			.path
			.split('/')
			.fold(stage.to_path_buf(), |path, component| path.join(component));
		copy_staged(&path, entry.kind, out)
	}
}

fn copy_staged<W: Write>(path: &Path, kind: EntryKind, out: &mut W) -> Result<()> {
	let is_link = fs::symlink_metadata(path)
		.map_err(Error::io(path))?
		.is_symlink();
	if kind == EntryKind::Symlink && is_link {
		let target = fs::read_link(path).map_err(Error::io(path))?;
		return out
			.write_all(&os_str_bytes(target.as_os_str()))
			.map_err(Error::io(path));
	}
	let mut file = File::open(path).map_err(Error::io(path))?;
	io::copy(&mut file, out).map(drop).map_err(Error::io(path))
}

/// Builds an anchored, escaped no-cone sparse-checkout pattern for an exact path.
pub fn sparse_pattern(path: &str) -> String {
	let mut pattern = String::with_capacity(path.len() + 1);
	pattern.push('/');
	for character in path.chars() {
		if matches!(character, '\\' | '*' | '?' | '[' | ' ') {
			pattern.push('\\');
		}
		pattern.push(character);
	}
	pattern
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn escapes_sparse_patterns() {
		assert_eq!(sparse_pattern("src/a.rs"), "/src/a.rs");
		assert_eq!(sparse_pattern("a b/c*d"), "/a\\ b/c\\*d");
	}
}
