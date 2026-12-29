//! `gobby restart`: the daemon's own restart route, or a stop and a start.

use super::operator::OperatorOutput;
use super::operator_dispatch::{not_ported, OperatorContext};

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "restart dispatch is still dormant")
)]
mod seat;
#[cfg(test)]
mod tests;

pub async fn run(_arguments: &[String], _context: &OperatorContext) -> OperatorOutput {
    not_ported("restart")
}
