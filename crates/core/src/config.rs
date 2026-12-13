//! The `.gitinter` configuration file (git-config-like syntax, see [`crate::gitconfig`]).
//!
//! ```text
//! [settings]                         # optional
//!   on_conflict = reject             # overwrite | preserve | reject
//!   backend = objects                # objects | sparse-checkout
//!   cache_dir = .git-inter/cache
//!
//! [source "graphics"]
//!   repository = "https://github.com/Lampadion/Core"
//!   branch = "main"                  # optional branch or tag, defaults to HEAD
//!   commit = "a1b2c3d4e5f6..."       # optional full hash; wins over `branch`
//!
//! [artifact "graphics"]              # the subsection names the source
//!   source = "path/in/repository"    # a single file or a directory
//!   target = "path/in/project"
//!   on_conflict = preserve           # optional per-artifact override
//! ```

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use crate::error::{Error, Result};
use crate::gitconfig::{self, Section};
use crate::object::ObjectId;
use crate::paths;
use crate::workspace::source_cache_name;

/// What to do when a local file differs from what the sync would write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConflictPolicy {
	/// Unconditionally replace the local file with the upstream version.
	Overwrite,
	/// Keep locally modified files untouched.
	Preserve,
	/// Abort the whole sync, before anything is written, if local changes exist.
	#[default]
	Reject,
}

impl FromStr for ConflictPolicy {
	type Err = String;

	fn from_str(text: &str) -> std::result::Result<Self, String> {
		match text.to_ascii_lowercase().as_str() {
			"overwrite" => Ok(Self::Overwrite),
			"preserve" => Ok(Self::Preserve),
			"reject" => Ok(Self::Reject),
			other => Err(format!(
				"unknown conflict policy '{other}' (expected overwrite, preserve or reject)"
			)),
		}
	}
}

/// Strategy used to obtain file contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Backend {
	/// Lists the selected paths with `ls-tree` and downloads exactly the needed blobs.
	#[default]
	Objects,
	/// Lets git materialize the selected paths through a sparse checkout in a scratch work tree.
	SparseCheckout,
}

impl FromStr for Backend {
	type Err = String;

	fn from_str(text: &str) -> std::result::Result<Self, String> {
		match text.to_ascii_lowercase().as_str() {
			"objects" => Ok(Self::Objects),
			"sparse-checkout" => Ok(Self::SparseCheckout),
			other => Err(format!(
				"unknown backend '{other}' (expected objects or sparse-checkout)"
			)),
		}
	}
}

/// Global defaults.
#[derive(Debug, Default)]
pub struct Settings {
	pub on_conflict: ConflictPolicy,
	pub backend: Backend,
	pub cache_dir: Option<PathBuf>,
}

/// A remote repository.
#[derive(Debug)]
pub struct Source {
	pub repository: String,
	pub branch: Option<String>,
	pub commit: Option<ObjectId>,
}

/// One file or directory mapping from a source to the project.
#[derive(Debug)]
pub struct Artifact {
	/// Name of the source the artifact is taken from.
	pub source: String,
	/// Path inside the repository; the empty string selects the whole tree.
	pub remote: String,
	/// Destination: the exact file path for files, the target directory for directories.
	pub local: String,
	pub on_conflict: Option<ConflictPolicy>,
	/// Line of the section header, for diagnostics.
	pub line: usize,
}

/// Parsed and validated configuration.
#[derive(Debug, Default)]
pub struct Config {
	pub settings: Settings,
	pub sources: BTreeMap<String, Source>,
	pub artifacts: Vec<Artifact>,
}

impl Config {
	/// Reads, parses and validates the configuration file.
	pub fn load(path: &Path) -> Result<Self> {
		let text = fs::read_to_string(path).map_err(Error::io(path))?;
		Self::parse(&text, path)
	}

	/// Parses and validates configuration text; `origin` is only used in error messages.
	pub fn parse(text: &str, origin: &Path) -> Result<Self> {
		let mut config = Self::default();
		let mut settings_seen = false;

		for section in gitconfig::parse(text, origin)? {
			match (section.name.as_str(), section.subsection.as_deref()) {
				("settings", None) => parse_settings_section(&section, &mut config, &mut settings_seen)?,
				("source", Some(name)) => parse_source_section(&section, &mut config, name)?,
				("artifact", Some(name)) => config.artifacts.push(parse_artifact(name, &section)?),
				_ => Err(at(
					&section,
					"unknown section (expected [settings], [source \"name\"] or [artifact \"name\"])",
				))?,
			}
		}
		config.validate()?;
		Ok(config)
	}

	fn validate(&mut self) -> Result<()> {
		let mut cache_names = std::collections::BTreeMap::new();
		for name in self.sources.keys() {
			validate_cache_identity(name, &mut cache_names)?;
		}
		for artifact in &mut self.artifacts {
			validate_artifact_source(artifact, &self.sources)?;
			artifact.remote = paths::normalize_remote(&artifact.remote)?;
			artifact.local = paths::normalize_local(&artifact.local)?;
		}
		for (index, first) in self.artifacts.iter().enumerate() {
			validate_target_overlaps(first, self.artifacts.iter().skip(index + 1))?;
		}
		Ok(())
	}

