//! Orchestration of a synchronization run.
//!
//! 1. **Prepare** – for every source: fetch the target commit (shallow, without blobs), list the
//!    requested paths and build a plan for each artifact. Nothing is written to the project.
//! 2. **Check** – if the `reject` policy found local changes, abort before any write.
//! 3. **Apply** – download the needed blobs in one batch per source, write/delete files and
//!    record the synchronized commit in the lock file.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::backend::{ContentProvider, ObjectsProvider, SparseProvider};
use crate::config::{Artifact, Backend, Config, ConflictPolicy, Source};
use crate::error::{Error, Result};
use crate::git::{EntryKind, GitRepo, TreeEntry};
use crate::journal::{ActiveJournal, Journal};
use crate::lock::{Lock, artifact_key};
use crate::object::ObjectId;
use crate::plan::{ArtifactPlan, ArtifactSpec, PlannedWrite, WriteKind, plan_artifact};
use crate::workspace::{Workspace, source_cache_name};

const DEFAULT_CACHE_DIR: &str = ".git-inter/cache";

/// Options of one `sync` invocation.
#[derive(Debug, Clone)]
pub struct SyncOptions {
	pub config_path: PathBuf,
	pub lock_path: PathBuf,
	/// Names of the sources to synchronize; empty means all of them.
	pub sources: Vec<String>,
	/// Use the commits from the lock file instead of resolving revisions.
	pub locked: bool,
	/// Plan only; do not write project files or the lock file. The cache may be updated.
	pub dry_run: bool,
	/// Overrides every conflict policy from the configuration.
	pub on_conflict: Option<ConflictPolicy>,
	pub backend: Option<Backend>,
	pub cache_dir: Option<PathBuf>,
}

/// Counters of a finished (or planned) run.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SyncReport {
	pub written: usize,
	pub deleted: usize,
	pub preserved: usize,
	pub unchanged: usize,
}

impl SyncReport {
	fn add(&mut self, plan: &ArtifactPlan) {
		self.written += plan.writes.len();
		self.deleted += plan.deletes.len();
		self.preserved += plan.preserved.len();
		self.unchanged += plan.unchanged;
	}
}

struct PreparedArtifact<'a> {
	artifact: &'a Artifact,
	plan: ArtifactPlan,
}

struct PreparedSource<'a> {
	name: &'a str,
	repo: GitRepo,
	commit: ObjectId,
	artifacts: Vec<PreparedArtifact<'a>>,
}

struct Context<'cfg, 'lock> {
	config: &'cfg Config,
	lock: &'lock Lock,
	workspace: Workspace,
	root: PathBuf,
	cache_dir: PathBuf,
	locked: bool,
	policy_override: Option<ConflictPolicy>,
}

/// Runs a synchronization.
pub fn run(options: &SyncOptions) -> Result<SyncReport> {
	let config_path = absolute_path(&options.config_path)?;
	let lock_path = absolute_path(&options.lock_path)?;
	let root = project_root(&config_path);
	Journal::recover_interrupted(&root, &lock_path)?;
	let config = Config::load(&config_path)?;
	let mut lock = Lock::load(&lock_path)?;
	let selected = select_sources(&config, &options.sources)?;

	let cache_dir = match options
		.cache_dir
		.as_ref()
		.or(config.settings.cache_dir.as_ref())
	{
		Some(dir) => root.join(dir),
		None => root.join(DEFAULT_CACHE_DIR),
	};
	let backend = options.backend.unwrap_or(config.settings.backend);

	if selected.is_empty() {
		log::info!("nothing to synchronize: no artifacts are configured");
		return Ok(SyncReport::default());
	}
	ensure_cache_dir(&cache_dir)?;

	let prepared = {
		let context = Context {
			config: &config,
			lock: &lock,
			workspace: Workspace::new(root.clone()),
			root,
			cache_dir,
			locked: options.locked,
			policy_override: options.on_conflict,
		};
		let mut prepared = Vec::with_capacity(selected.len());
		for name in &selected {
			prepared.push(prepare_source(&context, name)?);
		}
		(prepared, context.workspace)
	};
	let (prepared, workspace) = prepared;

	let rejected: Vec<String> = prepared
		.iter()
		.flat_map(|source| source.artifacts.iter())
		.flat_map(|prepared_artifact| prepared_artifact.plan.rejected.iter())
		.map(|rejection| format!("{} ({})", rejection.path, rejection.reason))
		.collect();
	if !rejected.is_empty() {
		return Err(Error::Rejected(rejected));
	}

	let mut report = SyncReport::default();
	for source in &prepared {
		for prepared_artifact in &source.artifacts {
			report.add(&prepared_artifact.plan);
		}
	}

	if options.dry_run {
		for source in &prepared {
			log_plan(source);
		}
		log::info!("dry run: {}", describe(&report));
		return Ok(report);
	}

	let journal = Journal::begin(workspace.root(), &lock_path)?;
	save_journal_paths(&journal, &prepared)?;
	journal.save_lock()?;
	let journal = journal.activate()?;
	let result = apply_all(&mut ApplyContext {
		backend,
		workspace: &workspace,
		prepared: &prepared,
		journal: &journal,
		lock: &mut lock,
		options,
		lock_path: &lock_path,
		config: &config,
	});
	match result {
		Ok(()) => journal.commit()?,
		Err(error) => {
			journal.rollback()?;
			return Err(error);
		}
	}

	log::info!("done: {}", describe(&report));
	Ok(report)
}

