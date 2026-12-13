//! Planning of a single artifact: decides, without writing anything, what has to be created,
//! updated, deleted, preserved or rejected.
//!
//! Three states are compared for every file:
//!
//! * **upstream** – the entry at the commit that is being synchronized,
//! * **base** – the entry at the previously synchronized (locked) commit, if known,
//! * **local** – what currently lies in the project directory.
//!
//! A local file counts as *modified* when it exists and differs from the base. Without a base
//! (first sync) every existing file that differs from upstream counts as modified. A file that
//! already equals upstream is never a conflict.

use std::collections::BTreeMap;

use crate::config::ConflictPolicy;
use crate::error::{Error, Result};
use crate::git::{EntryKind, TreeEntry};
use crate::object::{HashAlgo, ObjectId};
use crate::paths;
use crate::workspace::{LocalState, Workspace};

/// Everything the planner needs to know about one artifact.
#[derive(Debug, Clone, Copy)]
pub struct ArtifactSpec<'a> {
	pub source: &'a str,
	pub commit: &'a ObjectId,
	pub remote: &'a str,
	pub local: &'a str,
	pub policy: ConflictPolicy,
	pub algo: HashAlgo,
}

/// Why a file is going to be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteKind {
	/// The file does not exist locally.
	Create,
	/// The file exists, was not modified locally and differs from upstream.
	Update,
	/// The file was modified locally and the `overwrite` policy replaces it.
	Overwrite,
}

/// A file to write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedWrite {
	pub entry: TreeEntry,
	pub local: String,
	pub kind: WriteKind,
}

/// A local change that the `reject` policy refuses to touch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
	pub path: String,
	pub reason: &'static str,
}

/// The outcome of planning one artifact.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ArtifactPlan {
	pub writes: Vec<PlannedWrite>,
	pub deletes: Vec<String>,
	pub preserved: Vec<String>,
	pub rejected: Vec<Rejection>,
	pub unchanged: usize,
}

const REASON_MODIFIED: &str = "modified locally";
const REASON_BLOCKED: &str = "occupied by an incompatible entry";
const REASON_DELETED_UPSTREAM: &str = "modified locally but removed upstream";

enum Decision {
	Proceed,
	Skip,
}

impl ArtifactPlan {
	fn decide(&mut self, policy: ConflictPolicy, path: &str, reason: &'static str) -> Decision {
		match policy {
			ConflictPolicy::Overwrite => Decision::Proceed,
			ConflictPolicy::Preserve => {
				self.preserved.push(path.to_owned());
				Decision::Skip
			}
			ConflictPolicy::Reject => {
				self.rejected.push(Rejection {
					path: path.to_owned(),
					reason,
				});
				Decision::Skip
			}
		}
	}
}

fn map_entries<'a>(
	spec: &ArtifactSpec<'_>,
	entries: &'a [TreeEntry],
) -> Result<BTreeMap<String, &'a TreeEntry>> {
	let mut mapped = BTreeMap::new();
	for entry in entries {
		if entry.kind == EntryKind::Submodule {
			return Err(Error::GitOutput(format!(
				"{}: submodule '{}' cannot be synchronized as a file or directory",
				spec.source, entry.path
			)));
		}
		let local = paths::map_to_local(spec.remote, spec.local, &entry.path).ok_or_else(|| {
			Error::GitOutput(format!(
				"entry '{}' is outside of the requested path '{}'",
				entry.path, spec.remote
			))
		})?;
		if local.is_empty() {
			return Err(Error::Config(format!(
				"'{}' of source '{}' is a file, so its `local` path must not be empty",
				spec.remote, spec.source
			)));
		}
		if mapped.insert(local.clone(), entry).is_some() {
			return Err(Error::GitOutput(format!(
				"multiple repository entries map to local path '{local}'"
			)));
		}
	}
	Ok(mapped)
}

fn planned_write(entry: &TreeEntry, local: &str, kind: WriteKind) -> PlannedWrite {
	PlannedWrite {
		entry: entry.clone(),
		local: local.to_owned(),
		kind,
	}
}

