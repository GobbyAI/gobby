//! `gobby status`: the daemon, its dependencies and its datastores on one page.

use super::operator::OperatorOutput;
use super::operator_dispatch::{not_ported, OperatorContext};

pub async fn run(_arguments: &[String], _context: &OperatorContext) -> OperatorOutput {
    not_ported("status")
}