fn save_journal_paths(journal: &Journal, prepared: &[PreparedSource<'_>]) -> Result<()> {
	for source in prepared {
		for prepared_artifact in &source.artifacts {
			save_artifact_paths(journal, &prepared_artifact.plan)?;
		}
	}
	Ok(())
}

fn save_artifact_paths(journal: &Journal, plan: &ArtifactPlan) -> Result<()> {
	for write in &plan.writes {
		journal.save_project_path(&write.local)?;
	}
	for local in &plan.deletes {
		journal.save_project_path(local)?;
	}
	Ok(())
}

struct ApplyContext<'a> {
	backend: Backend,
	workspace: &'a Workspace,
	prepared: &'a [PreparedSource<'a>],
	journal: &'a ActiveJournal,
	lock: &'a mut Lock,
	options: &'a SyncOptions,
	lock_path: &'a Path,
	config: &'a Config,
}

fn apply_all(context: &mut ApplyContext<'_>) -> Result<()> {
	let ApplyContext {
		backend,
		workspace,
		prepared,
		journal,
		lock,
		options,
		lock_path,
		config,
	} = context;
	for source in prepared.iter() {
		apply_source(*backend, workspace, source, journal)?;
		lock
			.sources
			.insert(source.name.to_owned(), source.commit.clone());
		for prepared_artifact in &source.artifacts {
			let artifact = prepared_artifact.artifact;
			let key = artifact_key(source.name, &artifact.remote, &artifact.local);
			lock.artifacts.insert(key, source.commit.clone());
		}
		lock.save(lock_path)?;
	}

	if options.sources.is_empty() {
		lock
			.sources
			.retain(|name, _| config.sources.contains_key(name));
		let valid: std::collections::BTreeSet<String> = config
			.artifacts
			.iter()
			.map(|artifact| artifact_key(&artifact.source, &artifact.remote, &artifact.local))
			.collect();
		lock.artifacts.retain(|key, _| valid.contains(key));
	}
	lock.save(lock_path)
}

fn describe(report: &SyncReport) -> String {
	format!(
		"{} written, {} deleted, {} preserved, {} unchanged",
		report.written, report.deleted, report.preserved, report.unchanged
	)
}

fn absolute_path(path: &Path) -> Result<PathBuf> {
	std::path::absolute(path).map_err(Error::io(path))
}

fn project_root(config_path: &Path) -> PathBuf {
	match config_path.parent() {
		Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
		_ => PathBuf::from("."),
	}
}

fn select_sources<'a>(config: &'a Config, requested: &'a [String]) -> Result<Vec<&'a str>> {
	if requested.is_empty() {
		return Ok(
			config
				.sources
				.keys()
				.map(String::as_str)
				.filter(|name| config.artifacts_of(name).next().is_some())
				.collect(),
		);
	}
	requested
		.iter()
		.map(|name| match config.sources.get_key_value(name.as_str()) {
			Some((key, _)) => Ok(key.as_str()),
			None => Err(Error::Config(format!("unknown source '{name}'"))),
		})
		.collect()
}

