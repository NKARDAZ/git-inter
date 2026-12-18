//! Core of git-inter: extracts selected files and directories from remote Git repositories
//! without cloning them.
//!
//! * [`gitconfig`] – parser and writer of the git-config-like file syntax.
//! * [`config`] / [`lock`] – the `.gitinter` configuration and its lock file.
//! * [`object`] – object ids and blob hashing for SHA-1 and SHA-256 repositories.
//! * [`git`] – the `git` command line wrapper (shallow blobless fetches, tree listing, blobs).
//! * [`edit`] – adding and removing sources and artifacts in the configuration file.
//! * [`backend`] – strategies that deliver file contents (`objects`, `sparse-checkout`).
//! * [`workspace`] – inspection and atomic modification of the local project directory.
//! * [`plan`] – conflict-aware planning of what has to change.
//! * [`journal`] – recovery journal that makes a run atomic.
//! * [`paths`] – validation and normalization of repository and project paths.
//! * [`sync`] – the orchestration of a whole run.
//! * [`tree`] – read-only repository tree inspection through the blobless cache.
//! * [`inspect`] – fast upstream artifact status without local-file analysis.

pub mod backend;
pub mod config;
pub mod edit;
pub mod error;
pub mod git;
pub mod gitconfig;
pub mod inspect;
pub mod journal;
pub mod lock;
pub mod object;
pub mod paths;
pub mod plan;
pub mod sync;
pub mod tree;
pub mod workspace;
