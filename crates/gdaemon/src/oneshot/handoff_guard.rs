//! `gdaemon handoff-guard`: whether a pending handoff blocks a daemon stop. Changes nothing.

use super::{Caller, not_ported};

#[derive(Debug, clap::Args)]
pub struct Options {
    #[arg(long)]
    pub wait: bool,
}

pub fn run(_options: Options, caller: Caller) -> i32 {
    not_ported("handoff-guard", caller)
}
