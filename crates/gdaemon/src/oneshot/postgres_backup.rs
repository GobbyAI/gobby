//! `gdaemon postgres-backup`: dumps, checks and restores the hub database.

use std::path::PathBuf;

use gobby_core::activation;

use super::Caller;
use crate::logging;

#[derive(Debug, clap::Args)]
pub struct Options {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, clap::Subcommand)]
enum Action {
    /// Write a verified backup.
    Backup {
        /// The directory for the backup. Without it, a new one under the Gobby home.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Restore a dump, or the dump of a backup directory.
    Restore {
        source: PathBuf,
        /// Replace the whole database.
        #[arg(long)]
        clean: bool,
        /// Accept a dump without a recorded checksum.
        #[arg(long)]
        allow_unverified: bool,
    },
}

impl Action {
    fn operation(&self) -> &'static str {
        match self {
            Self::Backup { .. } => "postgres backup",
            Self::Restore { .. } => "postgres restore",
        }
    }
}

pub fn run(options: Options, caller: Caller) -> i32 {
    run_admitted(options, |operation| {
        activation::refusal(operation, caller.agent_token_present())
    })
}

/// Runs the action when `refusal` does not refuse its operation.
pub fn run_admitted(options: Options, _refusal: impl FnOnce(&str) -> Option<&'static str>) -> i32 {
    logging::raw_stderr(&format!(
        "gdaemon {} is not ported yet",
        options.action.operation()
    ));
    1
}
