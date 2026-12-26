//! `gobby stop`: admission, handoff and run checks, then the daemon's shutdown.

use super::operator::OperatorOutput;
use super::operator_dispatch::{not_ported, OperatorContext};

#[cfg(test)]
#[path = "stop/tests.rs"]
mod tests;

pub async fn run(_arguments: &[String], _context: &OperatorContext) -> OperatorOutput {
    not_ported("stop")
}
