//! `gobby postgres`: the group's help and usage errors, `install` and `status`.
//!
//! `backup` and `restore` reach `postgres_backup`, and the administration commands reach
//! `postgres_admin`. In all three modules `arguments` starts with the command's own word.

use super::operator::OperatorOutput;
use super::operator_dispatch::{not_ported, OperatorContext};

pub async fn run(_arguments: &[String], _context: &OperatorContext) -> OperatorOutput {
    not_ported("postgres")
}

#[cfg(all(test, unix))]
mod tests;
