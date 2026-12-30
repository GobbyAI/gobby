//! `gobby restart`: the daemon's own restart route, or a stop and a start.

use std::time::Duration;

use super::operator::OperatorOutput;
use super::operator_dispatch::{not_ported, OperatorContext};

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "restart dispatch is still dormant")
)]
mod seat;
#[cfg(test)]
mod tests;

const READINESS_TIMEOUT: Duration = Duration::from_secs(90);

pub async fn run(arguments: &[String], context: &OperatorContext) -> OperatorOutput {
    run_with_admission(arguments, context, READINESS_TIMEOUT, || {
        gobby_core::activation::refusal("restart", false)
    })
    .await
}

async fn run_with_admission(
    _arguments: &[String],
    _context: &OperatorContext,
    _readiness: Duration,
    _admission: impl FnOnce() -> Option<&'static str>,
) -> OperatorOutput {
    not_ported("restart")
}
