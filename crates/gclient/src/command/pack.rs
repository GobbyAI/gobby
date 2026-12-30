//! `gobby pack` and `gobby unpack`: move an installation in one archive.

use super::operator::OperatorOutput;
use super::operator_dispatch::{OperatorContext, not_ported};

pub async fn run(_arguments: &[String], _context: &OperatorContext) -> OperatorOutput {
    not_ported("pack")
}

pub async fn run_unpack(_arguments: &[String], _context: &OperatorContext) -> OperatorOutput {
    not_ported("unpack")
}

#[cfg(test)]
#[path = "pack/tests.rs"]
mod tests;

#[cfg(all(test, unix))]
async fn pack_with_admission(
    arguments: &[String],
    context: &OperatorContext,
    _admission: impl FnOnce() -> Option<&'static str>,
) -> OperatorOutput {
    run(arguments, context).await
}

#[cfg(all(test, unix))]
async fn unpack_with_admission(
    arguments: &[String],
    context: &OperatorContext,
    _admission: impl FnOnce() -> Option<&'static str>,
) -> OperatorOutput {
    run_unpack(arguments, context).await
}

#[cfg(all(test, unix))]
async fn unpack_with_lifecycle(
    arguments: &[String],
    context: &OperatorContext,
    _stop: impl AsyncFnOnce() -> OperatorOutput,
    _start: impl AsyncFnOnce() -> OperatorOutput,
) -> OperatorOutput {
    run_unpack(arguments, context).await
}
