//! `gdaemon postgres-backup`: dumps, checks and restores the hub database.

use std::path::PathBuf;

use gobby_core::activation;
use gobby_core::child::CancelSignal;
use gobby_maintenance::postgres_backup::{
    Backup, DUMP_NAME, HubDatabase, METADATA_NAME, PostgresBackup, RestoreOptions, Restored,
    SUMS_NAME,
};

use super::Caller;
use super::managed_services::cancel_on_signal;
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

/// An interrupted restore can go on inside the container after the daemon's lock is free, so no
/// production caller gets in yet. The activation commit removes this.
const HELD: &str = "gdaemon postgres-backup is not active yet. Use Python's \
                    `gobby postgres backup` or `gobby postgres restore`.";

pub fn run(options: Options, caller: Caller) -> i32 {
    run_admitted(options, |operation| {
        activation::refusal(operation, caller.agent_token_present()).or(Some(HELD))
    })
}

/// Runs the action when `refusal` does not refuse its operation. The result goes to stdout, and
/// a refusal or a failure to stderr with exit 1.
pub fn run_admitted(options: Options, refusal: impl FnOnce(&str) -> Option<&'static str>) -> i32 {
    let result = match refusal(options.action.operation()) {
        Some(refusal) => Err(refusal.to_owned()),
        None => perform(options.action),
    };
    match result {
        Ok(lines) => {
            println!("{lines}");
            0
        }
        Err(reason) => {
            logging::raw_stderr(&format!("Error: {reason}"));
            1
        }
    }
}

fn perform(action: Action) -> Result<String, String> {
    let home = gobby_core::gobby_home().map_err(|error| error.to_string())?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| format!("the postgres-backup runtime could not start: {error}"))?;
    let postgres = PostgresBackup::new(home, std::env::vars_os().collect());
    runtime.block_on(async {
        let cancel = CancelSignal::new();
        cancel_on_signal(cancel.clone());
        match action {
            Action::Backup { output } => postgres
                .backup(&HubDatabase, output.as_deref(), &cancel)
                .await
                .map(|backup| backup_lines(&backup)),
            Action::Restore {
                source,
                clean,
                allow_unverified,
            } => {
                let options = RestoreOptions {
                    clean,
                    allow_unverified,
                };
                postgres
                    .restore(&HubDatabase, &source, options, &cancel)
                    .await
                    .map(|restored| restored_lines(&restored))
            }
        }
    })
}

/// Python's lines for a finished backup. Every backup has passed both checks.
fn backup_lines(backup: &Backup) -> String {
    let Backup {
        directory,
        dump_sha256,
    } = backup;
    format!(
        "PostgreSQL backup created: {}\n  \
           Dump:       {}\n  \
           Metadata:   {}\n  \
           SHA256SUMS: {}\n  \
           SHA256:     {dump_sha256}\n  \
           Verified: pg_restore --list\n  \
           Verified: SHA256SUMS",
        directory.display(),
        directory.join(DUMP_NAME).display(),
        directory.join(METADATA_NAME).display(),
        directory.join(SUMS_NAME).display(),
    )
}

/// Python's lines for a finished restore.
fn restored_lines(restored: &Restored) -> String {
    let yes = |present| if present { "yes" } else { "no" };
    let verified = if restored.sha256_verified {
        "\n  Verified: SHA256SUMS"
    } else {
        ""
    };
    format!(
        "PostgreSQL restore completed.\n  \
           Target:    {}\n  \
           SHA256:    {}{verified}\n  \
           pg_search: {}\n  \
           pgaudit:   {}\n  \
           pgcrypto:  {}",
        restored.target,
        restored.dump_sha256,
        yes(restored.inspection.pg_search),
        yes(restored.inspection.pgaudit),
        yes(restored.inspection.pgcrypto),
    )
}
