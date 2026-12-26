//! `gobby pack` and `gobby unpack`: move an installation in one archive.

use super::operator::OperatorOutput;
use super::operator_dispatch::{not_ported, OperatorContext};

pub async fn run(_arguments: &[String], _context: &OperatorContext) -> OperatorOutput {
    not_ported("pack")
}

pub async fn run_unpack(_arguments: &[String], _context: &OperatorContext) -> OperatorOutput {
    not_ported("unpack")
}
