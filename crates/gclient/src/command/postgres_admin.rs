//! `gobby postgres repair-code-index`, `scoped-roles` and `force-revoke-run`.
//!
//! `arguments` starts with the command's own word.

use super::operator::OperatorOutput;
use super::operator_dispatch::{not_ported, OperatorContext};

pub async fn run(_arguments: &[String], _context: &OperatorContext) -> OperatorOutput {
    not_ported("postgres administration")
}

#[cfg(test)]
fn run_with(
    _arguments: &[String],
    _refusal: impl FnOnce() -> Option<&'static str>,
    _confirm: impl FnOnce(&str) -> Result<bool, super::operator::CommandError>,
    _launch: impl FnMut(&[&str]) -> Result<OperatorOutput, super::operator::CommandError>,
) -> OperatorOutput {
    not_ported("postgres administration")
}

#[cfg(test)]
mod tests;