	/// Artifacts that belong to the given source.
	pub fn artifacts_of<'a>(&'a self, source: &'a str) -> impl Iterator<Item = &'a Artifact> {
		self
			.artifacts
			.iter()
			.filter(move |artifact| artifact.source == source)
	}
}

fn parse_settings_section(
	section: &Section,
	config: &mut Config,
	settings_seen: &mut bool,
) -> Result<()> {
	if std::mem::replace(settings_seen, true) {
		return Err(at(section, "section [settings] is defined twice"));
	}
	config.settings = parse_settings(section)?;
	Ok(())
}

fn parse_source_section(section: &Section, config: &mut Config, name: &str) -> Result<()> {
	if config.sources.contains_key(name) {
		return Err(at(section, &format!("source '{name}' is defined twice")));
	}
	let source = parse_source(name, section)?;
	config.sources.insert(name.to_owned(), source);
	Ok(())
}

fn validate_cache_identity<'a>(
	name: &'a str,
	cache_names: &mut BTreeMap<String, &'a str>,
) -> Result<()> {
	let cache_name = source_cache_name(name).to_uppercase();
	if let Some(previous) = cache_names.insert(cache_name, name) {
		return Err(Error::Config(format!(
			"sources '{previous}' and '{name}' have colliding cache identities"
		)));
	}
	Ok(())
}

fn validate_artifact_source(artifact: &Artifact, sources: &BTreeMap<String, Source>) -> Result<()> {
	if sources.contains_key(&artifact.source) {
		return Ok(());
	}
	Err(Error::Config(format!(
		"line {}: artifact refers to the unknown source '{}'",
		artifact.line, artifact.source
	)))
}

fn validate_target_overlaps<'a>(
	first: &Artifact,
	others: impl Iterator<Item = &'a Artifact>,
) -> Result<()> {
	for second in others {
		if paths::overlaps(&first.local, &second.local) {
			return Err(Error::Config(format!(
				"targets '{}' (line {}) and '{}' (line {}) overlap",
				display_local(&first.local),
				first.line,
				display_local(&second.local),
				second.line
			)));
		}
	}
	Ok(())
}

fn at(section: &Section, message: &str) -> Error {
	Error::Config(format!("line {}: {message}", section.line))
}

fn display_local(local: &str) -> &str {
	if local.is_empty() { "." } else { local }
}

/// Maps the entries of a section to their values, rejecting unknown and repeated keys.
fn collect<'a>(section: &'a Section, allowed: &[&str]) -> Result<BTreeMap<&'a str, &'a str>> {
	let mut values = BTreeMap::new();
	for entry in &section.entries {
		if !allowed.contains(&entry.key.as_str()) {
			return Err(Error::Config(format!(
				"line {}: unknown key '{}' (allowed: {})",
				entry.line,
				entry.key,
				allowed.join(", ")
			)));
		}
		if values
			.insert(entry.key.as_str(), entry.value.as_str())
			.is_some()
		{
			return Err(Error::Config(format!(
				"line {}: key '{}' is set twice",
				entry.line, entry.key
			)));
		}
	}
	Ok(values)
}

fn parse_value<T: FromStr<Err = String>>(section: &Section, key: &str, value: &str) -> Result<T> {
	value.parse().map_err(|message: String| {
		let line = section
			.entries
			.iter()
			.find(|entry| entry.key == key)
			.map_or(section.line, |entry| entry.line);
		Error::Config(format!("line {line}: {message}"))
	})
}

fn parse_settings(section: &Section) -> Result<Settings> {
	let values = collect(section, &["on_conflict", "backend", "cache_dir"])?;
	let mut settings = Settings::default();
	if let Some(value) = values.get("on_conflict") {
		settings.on_conflict = parse_value(section, "on_conflict", value)?;
	}
	if let Some(value) = values.get("backend") {
		settings.backend = parse_value(section, "backend", value)?;
	}
	if let Some(value) = values.get("cache_dir") {
		settings.cache_dir = Some(PathBuf::from(value));
	}
	Ok(settings)
}

fn parse_source(name: &str, section: &Section) -> Result<Source> {
	let name_ok = !name.is_empty()
		&& !name.starts_with('.')
		&& name
			.chars()
			.all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ' '))
		&& !name.starts_with(' ')
		&& !name.ends_with([' ', '.'])
		&& !name.chars().any(char::is_control);
	if !name_ok {
		return Err(at(
			section,
			&format!(
				"source name '{name}' must consist of ASCII letters, digits, '-', '_', '.' or inner spaces and must not start with '.'"
			),
		));
	}

	let values = collect(section, &["repository", "branch", "commit"])?;
	let repository = values
		.get("repository")
		.map(|value| value.trim())
		.filter(|value| !value.is_empty())
		.ok_or_else(|| at(section, &format!("source '{name}' needs a 'repository'")))?;
	if repository.starts_with('-') || repository.chars().any(char::is_control) {
		return Err(at(section, "invalid repository location"));
	}

	let branch = values
		.get("branch")
		.map(|value| value.trim())
		.filter(|value| !value.is_empty())
		.map(str::to_owned);
	if let Some(branch) = &branch {
		let bad = branch.starts_with('-')
			|| branch.contains(':')
			|| branch.chars().any(|c| c.is_control() || c.is_whitespace());
		if bad {
			return Err(at(section, &format!("invalid branch '{branch}'")));
		}
	}

	let commit = values
		.get("commit")
		.map(|value| ObjectId::parse(value))
		.transpose()
		.map_err(|error| at(section, &error.to_string()))?;

	Ok(Source {
		repository: repository.to_owned(),
		branch,
		commit,
	})
}

