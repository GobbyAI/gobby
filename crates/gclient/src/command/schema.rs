//! `gobby schema`: applies the hub's schema migrations through `gdaemon schema apply`.
//!
//! That subcommand admits any caller, so this verb asks for admission before it starts it.

use super::operator::OperatorOutput;
use super::operator_dispatch::{not_ported, OperatorContext};

pub async fn run(_arguments: &[String], _context: &OperatorContext) -> OperatorOutput {
    not_ported("schema")
}

#[cfg(test)]
pub(super) fn run_with(
    _arguments: &[String],
    _refusal: impl FnOnce() -> Option<&'static str>,
    _launch: impl FnMut(&[&str]) -> Result<OperatorOutput, super::operator::CommandError>,
) -> OperatorOutput {
    not_ported("schema")
}
