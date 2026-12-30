//! `gobby cutover`: builds, proves and promotes the whole native binary set.

use super::operator::OperatorOutput;
use super::operator_dispatch::{not_ported, OperatorContext};

#[cfg(all(test, unix))]
mod promote;
#[cfg(all(test, unix))]
#[path = "cutover/tests.rs"]
mod tests;

pub async fn run(_arguments: &[String], _context: &OperatorContext) -> OperatorOutput {
    not_ported("cutover")
}
