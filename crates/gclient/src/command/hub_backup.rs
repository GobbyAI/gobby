//! `gobby hub-backup`: a verified backup of every hub datastore, and its `restore`.

use super::operator::OperatorOutput;
use super::operator_dispatch::{not_ported, OperatorContext};

pub async fn run(_arguments: &[String], _context: &OperatorContext) -> OperatorOutput {
    not_ported("hub-backup")
}

#[cfg(all(test, unix))]
mod tests;