fn plan_upstream_entry(
	spec: &ArtifactSpec<'_>,
	plan: &mut ArtifactPlan,
	local: &str,
	entry: &TreeEntry,
	context: (Option<&TreeEntry>, &LocalState, Option<&BTreeMap<String, &TreeEntry>>),
) -> Result<()> {
	let (base_entry, state, base) = context;
	match state {
		LocalState::Missing => plan
			.writes
			.push(planned_write(entry, local, WriteKind::Create)),
		LocalState::Entry(current) if current.matches(entry) => plan.unchanged += 1,
		LocalState::Entry(current) => plan_changed_entry(spec, plan, local, entry, (base_entry, current)),
		LocalState::Blocked if spec.policy == ConflictPolicy::Overwrite => {
			plan.deletes.push(local.to_owned());
			plan
				.writes
				.push(planned_write(entry, local, WriteKind::Overwrite));
		}
		LocalState::Blocked => {
			if workspace.directory_matches_base(local, base, spec.algo)? {
				plan.deletes.push(local.to_owned());
				plan
					.writes
					.push(planned_write(entry, local, WriteKind::Update));
			} else {
				plan.decide(spec.policy, local, REASON_BLOCKED);
			}
		}
	}
	Ok(())
}

fn plan_changed_entry(
	spec: &ArtifactSpec<'_>,
	plan: &mut ArtifactPlan,
	local: &str,
	entry: &TreeEntry,
	ids: (Option<&TreeEntry>, &crate::workspace::LocalEntry),
) {
	if ids.0.is_some_and(|base| ids.1.matches(base)) {
		plan
			.writes
			.push(planned_write(entry, local, WriteKind::Update));
		return;
	}
	if matches!(
		plan.decide(spec.policy, local, REASON_MODIFIED),
		Decision::Proceed
	) {
		plan
			.writes
			.push(planned_write(entry, local, WriteKind::Overwrite));
	}
}

fn plan_removed_entry(
	spec: &ArtifactSpec<'_>,
	plan: &mut ArtifactPlan,
	local: &str,
	base_entry: &TreeEntry,
	state: LocalState,
) {
	match state {
		LocalState::Missing => {}
		LocalState::Entry(current) if current.matches(base_entry) => {
			plan.deletes.push(local.to_owned());
		}
		LocalState::Entry(_) => {
			if matches!(
				plan.decide(spec.policy, local, REASON_DELETED_UPSTREAM),
				Decision::Proceed
			) {
				plan.deletes.push(local.to_owned());
			}
		}
		LocalState::Blocked if spec.policy == ConflictPolicy::Overwrite => {
			plan.deletes.push(local.to_owned());
		}
		LocalState::Blocked => {
			plan.decide(spec.policy, local, REASON_BLOCKED);
		}
	}
}

