//! `gobby lease`: `status`, `promote` and `recover` of the active-daemon lease.

use super::operator::OperatorOutput;
use super::operator_dispatch::{not_ported, OperatorContext};

pub async fn run(_arguments: &[String], _context: &OperatorContext) -> OperatorOutput {
    not_ported("lease")
}
