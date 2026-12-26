//! `gobby postgres repair-code-index`, `scoped-roles` and `force-revoke-run`.
//!
//! `arguments` starts with the command's own word.

use super::operator::OperatorOutput;
use super::operator_dispatch::{not_ported, OperatorContext};

pub async fn run(_arguments: &[String], _context: &OperatorContext) -> OperatorOutput {
    not_ported("postgres administration")
}
