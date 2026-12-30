//! `gdaemon pack` and `gdaemon unpack`: write or restore an archive of an installation.

use std::path::PathBuf;

use super::{Caller, not_ported};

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

pub fn run(_options: Options, caller: Caller) -> i32 {
    not_ported("pack", caller)
}

pub fn run_unpack(_options: UnpackOptions, caller: Caller) -> i32 {
    not_ported("unpack", caller)
}

#[doc(hidden)]
pub fn run_admitted(
    action: ArchiveCommand,
    _refusal: impl FnOnce(&str) -> Option<&'static str>,
) -> i32 {
    let command = match action {
        ArchiveCommand::Pack(_) => "pack",
        ArchiveCommand::Unpack(_) => "unpack",
    };
    not_ported(command, Caller::with_agent_token(false))
}
