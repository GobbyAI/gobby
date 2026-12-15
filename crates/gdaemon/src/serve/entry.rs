//! Entry points for `gdaemon serve`.

#[cfg(unix)]
use std::sync::Arc;

use anyhow::Result;

use super::ServeExit;
#[cfg(unix)]
use super::run_adopting;
use crate::lifecycle::pid_file::InheritedClaimInput;
#[cfg(unix)]
use crate::lifecycle::worker_handshake::{RUNNER_DEFAULT, RunnerMode};
#[cfg(unix)]
use crate::mcp::surface::GatewayMount;
#[cfg(unix)]
use crate::startup::{StartForm, readiness::ReadinessProbes};

/// Entry point for `gdaemon serve`. Builds a tokio runtime for this subcommand only.
/// `inherited` is the handoff tuple `main` captured, adopted before any startup effect.
#[cfg(unix)]
pub fn run(inherited: Option<InheritedClaimInput>) -> Result<ServeExit> {
    run_adopting(
        crate::startup::START_FORM,
        RUNNER_DEFAULT,
        GatewayMount::default(),
        &[],
        crate::startup::readiness::ProductionProbes::new,
        inherited,
        None,
    )
}

/// `gdaemon serve` in `form`, with readiness probes that `probes` builds over the serve pool.
#[cfg(unix)]
pub fn run_form<P, F>(form: StartForm, probes: F) -> Result<ServeExit>
where
    P: ReadinessProbes + Send + Sync + 'static,
    F: FnOnce(Arc<gobby_core::postgres_pool::Pool>) -> P,
{
    run_form_with_runner(form, RUNNER_DEFAULT, probes)
}

/// `gdaemon serve` in `form` with a backend supervisor that serves `runner`.
#[cfg(unix)]
pub fn run_form_with_runner<P, F>(
    form: StartForm,
    runner: RunnerMode,
    probes: F,
) -> Result<ServeExit>
where
    P: ReadinessProbes + Send + Sync + 'static,
    F: FnOnce(Arc<gobby_core::postgres_pool::Pool>) -> P,
{
    run_form_with_runner_and_mount(form, runner, GatewayMount::default(), probes)
}

/// `gdaemon serve` as [`run_form_with_runner`], with the `/mcp` gateway under `mount`.
/// Production passes the compiled default; isolated harnesses select the native mount.
#[cfg(unix)]
pub fn run_form_with_runner_and_mount<P, F>(
    form: StartForm,
    runner: RunnerMode,
    mount: GatewayMount,
    probes: F,
) -> Result<ServeExit>
where
    P: ReadinessProbes + Send + Sync + 'static,
    F: FnOnce(Arc<gobby_core::postgres_pool::Pool>) -> P,
{
    run_adopting(form, runner, mount, &[], probes, None, None)
}

/// Runs the isolated no-worker example with its embedded publisher selected.
#[cfg(unix)]
pub fn run_template_fixture<P, F>(probes: F, published: fn() -> Result<()>) -> Result<ServeExit>
where
    P: ReadinessProbes + Send + Sync + 'static,
    F: FnOnce(Arc<gobby_core::postgres_pool::Pool>) -> P,
{
    run_adopting(
        StartForm::NoWorker,
        RunnerMode::Rust,
        GatewayMount::default(),
        &[],
        probes,
        None,
        Some(published),
    )
}

/// Ends the process as Python's runner ends a failed start, with `Fatal error: {message}` on
/// stderr and exit 1 (runner_lifecycle.py:342-348), when readiness ended it. Every other error
/// returns to the caller.
#[cfg(unix)]
pub(super) fn exit_on_readiness_failure(result: &Result<ServeExit>) {
    if let Err(error) = result
        && let Some(failure) = error.downcast_ref::<crate::startup::readiness::ReadinessFailure>()
    {
        crate::logging::raw_stderr(&format!("Fatal error: {failure}"));
        std::process::exit(1);
    }
}

#[cfg(not(unix))]
pub fn run(inherited: Option<InheritedClaimInput>) -> Result<ServeExit> {
    if inherited.is_some() {
        return Err(crate::lifecycle::pid_file::InheritedClaimError::UnsupportedPlatform.into());
    }
    anyhow::bail!(
        "gdaemon serve is unsupported on Windows; launch the Python daemon with gobby start"
    )
}