fn parse_artifact(name: &str, section: &Section) -> Result<Artifact> {
	let values = collect(section, &["source", "target", "on_conflict"])?;
	let required = |key: &str| {
		values
			.get(key)
			.map(|value| (*value).to_owned())
			.ok_or_else(|| at(section, &format!("artifact '{name}' needs a '{key}'")))
	};
	Ok(Artifact {
		source: name.to_owned(),
		remote: required("source")?,
		local: required("target")?,
		on_conflict: values
			.get("on_conflict")
			.map(|value| parse_value(section, "on_conflict", value))
			.transpose()?,
		line: section.line,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	const SAMPLE: &str = r#"
[settings]
  on_conflict = preserve

[source "graphics"]
  repository = "https://github.com/Lampadion/Core"
  branch = "main"
  commit = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678"

[source "another source"]
  repository = "../local-repo"

[artifact "graphics"]
  source = "crates/assets/logo.svg" # single file
  target = "assets/logos/application-logo.svg"

[artifact "graphics"]
  source = "/crates/assets/ui/"     # dir
  target = "assets\\ui"
  on_conflict = overwrite

[artifact "another source"]
  source = ""
  target = "vendor/all"
"#;

	fn parse(text: &str) -> Result<Config> {
		Config::parse(text, Path::new("test"))
	}

	#[test]
	fn parses_the_documented_format() {
		let config = parse(SAMPLE).unwrap();
		assert_eq!(config.settings.on_conflict, ConflictPolicy::Preserve);
		assert_eq!(config.settings.backend, Backend::Objects);
		assert_eq!(config.sources.len(), 2);
		let graphics = config.sources.get("graphics").unwrap();
		assert_eq!(graphics.branch.as_deref(), Some("main"));
		assert!(graphics.commit.is_some());
		assert_eq!(config.artifacts.len(), 3);
		let artifact = config.artifacts.get(1).unwrap();
		assert_eq!(artifact.remote, "crates/assets/ui");
		assert_eq!(artifact.local, "assets/ui");
		assert_eq!(artifact.on_conflict, Some(ConflictPolicy::Overwrite));
		assert_eq!(config.artifacts_of("another source").count(), 1);
	}

	#[test]
	fn defaults_to_reject() {
		assert_eq!(
			parse("").unwrap().settings.on_conflict,
			ConflictPolicy::Reject
		);
	}

	#[test]
	fn rejects_unknown_source_section_and_key() {
		let artifact = "[artifact \"x\"]\n source = a\n target = b\n";
		assert!(matches!(parse(artifact), Err(Error::Config(_))));
		assert!(parse("[bogus]\n").is_err());
		assert!(parse("[settings]\n unknown = 1\n").is_err());
		assert!(parse("[source \"s\"]\n repository = r\n repository = r2\n").is_err());
	}

	#[test]
	fn requires_mandatory_keys() {
		assert!(parse("[source \"s\"]\n branch = main\n").is_err());
		assert!(parse("[source \"s\"]\n repository = r\n[artifact \"s\"]\n source = a\n").is_err());
	}

	#[test]
	fn rejects_duplicate_sources_and_overlapping_targets() {
		let duplicate = "[source \"s\"]\n repository = r\n[source \"s\"]\n repository = r\n";
		assert!(parse(duplicate).is_err());
		let overlap = "[source \"s\"]\n repository = r\n[artifact \"s\"]\n source = a\n target = out\n[artifact \"s\"]\n source = b\n target = out/inner\n";
		assert!(matches!(parse(overlap), Err(Error::Config(_))));
	}

	#[test]
	fn rejects_bad_values() {
		assert!(parse("[source \"s\"]\n repository = r\n branch = --upload-pack=x\n").is_err());
		assert!(parse("[source \"s\"]\n repository = r\n commit = abc\n").is_err());
		assert!(parse("[source \"s\"]\n repository = -x\n").is_err());
		assert!(parse("[settings]\n on_conflict = maybe\n").is_err());
		assert!(parse("[source \"bad.\"]\n repository = r\n").is_err());
		assert!(
			parse("[source \"Core\"]\n repository = r\n[source \"core\"]\n repository = r2\n").is_err()
		);
	}

	#[test]
	fn accepts_sha256_commits() {
		let text = format!(
			"[source \"s\"]\n repository = r\n commit = {}\n",
			"ab".repeat(32)
		);
		assert!(parse(&text).is_ok());
	}
}
