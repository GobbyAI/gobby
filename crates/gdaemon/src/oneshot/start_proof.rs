//! `gdaemon start-proof`: proves that a start would succeed before anything stops.

use super::{Caller, not_ported};

#[derive(Debug, clap::Args)]
pub struct Options {}

pub fn run(_options: Options, caller: Caller) -> i32 {
    not_ported("start-proof", caller)
}
