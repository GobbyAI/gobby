//! `gobby start`: a direct or service launch, and the wait until the daemon is ready.

use super::operator::OperatorOutput;
use super::operator_dispatch::{OperatorContext, not_ported};

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    start(arguments, context, false).await
}

pub(super) async fn start(
    arguments: &[String],
    context: &OperatorContext,
    after_own_stop: bool,
) -> OperatorOutput {
    start_on_host(arguments, context, after_own_stop, |_| Vec::new()).await
}

async fn start_on_host(
    _arguments: &[String],
    _context: &OperatorContext,
    _after_own_stop: bool,
    _dependency_errors: impl FnOnce(&OperatorContext) -> Vec<String>,
) -> OperatorOutput {
    not_ported("start")
}

#[cfg(all(test, unix))]
async fn launch(
    _context: &OperatorContext,
    _bootstrap: &gobby_core::bootstrap::HubDatabaseBootstrap,
    _verbose: bool,
) -> OperatorOutput {
    not_ported("start")
}

#[cfg(test)]
#[path = "start/tests.rs"]
mod tests;
