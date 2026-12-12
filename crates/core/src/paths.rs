//! Normalization and validation of repository-relative and workspace-relative paths.
//!
//! All paths handled by the crate are plain `/`-separated strings without leading or trailing
//! slashes; the empty string denotes the root. This keeps the logic platform independent.

use crate::error::{Error, Result};

fn invalid(path: &str, reason: &'static str) -> Error {
	Error::InvalidPath {
		path: path.to_owned(),
		reason,
	}
}

fn check_component(whole: &str, component: &str) -> Result<()> {
	if component.eq_ignore_ascii_case(".git") {
		return Err(invalid(whole, "'.git' components are not allowed"));
	}
	if component.chars().any(char::is_control) {
		return Err(invalid(whole, "control characters are not allowed"));
	}
	Ok(())
}

fn normalize(raw: &str) -> Result<String> {
	let mut parts = Vec::new();
	for component in raw.split('/') {
		match component {
			"" | "." => {}
			".." => return Err(invalid(raw, "'..' components are not allowed")),
			other => {
				check_component(raw, other)?;
				parts.push(other);
			}
		}
	}
	Ok(parts.join("/"))
}

/// Normalizes the `remote` part of an import; leading and trailing slashes are ignored.
pub fn normalize_remote(raw: &str) -> Result<String> {
	normalize(raw)
}

/// Normalizes the `local` part of an import, which must stay inside the project directory.
pub fn normalize_local(raw: &str) -> Result<String> {
	let unified = raw.replace('\\', "/");
	if unified.starts_with('/') {
		return Err(invalid(raw, "local paths must be relative"));
	}
	if unified
		.split('/')
		.next()
		.is_some_and(|first| first.ends_with(':'))
	{
		return Err(invalid(raw, "drive prefixes are not allowed"));
	}
	normalize(&unified)
}

/// Validates a path reported by git before it is mapped onto the local filesystem.
pub fn check_repo_path(path: &str) -> Result<()> {
	if path.is_empty() {
		return Err(invalid(path, "empty path"));
	}
	for component in path.split('/') {
		if matches!(component, "" | "." | "..") {
			return Err(invalid(path, "malformed path component"));
		}
		check_component(path, component)?;
	}
	Ok(())
}

/// Returns `true` when `path` equals `dir` or lies inside it. The empty `dir` contains everything.
pub fn is_under(path: &str, dir: &str) -> bool {
	dir.is_empty()
		|| path == dir
		|| path
			.strip_prefix(dir)
			.is_some_and(|rest| rest.starts_with('/'))
}

/// Joins two normalized paths.
pub fn join(base: &str, rest: &str) -> String {
	match (base.is_empty(), rest.is_empty()) {
		(true, _) => rest.to_owned(),
		(_, true) => base.to_owned(),
		_ => format!("{base}/{rest}"),
	}
}

/// Maps a repository path found below `remote` onto the local layout rooted at `local`.
///
/// Returns `None` when `repo_path` is not located at or below `remote`.
pub fn map_to_local(remote: &str, local: &str, repo_path: &str) -> Option<String> {
	let rest = if remote.is_empty() {
		repo_path
	} else if repo_path == remote {
		""
	} else {
		repo_path.strip_prefix(remote)?.strip_prefix('/')?
	};
	Some(join(local, rest))
}

/// Returns the parent of a normalized path (empty string for top-level entries).
pub fn parent(path: &str) -> &str {
	path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

/// Returns `true` when two local roots are equal or one contains the other.
pub fn overlaps(a: &str, b: &str) -> bool {
	is_under(a, b) || is_under(b, a)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn normalizes_remote_paths() {
		assert_eq!(normalize_remote("/src//lib/").unwrap(), "src/lib");
		assert_eq!(normalize_remote("").unwrap(), "");
		assert_eq!(normalize_remote(".").unwrap(), "");
		assert!(normalize_remote("a/../b").is_err());
		assert!(normalize_remote("a/.GIT/hooks").is_err());
		assert!(normalize_remote("a\nb").is_err());
	}

	#[test]
	fn normalizes_local_paths() {
		assert_eq!(normalize_local("vendor\\lib").unwrap(), "vendor/lib");
		assert_eq!(normalize_local("./").unwrap(), "");
		assert!(normalize_local("/etc").is_err());
		assert!(normalize_local("C:/x").is_err());
		assert!(normalize_local("../x").is_err());
	}

	#[test]
	fn maps_remote_to_local() {
		assert_eq!(
			map_to_local("src", "vendor", "src/a/b.rs").unwrap(),
			"vendor/a/b.rs"
		);
		assert_eq!(
			map_to_local("LICENSE", "third/LICENSE", "LICENSE").unwrap(),
			"third/LICENSE"
		);
		assert_eq!(map_to_local("", "all", "x/y").unwrap(), "all/x/y");
		assert_eq!(map_to_local("src", "", "src/a").unwrap(), "a");
		assert!(map_to_local("src", "v", "srcfoo/a").is_none());
	}

	#[test]
	fn detects_overlaps() {
		assert!(overlaps("a", "a/b"));
		assert!(overlaps("a/b", "a"));
		assert!(overlaps("", "a"));
		assert!(!overlaps("a", "ab"));
	}

	#[test]
	fn computes_parent() {
		assert_eq!(parent("a/b/c"), "a/b");
		assert_eq!(parent("a"), "");
	}
}
