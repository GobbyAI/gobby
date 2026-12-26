//! `gdaemon managed-services`: starts, stops, installs and reports the compose services.

use super::{Caller, not_ported};

#[derive(Debug, clap::Args)]
pub struct Options {}

pub fn run(_options: Options, caller: Caller) -> i32 {
    not_ported("managed-services", caller)
}
