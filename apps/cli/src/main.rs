mod args;

use std::io::Write;
use std::process::ExitCode;

use args::{Cli, Command, default_lock_path};
use clap::Parser;
use git_inter_core::edit::{self, ArtifactRequest, SourceRequest};
use git_inter_core::error::{Error, Result};
use git_inter_core::sync::{self, SyncOptions};

fn init_logger(verbose: bool) {
	let level = if verbose {
		log::LevelFilter::Debug
	} else {
		log::LevelFilter::Info
	};
	let mut builder = env_logger::Builder::new();
	builder.filter_level(level).format(|buf, record| {
		if record.level() == log::Level::Info {
			writeln!(buf, "{}", record.args())
		} else {
			writeln!(
				buf,
				"{}: {}",
				record.level().as_str().to_lowercase(),
				record.args()
			)
		}
	});
	if builder.try_init().is_err() {
		// A logger installed earlier by the host process stays in charge.
	}
}

fn execute(cli: Cli) -> Result<()> {
	let config_path = absolute_path(&cli.config)?;
	let lock_path = match cli.lock {
		Some(path) => absolute_path(&path)?,
		None => default_lock_path(&config_path),
	};
	let cli = Cli {
		config: config_path,
		lock: Some(lock_path.clone()),
		..cli
	};
	match cli.command {
		Command::Sync(args) => sync::run(&SyncOptions {
			config_path: cli.config,
			lock_path,
			sources: args.sources,
			locked: args.locked,
			dry_run: args.dry_run,
			on_conflict: args.on_conflict.map(Into::into),
			backend: args.backend.map(Into::into),
			cache_dir: args.cache_dir,
		})
		.map(drop),
		Command::Source(args) => {
			if args.remove {
				let outcome = edit::remove_source(&cli.config, &lock_path, &args.name)?;
				log::info!(
					"removed source '{}' and {} artifact(s)",
					args.name,
					outcome.artifacts_removed
				);
				log::info!("files that were already synchronized stay in the project");
				return Ok(());
			}
			let repository = args
				.repository
				.as_deref()
				.ok_or_else(|| Error::Config("a repository is required when adding a source".to_owned()))?;
			edit::add_source(
				&cli.config,
				&SourceRequest {
					name: &args.name,
					repository,
					branch: args.branch.as_deref(),
					commit: args.commit.as_deref(),
				},
			)?;
			log::info!("added source '{}'", args.name);
			Ok(())
		}
		Command::Artifact(args) => {
			if args.remove {
				edit::remove_artifact(
					&cli.config,
					&args.source_name,
					&args.source_path,
					&args.target_path,
				)?;
				log::info!(
					"removed artifact '{}' -> '{}' from source '{}'",
					args.source_path,
					args.target_path,
					args.source_name
				);
				log::info!("files that were already synchronized stay in the project");
				return Ok(());
			}
			edit::add_artifact(
				&cli.config,
				&ArtifactRequest {
					source_name: &args.source_name,
					source_path: &args.source_path,
					target_path: &args.target_path,
				},
			)?;
			log::info!(
				"added '{}' -> '{}' from source '{}'; run `git-inter sync` to fetch it",
				args.source_path,
				args.target_path,
				args.source_name
			);
			Ok(())
		}
	}
}

fn absolute_path(path: &std::path::Path) -> Result<std::path::PathBuf> {
	std::path::absolute(path).map_err(Error::io(path))
}

fn main() -> ExitCode {
	let cli = Cli::parse();
	init_logger(cli.verbose);
	match execute(cli) {
		Ok(()) => ExitCode::SUCCESS,
		Err(error) => {
			log::error!("{error}");
			match error {
				Error::Rejected(_) => ExitCode::from(2),
				_ => ExitCode::FAILURE,
			}
		}
	}
}
