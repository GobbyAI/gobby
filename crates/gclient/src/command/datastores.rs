//! `gobby datastores`: `expose` and `rotate-password`.

use super::operator::OperatorOutput;
use super::operator_dispatch::{not_ported, OperatorContext};

#[cfg(all(test, unix))]
mod tests;

pub async fn run(_arguments: &[String], _context: &OperatorContext) -> OperatorOutput {
    not_ported("datastores")
}
