//! `gobby postgres backup` and `gobby postgres restore`.
//!
//! `arguments` starts with the command's own word.

use super::comms::Console;
use super::operator::OperatorOutput;
use super::operator_dispatch::{not_ported, OperatorContext};

#[cfg(all(test, unix))]
mod tests;

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    run_with(arguments, context, &mut Console::scripted("")).await
}

/// Runs the command. The restore's question is asked on `console`.
async fn run_with(
    _arguments: &[String],
    _context: &OperatorContext,
    _console: &mut Console,
) -> OperatorOutput {
    not_ported("postgres backup and restore")
}
