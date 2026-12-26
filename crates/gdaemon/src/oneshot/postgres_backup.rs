//! `gdaemon postgres-backup`: dumps, checks and restores the hub database.

use super::{Caller, not_ported};

#[derive(Debug, clap::Args)]
pub struct Options {}

pub fn run(_options: Options, caller: Caller) -> i32 {
    not_ported("postgres-backup", caller)
}
