//! `gdaemon datastores`: exposes the datastores, or rotates one datastore password.

use super::{Caller, not_ported};

#[derive(Debug, clap::Args)]
pub struct Options {}

pub fn run(_options: Options, caller: Caller) -> i32 {
    not_ported("datastores", caller)
}
