//! Entry points for `gdaemon serve`.

#[cfg(unix)]
use std::sync::Arc;

use anyhow::Result;

use super::ServeExit;
#[cfg(any(unix, windows))]
use super::run_adopting;
use crate::lifecycle::pid_file::InheritedClaimInput;
#[cfg(unix)]
use crate::lifecycle::worker_handshake::RUNNER_DEFAULT;
#[cfg(any(unix, windows))]
use crate::lifecycle::worker_handshake::RunnerMode;
#[cfg(any(unix, windows))]
use crate::mcp::routing::ToolKey;
#[cfg(any(unix, windows))]
use crate::mcp::surface::GatewayMount;
#[cfg(any(unix, windows))]
use crate::startup::StartForm;
#[cfg(unix)]
use crate::startup::readiness::ReadinessProbes;

/// The individually reviewed Tasks MCP reads selected by production serve.
#[cfg(any(unix, windows))]
static PRODUCTION_NATIVE_TOOLS: std::sync::LazyLock<[ToolKey; 2]> =
    std::sync::LazyLock::new(|| {
        [
            ToolKey::new("gobby-tasks", "get_task"),
            ToolKey::new("gobby-tasks", "list_tasks"),
        ]
    });

/// Entry point for `gdaemon serve`. Builds a tokio runtime for this subcommand only.
/// `inherited` is the handoff tuple `main` captured, adopted before any startup effect.
#[cfg(unix)]
pub fn run(inherited: Option<InheritedClaimInput>) -> Result<ServeExit> {
    run_adopting(
        crate::startup::START_FORM,
        RUNNER_DEFAULT,
        GatewayMount::default(),
        &*PRODUCTION_NATIVE_TOOLS,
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
    run_adopting(
        form,
        runner,
        mount,
        &*PRODUCTION_NATIVE_TOOLS,
        probes,
        None,
        None,
    )
}

/// Runs the isolated no-worker example with its embedded publisher selected.
#[cfg(unix)]
pub fn run_template_fixture<P, F>(
    probes: F,
    published: fn() -> Result<()>,
    imported: Option<fn() -> Result<()>>,
) -> Result<ServeExit>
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
        Some(super::start::ServeFixture::PublishTemplates(
            super::start::TemplateFixture {
                published,
                imported,
            },
        )),
    )
}

#[doc(hidden)]
#[cfg(all(unix, feature = "memory-recovery-fixture"))]
pub fn run_memory_recovery_fixture<P, F>(probes: F) -> Result<ServeExit>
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
        Some(super::start::ServeFixture::MemoryRecords),
    )
}

/// Ends the process as Python's runner ends a failed start, with `Fatal error: {message}` on
/// stderr and exit 1 (runner_lifecycle.py:342-348), when readiness ended it. Every other error
/// returns to the caller.
#[cfg(any(unix, windows))]
pub(super) fn exit_on_readiness_failure(result: &Result<ServeExit>) {
    if let Err(error) = result
        && let Some(failure) = error.downcast_ref::<crate::startup::readiness::ReadinessFailure>()
    {
        crate::logging::raw_stderr(&format!("Fatal error: {failure}"));
        std::process::exit(1);
    }
}

#[cfg(windows)]
pub fn run(inherited: Option<InheritedClaimInput>) -> Result<ServeExit> {
    if inherited.is_some() {
        return Err(crate::lifecycle::pid_file::InheritedClaimError::UnsupportedPlatform.into());
    }
    run_adopting(
        StartForm::NoWorker,
        RunnerMode::Rust,
        GatewayMount::default(),
        &*PRODUCTION_NATIVE_TOOLS,
        crate::startup::readiness::ProductionProbes::new,
        None,
        None,
    )
}

#[cfg(not(any(unix, windows)))]
pub fn run(inherited: Option<InheritedClaimInput>) -> Result<ServeExit> {
    if inherited.is_some() {
        return Err(crate::lifecycle::pid_file::InheritedClaimError::UnsupportedPlatform.into());
    }
    anyhow::bail!("gdaemon serve is unsupported on this platform")
}

#[cfg(all(test, unix))]
mod tests {
    use std::collections::BTreeMap;

    use gobby_core::bootstrap::RouteBackend;
    use gobby_ingress::family::HOOKS_FAMILY;

    use super::PRODUCTION_NATIVE_TOOLS;
    use crate::front_door::registry::{FAMILIES, activation_plan};

    #[test]
    fn production_selects_only_the_verified_tasks_mcp_reads() {
        let task_tools: Vec<_> = PRODUCTION_NATIVE_TOOLS
            .iter()
            .filter(|key| key.server == "gobby-tasks")
            .map(|key| key.tool.as_str())
            .collect();
        assert_eq!(task_tools, ["get_task", "list_tasks"]);
    }

    /// HOOK-3 C2: the worker preflight answers no tool scope, so a memory tool production
    /// compiles Native requires the hooks family, and with it the hook door's gateway policy,
    /// to resolve Native by default.
    #[test]
    fn a_native_memory_tool_requires_native_hooks() {
        let memory_native = PRODUCTION_NATIVE_TOOLS
            .iter()
            .any(|key| key.server == "gobby-memory");
        let hooks_native = activation_plan(FAMILIES, &BTreeMap::new())
            .iter()
            .any(|entry| {
                entry.family.name() == HOOKS_FAMILY && entry.backend == RouteBackend::Native
            });
        assert!(!memory_native || hooks_native);
    }

    /// The writes stage still proxies explicit HTTP close and assignment-dependent claim.
    #[test]
    fn task_writes_stage_claims_delete_and_leaves_close_and_claim_to_proxy() {
        use axum::http::{Method, Request};

        let tasks = activation_plan(FAMILIES, &BTreeMap::new())
            .into_iter()
            .find(|entry| entry.family.name() == "tasks")
            .expect("production Tasks family");
        assert_eq!(tasks.backend, RouteBackend::Native);
        for (method, path, owned) in [
            (Method::GET, "/api/tasks/1", true),
            (Method::DELETE, "/api/tasks/1", true),
            (Method::POST, "/api/tasks/1/close", false),
            (Method::POST, "/api/tasks/1/claim", false),
        ] {
            assert_eq!(tasks.family.preflight_owned(&method, path), owned);
            let (parts, ()) = Request::builder()
                .method(method)
                .uri(path)
                .body(())
                .unwrap()
                .into_parts();
            assert_eq!(tasks.family.claims(&parts), owned, "{path}");
        }
        assert!(
            !PRODUCTION_NATIVE_TOOLS
                .iter()
                .any(|key| key.server == "gobby-tasks"
                    && matches!(
                        key.tool.as_str(),
                        "close_task" | "repair_closed_candidate" | "record_attestation"
                    )),
            "a Tasks closure tool compiles Native"
        );
    }
}
