//! `gdaemon status-read`: the hub's status rows as JSON. Changes nothing.

use super::{Caller, not_ported};

#[derive(Debug, clap::Args)]
pub struct Options {}

pub fn run(_options: Options, caller: Caller) -> i32 {
    not_ported("status-read", caller)
}
