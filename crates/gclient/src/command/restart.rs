//! `gobby restart`: the daemon's own restart route, or a stop and a start.

use super::operator::OperatorOutput;
use super::operator_dispatch::{not_ported, OperatorContext};

#[cfg(test)]
mod seat;
#[cfg(test)]
mod tests;

pub async fn run(_arguments: &[String], _context: &OperatorContext) -> OperatorOutput {
    not_ported("restart")
}
