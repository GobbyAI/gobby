//! `gdaemon postgres-admin`: index repair, scoped roles and forced revocation.

use super::{Caller, not_ported};

#[derive(Debug, clap::Args)]
pub struct Options {}

pub fn run(_options: Options, caller: Caller) -> i32 {
    not_ported("postgres-admin", caller)
}
