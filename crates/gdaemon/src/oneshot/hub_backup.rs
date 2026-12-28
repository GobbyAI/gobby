//! `gdaemon hub-backup`: backs up every hub datastore, or restores one backup.

use super::{Caller, not_ported};

#[derive(Debug, clap::Args)]
pub struct Options {}

pub fn run(_options: Options, caller: Caller) -> i32 {
    not_ported("hub-backup", caller)
}