/// Plans one artifact. `base` is the listing of the previously synchronized commit, if available.
pub fn plan_artifact(
	spec: &ArtifactSpec<'_>,
	upstream: &[TreeEntry],
	base: Option<&[TreeEntry]>,
	workspace: &Workspace,
) -> Result<ArtifactPlan> {
	let upstream = map_entries(spec, upstream)?;
	let base = base.map(|entries| map_entries(spec, entries)).transpose()?;

	if upstream.is_empty() {
		if base.as_ref().is_none_or(BTreeMap::is_empty) {
			return Err(Error::RemotePathNotFound {
				source_name: spec.source.to_owned(),
				path: spec.remote.to_owned(),
				commit: spec.commit.to_string(),
			});
		}
		log::warn!(
			"{}: '{}' no longer exists upstream; previously synced files are going to be removed",
			spec.source,
			spec.remote
		);
	}

	let base_entry = |local: &str| base.as_ref().and_then(|map| map.get(local)).copied();
	let mut plan = ArtifactPlan::default();

	for (local, entry) in &upstream {
		let state = workspace.inspect(local, spec.algo)?;
		plan_upstream_entry(
			spec,
			&mut plan,
			local,
			entry,
			(base_entry(local), &state, base.as_ref()),
		)?;
	}

	let Some(base) = &base else {
		return Ok(plan);
	};
	for (local, base_entry) in base {
		if upstream.contains_key(local) {
			continue;
		}
		plan_removed_entry(
			spec,
			&mut plan,
			local,
			base_entry,
			workspace.inspect(local, spec.algo)?,
		);
	}
	Ok(plan)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::object::blob_id;
	use std::fs;

	const COMMIT: &str = "1111111111111111111111111111111111111111";

	fn entry(path: &str, content: &str) -> TreeEntry {
		TreeEntry {
			path: path.to_owned(),
			kind: EntryKind::File { executable: false },
			id: blob_id(HashAlgo::Sha1, content.as_bytes()),
		}
	}

	struct Fixture {
		dir: tempfile::TempDir,
		workspace: Workspace,
		commit: ObjectId,
	}

	impl Fixture {
		fn new() -> Self {
			let dir = tempfile::tempdir().unwrap();
			Self {
				workspace: Workspace::new(dir.path().to_path_buf()),
				dir,
				commit: ObjectId::parse(COMMIT).unwrap(),
			}
		}

		fn put(&self, rel: &str, content: &str) {
			let path = self.dir.path().join(rel);
			fs::create_dir_all(path.parent().unwrap()).unwrap();
			fs::write(path, content).unwrap();
		}

		fn plan(
			&self,
			policy: ConflictPolicy,
			upstream: &[TreeEntry],
			base: Option<&[TreeEntry]>,
		) -> Result<ArtifactPlan> {
			let spec = ArtifactSpec {
				source: "s",
				commit: &self.commit,
				remote: "src",
				local: "vendor",
				policy,
				algo: HashAlgo::Sha1,
			};
			plan_artifact(&spec, upstream, base, &self.workspace)
		}
	}

	#[test]
	fn creates_missing_and_skips_identical() {
		let fx = Fixture::new();
		fx.put("vendor/same.txt", "same");
		let upstream = [entry("src/same.txt", "same"), entry("src/new.txt", "new")];
		let plan = fx.plan(ConflictPolicy::Reject, &upstream, None).unwrap();
		assert_eq!(plan.unchanged, 1);
		assert_eq!(plan.writes.len(), 1);
		let write = plan.writes.first().unwrap();
		assert_eq!(write.local, "vendor/new.txt");
		assert_eq!(write.kind, WriteKind::Create);
	}

	#[test]
	fn updates_unmodified_files_without_conflict() {
		let fx = Fixture::new();
		fx.put("vendor/a.txt", "v1");
		let base = [entry("src/a.txt", "v1")];
		let upstream = [entry("src/a.txt", "v2")];
		let plan = fx
			.plan(ConflictPolicy::Reject, &upstream, Some(&base))
			.unwrap();
		assert_eq!(plan.writes.first().unwrap().kind, WriteKind::Update);
		assert!(plan.rejected.is_empty());
	}

	#[test]
	fn applies_conflict_policies_to_modified_files() {
		let fx = Fixture::new();
		fx.put("vendor/a.txt", "mine");
		let base = [entry("src/a.txt", "v1")];
		let upstream = [entry("src/a.txt", "v2")];

		let overwrite = fx
			.plan(ConflictPolicy::Overwrite, &upstream, Some(&base))
			.unwrap();
		assert_eq!(overwrite.writes.first().unwrap().kind, WriteKind::Overwrite);

		let preserve = fx
			.plan(ConflictPolicy::Preserve, &upstream, Some(&base))
			.unwrap();
		assert!(preserve.writes.is_empty());
		assert_eq!(preserve.preserved, vec!["vendor/a.txt"]);

		let reject = fx
			.plan(ConflictPolicy::Reject, &upstream, Some(&base))
			.unwrap();
		assert!(reject.writes.is_empty());
		assert_eq!(reject.rejected.first().unwrap().path, "vendor/a.txt");
	}

	#[test]
	fn first_sync_treats_differing_existing_files_as_modified() {
		let fx = Fixture::new();
		fx.put("vendor/a.txt", "mine");
		let upstream = [entry("src/a.txt", "theirs")];
		let plan = fx.plan(ConflictPolicy::Reject, &upstream, None).unwrap();
		assert_eq!(plan.rejected.len(), 1);
	}

	#[test]
	fn deletes_files_removed_upstream_unless_modified() {
		let fx = Fixture::new();
		fx.put("vendor/gone.txt", "old");
		fx.put("vendor/edited.txt", "mine");
		fx.put("vendor/keep.txt", "k");
		let base = [
			entry("src/gone.txt", "old"),
			entry("src/edited.txt", "orig"),
			entry("src/keep.txt", "k"),
		];
		let upstream = [entry("src/keep.txt", "k")];

		let preserve = fx
			.plan(ConflictPolicy::Preserve, &upstream, Some(&base))
			.unwrap();
		assert_eq!(preserve.deletes, vec!["vendor/gone.txt"]);
		assert_eq!(preserve.preserved, vec!["vendor/edited.txt"]);

		let overwrite = fx
			.plan(ConflictPolicy::Overwrite, &upstream, Some(&base))
			.unwrap();
		assert_eq!(
			overwrite.deletes,
			vec!["vendor/edited.txt", "vendor/gone.txt"]
		);
	}

	#[cfg(unix)]
	#[test]
	fn updates_executable_mode_even_when_content_is_unchanged() {
		let fx = Fixture::new();
		fx.put("vendor/a.txt", "same");
		let base = [entry("src/a.txt", "same")];
		let upstream = [TreeEntry {
			kind: EntryKind::File { executable: true },
			..entry("src/a.txt", "same")
		}];
		let plan = fx
			.plan(ConflictPolicy::Reject, &upstream, Some(&base))
			.unwrap();
		assert_eq!(plan.writes.len(), 1);
		assert_eq!(plan.writes.first().unwrap().kind, WriteKind::Update);
		assert!(plan.rejected.is_empty());
	}

	#[test]
	fn submodules_are_rejected_instead_of_silently_disappearing() {
		let fx = Fixture::new();
		let upstream = [TreeEntry {
			kind: EntryKind::Submodule,
			..entry("src/module", "commit")
		}];
		assert!(fx.plan(ConflictPolicy::Reject, &upstream, None).is_err());
	}

	#[test]
	fn upstream_kind_change_is_not_a_local_modification() {
		let fx = Fixture::new();
		fx.put("vendor/a.txt", "target");
		let base = [entry("src/a.txt", "target")];
		let upstream = [TreeEntry {
			kind: EntryKind::Symlink,
			..entry("src/a.txt", "target")
		}];
		let plan = fx
			.plan(ConflictPolicy::Reject, &upstream, Some(&base))
			.unwrap();
		assert_eq!(plan.writes.len(), usize::from(cfg!(unix)));
		assert!(plan.rejected.is_empty());
	}

	#[test]
	fn preserve_and_reject_protect_a_locally_changed_directory() {
		let fx = Fixture::new();
		fx.put("vendor/a.txt/local.txt", "local addition");
		let base = [entry("src/a.txt/old.txt", "old")];
		let upstream = [entry("src/a.txt", "file")];
		for policy in [ConflictPolicy::Preserve, ConflictPolicy::Reject] {
			let plan = fx.plan(policy, &upstream, Some(&base)).unwrap();
			assert!(plan.deletes.is_empty());
			assert!(plan.writes.is_empty());
			assert_eq!(plan.preserved.len(), usize::from(policy == ConflictPolicy::Preserve));
			assert_eq!(plan.rejected.len(), usize::from(policy == ConflictPolicy::Reject));
		}
	}

	#[test]
	fn replaces_an_unmodified_base_directory_during_a_type_transition() {
		let fx = Fixture::new();
		fx.put("vendor/a.txt/old.txt", "old");
		let base = [entry("src/a.txt/old.txt", "old")];
		let upstream = [entry("src/a.txt", "file")];
		let plan = fx
			.plan(ConflictPolicy::Reject, &upstream, Some(&base))
			.unwrap();
		assert_eq!(plan.deletes, vec!["vendor/a.txt"]);
		assert_eq!(plan.writes.len(), 1);
		assert!(plan.rejected.is_empty());
	}

	#[test]
	fn missing_remote_path_is_an_error_without_base() {
		let fx = Fixture::new();
		let result = fx.plan(ConflictPolicy::Reject, &[], None);
		assert!(matches!(result, Err(Error::RemotePathNotFound { .. })));
	}

	#[test]
	fn blocked_paths_depend_on_policy() {
		let fx = Fixture::new();
		fx.put("vendor/a.txt/inner", "x");
		let upstream = [entry("src/a.txt", "v")];
		let overwrite = fx.plan(ConflictPolicy::Overwrite, &upstream, None).unwrap();
		assert_eq!(overwrite.deletes, vec!["vendor/a.txt"]);
		assert_eq!(overwrite.writes.len(), 1);
		assert_eq!(
			fx
				.plan(ConflictPolicy::Preserve, &upstream, None)
				.unwrap()
				.preserved
				.len(),
			1
		);
		assert_eq!(
			fx
				.plan(ConflictPolicy::Reject, &upstream, None)
				.unwrap()
				.rejected
				.len(),
			1
		);
	}
}
