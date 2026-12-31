//! `gdaemon pack` and `gdaemon unpack`: write or restore an archive of an installation.

use std::path::PathBuf;

use gobby_core::activation;

use super::Caller;
use crate::logging::raw_stderr;

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
mod archive;

const HELD: &str = "Native archives are not active yet. Use the Python gobby command.";

#[derive(Debug, clap::Args)]
pub struct Options {
    output: Option<PathBuf>,
    #[arg(long)]
    no_docker: bool,
    #[arg(long)]
    no_transcripts: bool,
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, clap::Args)]
pub struct UnpackOptions {
    archive: PathBuf,
    #[arg(long)]
    dry_run: bool,
    #[arg(long)]
    no_docker: bool,
    #[arg(long)]
    no_postgres: bool,
    #[arg(long)]
    restore_identity: bool,
    #[arg(long)]
    force: bool,
}

#[derive(Debug, clap::Subcommand)]
pub enum ArchiveCommand {
    Pack(Options),
    Unpack(UnpackOptions),
}

pub fn run(options: Options, caller: Caller) -> i32 {
    run_admitted(ArchiveCommand::Pack(options), |operation| {
        activation::refusal(operation, caller.agent_token_present()).or(Some(HELD))
    })
}

pub fn run_unpack(options: UnpackOptions, caller: Caller) -> i32 {
    run_admitted(ArchiveCommand::Unpack(options), |operation| {
        activation::refusal(operation, caller.agent_token_present()).or(Some(HELD))
    })
}

#[doc(hidden)]
pub fn run_admitted(
    action: ArchiveCommand,
    refusal: impl FnOnce(&str) -> Option<&'static str>,
) -> i32 {
    let command = match action {
        ArchiveCommand::Pack(_) => "pack",
        ArchiveCommand::Unpack(_) => "unpack",
    };
    if let Some(reason) = refusal(command) {
        raw_stderr(&format!("Error: {reason}"));
        return 1;
    }
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    {
        archive::run(action)
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    {
        raw_stderr("Error: Native archives are not supported on this platform.");
        1
    }
}
