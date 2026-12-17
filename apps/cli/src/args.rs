//! Command line arguments.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum};
use git_inter_core::config::{Backend, ConflictPolicy};

/// Extracts selected files and directories from remote Git repositories without cloning them.
#[derive(Debug, Parser)]
#[command(name = "git-inter", version, about)]
pub struct Cli {
	/// Print debug output.
	#[arg(short, long, global = true)]
	pub verbose: bool,

	/// Path to the configuration file; its directory is the project root.
	#[arg(short, long, global = true, default_value = ".gitinter")]
	pub config: PathBuf,

	/// Path to the lock file (default: the configuration path with `.lock` appended).
	#[arg(long, global = true)]
	pub lock: Option<PathBuf>,

	#[command(subcommand)]
	pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
	/// Synchronize the configured artifacts.
	Sync(SyncArgs),
	/// Add a source, or remove it and its artifacts with --remove.
	Source(SourceArgs),
	/// Add an artifact, or remove the exact artifact with --remove.
	Artifact(ArtifactArgs),
}

#[derive(Debug, Args)]
pub struct SourceArgs {
	/// Name used to reference the source from artifacts.
	pub name: String,

	/// Repository URL or local path (not needed with --remove).
	#[arg(required_unless_present = "remove")]
	pub repository: Option<String>,

	/// Branch or tag; an empty string means "not specified".
	pub branch: Option<String>,

	/// Full commit hash (SHA-1 or SHA-256) to pin the source to.
	pub commit: Option<String>,

	/// Remove the source and all artifacts that reference it.
	#[arg(long)]
	pub remove: bool,
}

#[derive(Debug, Args)]
pub struct ArtifactArgs {
	/// Name of the source the artifact belongs to.
	pub source_name: String,

	/// Path of a file or directory inside the repository (empty string: the whole tree).
	/// A trailing `/*` selects everything inside the directory.
	pub source_path: String,

	/// Destination path inside the project. A trailing `/*` places the source inside that
	/// directory under its own name.
	pub target_path: String,

	/// Allow the target to be shared with other artifacts that are `mixed` as well.
	#[arg(long, conflicts_with = "remove")]
	pub mixed: bool,

	/// Remove the artifact matching all three path arguments.
	#[arg(long)]
	pub remove: bool,
}

#[derive(Debug, Args)]
pub struct SyncArgs {
	/// Sources to synchronize (default: all).
	pub sources: Vec<String>,

	/// Use the commits from the lock file instead of resolving branches.
	#[arg(long)]
	pub locked: bool,

	/// Show what would change without writing project files or the lock file; the cache may be updated.
	#[arg(long)]
	pub dry_run: bool,

	/// Conflict policy for locally modified files; overrides the configuration.
	#[arg(long, value_enum)]
	pub on_conflict: Option<PolicyArg>,

	/// Backend used to obtain file contents; overrides the configuration.
	#[arg(long, value_enum)]
	pub backend: Option<BackendArg>,

	/// Directory for cached repositories; overrides the configuration.
	#[arg(long)]
	pub cache_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum PolicyArg {
	Overwrite,
	Preserve,
	Reject,
}

impl From<PolicyArg> for ConflictPolicy {
	fn from(arg: PolicyArg) -> Self {
		match arg {
			PolicyArg::Overwrite => Self::Overwrite,
			PolicyArg::Preserve => Self::Preserve,
			PolicyArg::Reject => Self::Reject,
		}
	}
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum BackendArg {
	Objects,
	SparseCheckout,
}

impl From<BackendArg> for Backend {
	fn from(arg: BackendArg) -> Self {
		match arg {
			BackendArg::Objects => Self::Objects,
			BackendArg::SparseCheckout => Self::SparseCheckout,
		}
	}
}

/// Lock file location derived from the configuration path.
pub fn default_lock_path(config: &std::path::Path) -> PathBuf {
	let mut name = config.file_name().unwrap_or_default().to_os_string();
	name.push(".lock");
	config.with_file_name(name)
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::path::Path;

	#[test]
	fn parses_source_and_artifact_commands() {
		let cli = Cli::try_parse_from([
			"git-inter",
			"source",
			"Core",
			"https://example.com/Core",
			"main",
			"a1b2c3d4e5f60718293a4b5c6d7e8f9012345678",
		])
		.unwrap();
		assert!(matches!(
						cli.command,
						Command::Source(SourceArgs {
										ref name,
										repository: Some(ref repository),
										branch: Some(ref branch),
										commit: Some(_),
										remove: false,
						}) if name == "Core" && repository == "https://example.com/Core" && branch == "main"
		));

		let cli = Cli::try_parse_from([
			"git-inter",
			"artifact",
			"Core",
			"assets/ui",
			"vendor/ui",
			"--remove",
		])
		.unwrap();
		assert!(matches!(
						cli.command,
						Command::Artifact(ArtifactArgs {
										ref source_name,
										ref source_path,
										ref target_path,
										mixed: false,
										remove: true,
						}) if source_name == "Core" && source_path == "assets/ui" && target_path == "vendor/ui"
		));
	}

	#[test]
	fn source_removal_does_not_require_a_repository() {
		let cli = Cli::try_parse_from(["git-inter", "source", "Core", "--remove"]).unwrap();
		assert!(matches!(
			cli.command,
			Command::Source(SourceArgs {
				repository: None,
				remove: true,
				..
			})
		));
		assert!(Cli::try_parse_from(["git-inter", "source", "Core"]).is_err());
	}

	#[test]
	fn derives_lock_path() {
		assert_eq!(
			default_lock_path(Path::new(".gitinter")),
			Path::new(".gitinter.lock")
		);
		assert_eq!(
			default_lock_path(Path::new("a/b/conf")),
			Path::new("a/b/conf.lock")
		);
	}
}
