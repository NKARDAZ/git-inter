//! Error type shared by every module of the crate.

use std::io;
use std::path::PathBuf;

use thiserror::Error;

/// Convenient result alias used across the crate.
pub type Result<T> = std::result::Result<T, Error>;

/// All failures that can occur while reading configuration, talking to git or touching the workspace.
#[derive(Debug, Error)]
pub enum Error {
	/// A filesystem operation failed.
	#[error("I/O error at '{}': {source}", path.display())]
	Io {
		path: PathBuf,
		#[source]
		source: io::Error,
	},

	/// A configuration or lock file is syntactically invalid.
	#[error("{}:{line}: {message}", path.display())]
	Syntax {
		path: PathBuf,
		line: usize,
		message: String,
	},

	/// The configuration is syntactically valid but semantically wrong.
	#[error("invalid configuration: {0}")]
	Config(String),

	/// A repository or local path failed validation.
	#[error("invalid path '{path}': {reason}")]
	InvalidPath { path: String, reason: &'static str },

	/// A string is not a full hexadecimal object id.
	#[error("invalid object id '{0}': expected a full hexadecimal SHA-1 or SHA-256 hash")]
	InvalidObjectId(String),

	/// Spawning git or exchanging data with it failed.
	#[error("cannot communicate with git: {0}")]
	GitIo(#[source] io::Error),

	/// A git command exited with a non-zero status.
	#[error("`git {command}` failed ({status}): {stderr}")]
	Git {
		command: String,
		status: String,
		stderr: String,
	},

	/// Git produced output that this tool does not understand.
	#[error("unexpected git output: {0}")]
	GitOutput(String),

	/// The cached repository uses another object format than the requested commit.
	#[error(
		"the cache of source '{0}' uses a different object format (SHA-1/SHA-256) than the repository; delete the cache directory of this source"
	)]
	ObjectFormatMismatch(String),

	/// An object requested from the cache repository does not exist.
	#[error("object {0} is missing in the cache repository")]
	ObjectMissing(String),

	/// An artifact points to a path that exists neither upstream nor in the previously synced state.
	#[error("path '{path}' was not found in source '{source_name}' at commit {commit}")]
	RemotePathNotFound {
		source_name: String,
		path: String,
		commit: String,
	},

	/// A repository tree contains a submodule, which cannot be extracted.
	#[error(
		"'{path}' of source '{source_name}' is a submodule, which cannot be extracted; narrow the artifact so that it does not include it"
	)]
	Submodule { source_name: String, path: String },

	/// A local path is occupied by an entry of an incompatible kind (for example a directory).
	#[error(
		"local path '{0}' is occupied by an incompatible filesystem entry; remove it manually or choose another conflict policy"
	)]
	PathBlocked(String),

	/// The lock file does not match the configuration while `--locked` was requested.
	#[error("lock file is out of sync with the configuration: {0}")]
	LockMismatch(String),

	/// Another process is synchronizing the same project.
	#[error(
		"another git-inter process (pid {owner}) is working in this project; if no such process is running, delete '{}'",
		path.display()
	)]
	Busy { path: PathBuf, owner: String },

	/// Local changes were found and the `reject` policy forbids touching them.
	#[error("sync rejected, local changes were detected (nothing was written):\n{}", format_list(.0))]
	Rejected(Vec<String>),
}

impl Error {
	/// Builds a `map_err` adapter that attaches `path` to an [`io::Error`].
	pub fn io(path: impl Into<PathBuf>) -> impl FnOnce(io::Error) -> Self {
		let path = path.into();
		move |source| Self::Io { path, source }
	}
}

fn format_list(items: &[String]) -> String {
	items
		.iter()
		.map(|item| format!("  - {item}"))
		.collect::<Vec<_>>()
		.join("\n")
}
