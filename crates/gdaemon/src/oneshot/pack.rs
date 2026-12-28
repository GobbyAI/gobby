//! `gdaemon pack` and `gdaemon unpack`: write or restore an archive of an installation.

use super::{Caller, not_ported};

#[derive(Debug, clap::Args)]
pub struct Options {}

#[derive(Debug, clap::Args)]
pub struct UnpackOptions {}

pub fn run(_options: Options, caller: Caller) -> i32 {
    not_ported("pack", caller)
}

pub fn run_unpack(_options: UnpackOptions, caller: Caller) -> i32 {
    not_ported("unpack", caller)
}
