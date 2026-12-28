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
static PRODUCTION_NATIVE_TOOLS: std::sync::LazyLock<[ToolKey; 15]> =
    std::sync::LazyLock::new(|| {
        [
            ToolKey::new("gobby-hub", "list_cross_project_tasks"),
            ToolKey::new("gobby-tasks-ops", "find_file_overlaps"),
            ToolKey::new("gobby-tasks-ops", "get_affected_files"),
            ToolKey::new("gobby-tasks-ops", "get_artifacts"),
            ToolKey::new("gobby-tasks", "check_dependency_cycles"),
            ToolKey::new("gobby-tasks", "get_dependency_tree"),
            ToolKey::new("gobby-tasks", "get_session_tasks"),
            ToolKey::new("gobby-tasks", "get_task"),
            ToolKey::new("gobby-tasks", "get_task_diff"),
            ToolKey::new("gobby-tasks", "get_task_sessions"),
            ToolKey::new("gobby-tasks", "list_blocked_tasks"),
            ToolKey::new("gobby-tasks", "list_ready_tasks"),
            ToolKey::new("gobby-tasks", "list_tasks"),
            ToolKey::new("gobby-tasks", "search_tasks"),
            ToolKey::new("gobby-tasks", "suggest_next_task"),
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

/// Observe the family context of a real workerless start without replacing its route families.
#[doc(hidden)]
#[cfg(all(unix, feature = "memory-recovery-fixture"))]
pub fn run_memory_coordination_fixture<P, F>(
    probes: F,
    observe: fn(gobby_core::family::FamilyContext),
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
        Some(super::start::ServeFixture::ObserveMemoryContext(observe)),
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
    use gobby_core::route_family::RouteFamily;
    use gobby_ingress::family::HOOKS_FAMILY;
    use gobby_runtime::RuntimeFamily;

    use super::PRODUCTION_NATIVE_TOOLS;
    use crate::front_door::registry::{FAMILIES, activation_plan};

    #[test]
    fn production_selects_all_reviewed_task_reads() {
        assert!(FAMILIES.iter().all(|family| family.name() != "tasks"));
        let profile: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../tests/contracts/fixtures/b0_read/activation.json"
        ))
        .expect("parse the reviewed Tasks read profile");
        let reads = profile["mcp"].as_array().expect("MCP read profiles");
        assert_eq!(reads.len(), 15);
        let missing: Vec<_> = reads
            .iter()
            .map(|row| row.as_str().expect("MCP parity key"))
            .filter(|row| {
                let (server, tool) = row
                    .strip_prefix("MCP ")
                    .and_then(|key| key.split_once(':'))
                    .expect("MCP parity key has a server and tool");
                !PRODUCTION_NATIVE_TOOLS
                    .iter()
                    .any(|key| key.server == server && key.tool == tool)
            })
            .collect();
        assert!(
            missing.is_empty(),
            "missing native Tasks reads: {missing:?}"
        );
    }

    #[test]
    fn production_tasks_selectors_match_the_reviewed_reads_and_writes() {
        let profile: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../tests/contracts/fixtures/b0_read/activation.json"
        ))
        .expect("parse the reviewed Tasks read profile");
        let mut expected: Vec<_> = profile["mcp"]
            .as_array()
            .expect("MCP read profiles")
            .iter()
            .map(|row| {
                row.as_str()
                    .and_then(|row| row.strip_prefix("MCP "))
                    .expect("MCP parity key")
                    .to_owned()
            })
            .collect();
        for (server, tools) in [
            (
                "gobby-tasks",
                &[
                    "add_label",
                    "backup_tasks",
                    "claim_task",
                    "create_task",
                    "de_escalate_task",
                    "delegate_task",
                    "delete_task",
                    "escalate_task",
                    "hand_off_task_claim",
                    "link_task_to_session",
                    "release_task_claim",
                    "remove_label",
                    "reopen_task",
                    "update_observed_files",
                    "update_task",
                ][..],
            ),
            (
                "gobby-tasks-ops",
                &[
                    "append_description_section",
                    "clear_isolation_pair",
                    "doctor_tasks",
                    "get_task_stats",
                    "get_validation_history",
                    "reindex_tasks",
                    "restore_tasks",
                    "set_affected_files",
                    "set_artifact",
                    "set_artifacts_atomic",
                ][..],
            ),
        ] {
            expected.extend(tools.iter().map(|tool| format!("{server}:{tool}")));
        }
        expected.sort_unstable();

        let mut selected: Vec<_> = PRODUCTION_NATIVE_TOOLS
            .iter()
            .filter(|key| {
                matches!(key.server.as_str(), "gobby-tasks" | "gobby-tasks-ops")
                    || (key.server == "gobby-hub" && key.tool == "list_cross_project_tasks")
            })
            .map(|key| format!("{}:{}", key.server, key.tool))
            .collect();
        selected.sort_unstable();
        assert_eq!(selected, expected);
    }

    #[test]
    fn runtime_family_compiles_native_by_default() {
        let home = tempfile::tempdir().expect("isolated runtime home");
        let family = RuntimeFamily::without_service(home.path().to_owned());
        assert_eq!(
            RouteFamily::<()>::default_backend(&family),
            RouteBackend::Native
        );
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

    /// Closure gating and Tasks HTTP defaults are independent of the Hooks backend.
    #[test]
    fn task_closure_gating_does_not_follow_the_hooks_backend() {
        // Serve selects no tasks family yet, so compose it the way the tasks route tests do:
        // the static families plus the tasks crate's family, under default routes.
        let mut families = FAMILIES.to_vec();
        families.push(&gobby_tasks::family::TASKS);
        let tasks: Vec<_> = activation_plan(&families, &BTreeMap::new())
            .into_iter()
            .filter(|entry| {
                entry
                    .family
                    .prefixes()
                    .iter()
                    .any(|prefix| prefix.starts_with("/api/tasks"))
            })
            .map(|entry| (entry.family.name(), entry.backend))
            .collect();
        assert!(!tasks.is_empty(), "the tasks family is registered");
        assert!(
            tasks
                .iter()
                .all(|(_, backend)| *backend == RouteBackend::Proxy),
            "tasks families {tasks:?} leave Proxy by default before #27103 (D41) binds native \
             closure evaluation"
        );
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