/// Creates the cache directory and makes it ignore itself in the surrounding git repository.
fn ensure_cache_dir(cache_dir: &Path) -> Result<()> {
	fs::create_dir_all(cache_dir).map_err(Error::io(cache_dir))?;
	let ignore = cache_dir.join(".gitignore");
	match fs::OpenOptions::new()
		.write(true)
		.create_new(true)
		.open(&ignore)
	{
		Ok(mut file) => {
			use std::io::Write;
			file.write_all(b"*\n").map_err(Error::io(&ignore))
		}
		Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
		Err(error) => Err(Error::io(&ignore)(error)),
	}
}

/// Relative local paths of the project are resolved against the project root.
fn resolve_repository(root: &Path, repository: &str) -> String {
	let repository = repository.trim();
	if !repository.contains("://") {
		let candidate = if Path::new(repository).is_absolute() {
			PathBuf::from(repository)
		} else {
			root.join(repository)
		};
		if candidate.is_dir()
			&& let Ok(absolute) = candidate.canonicalize()
		{
			return absolute.to_string_lossy().into_owned();
		}
	}
	repository.to_owned()
}

fn prepare_source<'cfg>(
	context: &Context<'cfg, '_>,
	name: &'cfg str,
) -> Result<PreparedSource<'cfg>> {
	let source = context
		.config
		.sources
		.get(name)
		.ok_or_else(|| Error::Config(format!("unknown source '{name}'")))?;
	let url = resolve_repository(&context.root, &source.repository);
	let locked_commit = context.lock.sources.get(name);
	let repo = GitRepo::open(
		&context.cache_dir.join(source_cache_name(name)),
		&url,
		source.commit.as_ref().or(locked_commit),
	)?;
	let commit = resolve_commit(&repo, name, source, locked_commit, context.locked)?;
	log::info!("{name}: target commit {commit}");

	let mut artifacts = Vec::new();
	for artifact in context.config.artifacts_of(name) {
		let upstream = repo.list_tree(&commit, &artifact.remote)?;
		let key = artifact_key(name, &artifact.remote, &artifact.local);
		let base = match context.lock.artifacts.get(&key) {
			Some(previous) if *previous == commit => Some(previous),
			Some(previous) => match repo.ensure_commit(previous) {
				Ok(()) => Some(previous),
				Err(error) => {
					log::warn!(
						"{name}: previously synced commit {previous} is unavailable ({error}); \
                         upstream removals cannot be detected and differing local files count as modified"
					);
					None
				}
			},
			None => None,
		};
		let base_entries: Option<Vec<TreeEntry>> = match base {
			Some(previous) if *previous == commit => Some(upstream.clone()),
			Some(previous) => Some(repo.list_tree(previous, &artifact.remote)?),
			None => None,
		};
		let policy = context
			.policy_override
			.or(artifact.on_conflict)
			.unwrap_or(context.config.settings.on_conflict);
		let spec = ArtifactSpec {
			source: name,
			commit: &commit,
			remote: &artifact.remote,
			local: &artifact.local,
			policy,
			algo: repo.algo(),
		};
		let plan = plan_artifact(
			&spec,
			&upstream,
			base_entries.as_deref(),
			&context.workspace,
		)?;
		artifacts.push(PreparedArtifact { artifact, plan });
	}

	Ok(PreparedSource {
		name,
		repo,
		commit,
		artifacts,
	})
}

fn resolve_commit(
	repo: &GitRepo,
	name: &str,
	source: &Source,
	locked: Option<&ObjectId>,
	use_lock: bool,
) -> Result<ObjectId> {
	if use_lock {
		let Some(commit) = locked else {
			return Err(Error::LockMismatch(format!(
				"source '{name}' is not locked"
			)));
		};
		if let Some(pin) = &source.commit
			&& pin != commit
		{
			return Err(Error::LockMismatch(format!(
				"source '{name}' is pinned to {pin} but locked at {commit}"
			)));
		}
		repo.ensure_commit(commit)?;
		return Ok(commit.clone());
	}
	match (&source.commit, &source.branch) {
		(Some(pin), _) => {
			repo.ensure_commit(pin)?;
			Ok(pin.clone())
		}
		(None, branch) => repo.fetch_revision(branch.as_deref().unwrap_or("HEAD")),
	}
}

