//! `gobby stop`: admission, handoff and run checks, then the daemon's shutdown.

use super::operator::OperatorOutput;
use super::operator_dispatch::{not_ported, OperatorContext};

#[cfg(test)]
#[path = "stop/tests.rs"]
mod tests;

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    run_with_admission(arguments, context, || {
        gobby_core::activation::refusal("stop", false)
    })
    .await
}

async fn run_with_admission(
    _arguments: &[String],
    _context: &OperatorContext,
    _admission: impl FnOnce() -> Option<&'static str>,
) -> OperatorOutput {
    not_ported("stop")
}