fn apply_source(
	backend: Backend,
	workspace: &Workspace,
	source: &PreparedSource<'_>,
	journal: &ActiveJournal,
) -> Result<()> {
	log::info!("{}: applying changes", source.name);
	match backend {
		Backend::Objects => apply_with(
			workspace,
			&mut ObjectsProvider::new(&source.repo),
			source,
			journal,
		),
		Backend::SparseCheckout => apply_with(
			workspace,
			&mut SparseProvider::new(&source.repo, &source.commit),
			source,
			journal,
		),
	}
}

fn apply_with<P: ContentProvider>(
	workspace: &Workspace,
	provider: &mut P,
	source: &PreparedSource<'_>,
	journal: &ActiveJournal,
) -> Result<()> {
	let entries: Vec<&TreeEntry> = source
		.artifacts
		.iter()
		.flat_map(|prepared| prepared.plan.writes.iter().map(|write| &write.entry))
		.collect();
	if !entries.is_empty() {
		provider.prepare(&entries)?;
	}

	let mut deletes: Vec<(&str, &str)> = source
		.artifacts
		.iter()
		.flat_map(|prepared| {
			prepared
				.plan
				.deletes
				.iter()
				.map(|path| (path.as_str(), prepared.artifact.local.as_str()))
		})
		.collect();
	deletes.sort_by_key(|(path, _)| std::cmp::Reverse(path.matches('/').count()));
	for (local, boundary) in deletes {
		workspace.remove(local, boundary)?;
		log::info!("delete {local}");
	}
	for prepared in &source.artifacts {
		for write in &prepared.plan.writes {
			journal.prepare_project_path(&write.local)?;
			write_entry(workspace, provider, write)?;
			log::info!("{} {}", verb(write.kind), write.local);
		}
		for local in &prepared.plan.preserved {
			log::warn!("preserved local changes in {local}");
		}
	}
	Ok(())
}

fn write_entry<P: ContentProvider>(
	workspace: &Workspace,
	provider: &mut P,
	write: &PlannedWrite,
) -> Result<()> {
	match write.entry.kind {
		EntryKind::File { executable } => workspace.write_file(&write.local, executable, |file| {
			provider.copy_to(&write.entry, file)
		}),
		EntryKind::Symlink => {
			let mut target = Vec::new();
			provider.copy_to(&write.entry, &mut target)?;
			workspace.write_symlink(&write.local, &target)
		}
		EntryKind::Submodule => Err(Error::GitOutput(format!(
			"submodule '{}' reached the writer",
			write.entry.path
		))),
	}
}

fn verb(kind: WriteKind) -> &'static str {
	match kind {
		WriteKind::Create => "create",
		WriteKind::Update => "update",
		WriteKind::Overwrite => "overwrite",
	}
}

fn log_plan(source: &PreparedSource<'_>) {
	for prepared in &source.artifacts {
		for write in &prepared.plan.writes {
			log::info!("would {} {}", verb(write.kind), write.local);
		}
		for local in &prepared.plan.deletes {
			log::info!("would delete {local}");
		}
		for local in &prepared.plan.preserved {
			log::warn!("would preserve local changes in {local}");
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::process::Command;

	struct Fixture {
		_project: tempfile::TempDir,
		remote: tempfile::TempDir,
		root: PathBuf,
		config: PathBuf,
		lock: PathBuf,
	}

	impl Fixture {
		fn new() -> Self {
			let project = tempfile::tempdir().unwrap();
			let remote = tempfile::tempdir().unwrap();
			let root = project.path().join("project");
			fs::create_dir(&root).unwrap();
			git(remote.path(), &["init", "--quiet"]);
			git(remote.path(), &["config", "user.name", "Test"]);
			git(remote.path(), &["config", "user.email", "test@example.com"]);
			git(remote.path(), &["config", "commit.gpgsign", "false"]);
			fs::write(remote.path().join("file.txt"), "one").unwrap();
			git(remote.path(), &["add", "file.txt"]);
			git(remote.path(), &["commit", "--quiet", "-m", "one"]);
			let config = root.join(".gitinter");
			let lock = root.join(".gitinter.lock");
			let repository = remote.path().to_string_lossy().replace('\\', "/");
			let repository = format!("file:///{repository}");
			fs::write(&config, format!("[source \"local\"]\n repository = \"{repository}\"\n[artifact \"local\"]\n source = \"\"\n target = \"vendor\"\n")).unwrap();
			Self {
				_project: project,
				remote,
				root,
				config,
				lock,
			}
		}

		fn options(&self) -> SyncOptions {
			SyncOptions {
				config_path: self.config.clone(),
				lock_path: self.lock.clone(),
				sources: Vec::new(),
				locked: false,
				dry_run: false,
				on_conflict: None,
				backend: None,
				cache_dir: None,
			}
		}

		fn commit(&self, message: &str) {
			git(self.remote.path(), &["add", "-A"]);
			git(self.remote.path(), &["commit", "--quiet", "-m", message]);
		}
	}

	fn git(directory: &Path, args: &[&str]) {
		let output = Command::new("git")
			.current_dir(directory)
			.args(args)
			.output()
			.unwrap();
		assert!(
			output.status.success(),
			"git {args:?}: {}",
			String::from_utf8_lossy(&output.stderr)
		);
	}

	#[test]
	fn synchronizes_file_directory_transitions_and_preserves_base() {
		let fx = Fixture::new();
		run(&fx.options()).unwrap();
		assert_eq!(
			fs::read_to_string(fx.root.join("vendor/file.txt")).unwrap(),
			"one"
		);
		fs::remove_file(fx.remote.path().join("file.txt")).unwrap();
		fs::create_dir(fx.remote.path().join("file.txt")).unwrap();
		fs::write(fx.remote.path().join("file.txt/child"), "two").unwrap();
		fx.commit("file to directory");
		run(&fx.options()).unwrap();
		assert_eq!(
			fs::read_to_string(fx.root.join("vendor/file.txt/child")).unwrap(),
			"two"
		);
		fs::remove_dir_all(fx.remote.path().join("file.txt")).unwrap();
		fs::write(fx.remote.path().join("file.txt"), "three").unwrap();
		fx.commit("directory to file");
		run(&fx.options()).unwrap();
		assert_eq!(
			fs::read_to_string(fx.root.join("vendor/file.txt")).unwrap(),
			"three"
		);

		fs::write(fx.root.join("vendor/file.txt"), "local").unwrap();
		fs::write(fx.remote.path().join("file.txt"), "four").unwrap();
		fx.commit("upstream four");
		let mut options = fx.options();
		options.on_conflict = Some(ConflictPolicy::Preserve);
		run(&options).unwrap();
		let lock = Lock::load(&fx.lock).unwrap();
		let key = artifact_key("local", "", "vendor");
		assert_eq!(lock.artifacts.get(&key), lock.sources.get("local"));
		fs::remove_file(fx.remote.path().join("file.txt")).unwrap();
		fx.commit("remove upstream");
		run(&options).unwrap();
		assert_eq!(
			fs::read_to_string(fx.root.join("vendor/file.txt")).unwrap(),
			"local"
		);
	}

	#[test]
	fn preserve_advances_base_without_repeating_completed_updates() {
		let fx = Fixture::new();
		run(&fx.options()).unwrap();
		fs::write(fx.root.join("vendor/file.txt"), "local").unwrap();
		fs::write(fx.remote.path().join("other.txt"), "other").unwrap();
		fx.commit("add another file");
		let mut options = fx.options();
		options.on_conflict = Some(ConflictPolicy::Preserve);
		run(&options).unwrap();
		assert_eq!(
			fs::read_to_string(fx.root.join("vendor/other.txt")).unwrap(),
			"other"
		);
		let report = run(&options).unwrap();
		assert_eq!(report.written, 0);
		assert_eq!(report.deleted, 0);
		assert_eq!(report.preserved, 1);
		assert_eq!(report.unchanged, 1);
	}

	#[test]
	fn nested_lock_path_is_used_by_sync_and_journal() {
		let fx = Fixture::new();
		let nested = fx.root.join("state/custom.lock");
		let mut options = fx.options();
		options.lock_path = nested.clone();
		run(&options).unwrap();
		assert!(nested.is_file());
		assert!(!fx.root.join("state").join("state/custom.lock").exists());
	}
}
