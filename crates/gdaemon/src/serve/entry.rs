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

#[cfg(any(unix, windows))]
pub(super) const TASK_WRITE_TOOLS: [(&str, &str); 27] = [
    ("gobby-tasks", "add_dependency"),
    ("gobby-tasks", "add_label"),
    ("gobby-tasks", "backup_tasks"),
    ("gobby-tasks", "claim_task"),
    ("gobby-tasks", "create_task"),
    ("gobby-tasks", "de_escalate_task"),
    ("gobby-tasks", "delegate_task"),
    ("gobby-tasks", "delete_task"),
    ("gobby-tasks", "escalate_task"),
    ("gobby-tasks", "hand_off_task_claim"),
    ("gobby-tasks", "link_task_to_session"),
    ("gobby-tasks", "release_task_claim"),
    ("gobby-tasks", "remove_dependency"),
    ("gobby-tasks", "remove_label"),
    ("gobby-tasks", "reopen_task"),
    ("gobby-tasks", "update_observed_files"),
    ("gobby-tasks", "update_task"),
    ("gobby-tasks-ops", "append_description_section"),
    ("gobby-tasks-ops", "clear_isolation_pair"),
    ("gobby-tasks-ops", "doctor_tasks"),
    ("gobby-tasks-ops", "get_task_stats"),
    ("gobby-tasks-ops", "get_validation_history"),
    ("gobby-tasks-ops", "reindex_tasks"),
    ("gobby-tasks-ops", "restore_tasks"),
    ("gobby-tasks-ops", "set_affected_files"),
    ("gobby-tasks-ops", "set_artifact"),
    ("gobby-tasks-ops", "set_artifacts_atomic"),
];

#[cfg(any(unix, windows))]
pub(super) const CLOSE_AND_LANDING_TOOLS: [(&str, &str); 9] = [
    ("gobby-tasks", "close_task"),
    ("gobby-tasks", "repair_closed_candidate"),
    ("gobby-tasks", "record_attestation"),
    ("gobby-tasks", "list_attestations"),
    ("gobby-tasks", "link_commit"),
    ("gobby-tasks", "unlink_commit"),
    ("gobby-tasks", "auto_link_commits"),
    ("gobby-tasks-ops", "set_landing_freeze"),
    ("gobby-tasks-ops", "land_commit"),
];

/// The reviewed tools of the two Memory servers, native whenever Memory is. A new tool of either
/// server needs its own routing decision here.
#[cfg(any(unix, windows))]
pub(super) const MEMORY_TOOLS: [(&str, &str); 32] = [
    ("gobby-memory", "backup_memories"),
    ("gobby-memory", "create_memory"),
    ("gobby-memory", "delete_memory"),
    ("gobby-memory", "demote_memory_from_global"),
    ("gobby-memory", "densify_knowledge_graph_cooccurrence"),
    ("gobby-memory", "get_memory"),
    ("gobby-memory", "get_related_memories"),
    ("gobby-memory", "list_memories"),
    ("gobby-memory", "memory_dream"),
    ("gobby-memory", "memory_dream_decisions"),
    ("gobby-memory", "memory_dream_revert"),
    ("gobby-memory", "memory_dream_status"),
    ("gobby-memory", "memory_stats"),
    ("gobby-memory", "move_memory"),
    ("gobby-memory", "promote_memory_to_global"),
    ("gobby-memory", "rebuild_crossrefs"),
    ("gobby-memory", "rebuild_knowledge_graph"),
    ("gobby-memory", "recluster_knowledge_graph_entities"),
    ("gobby-memory", "reindex_embeddings"),
    ("gobby-memory", "restore_memories"),
    ("gobby-memory", "restore_memory"),
    ("gobby-memory", "review_task_memories"),
    ("gobby-memory", "search_knowledge_graph"),
    ("gobby-memory", "search_memories"),
    ("gobby-memory", "surface_memories"),
    ("gobby-memory", "update_memory"),
    ("gobby-review-learning", "list_check_keys"),
    ("gobby-review-learning", "recall_review_context"),
    ("gobby-review-learning", "recall_review_lessons_by_class"),
    ("gobby-review-learning", "recall_review_lessons_for_files"),
    ("gobby-review-learning", "record_review_lesson"),
    ("gobby-review-learning", "retire_review_lesson"),
];

/// The individually reviewed MCP tools selected by production serve.
#[cfg(any(unix, windows))]
static PRODUCTION_NATIVE_TOOLS: std::sync::LazyLock<Vec<ToolKey>> =
    std::sync::LazyLock::new(|| {
        [
            ("gobby-agents", "evaluate_spawn"),
            ("gobby-hub", "list_cross_project_tasks"),
            ("gobby-tasks-ops", "find_file_overlaps"),
            ("gobby-tasks-ops", "get_affected_files"),
            ("gobby-tasks-ops", "get_artifacts"),
            ("gobby-tasks", "check_dependency_cycles"),
            ("gobby-tasks", "get_dependency_tree"),
            ("gobby-tasks", "get_session_tasks"),
            ("gobby-tasks", "get_task"),
            ("gobby-tasks", "get_task_diff"),
            ("gobby-tasks", "get_task_sessions"),
            ("gobby-tasks", "list_blocked_tasks"),
            ("gobby-tasks", "list_ready_tasks"),
            ("gobby-tasks", "list_tasks"),
            ("gobby-tasks", "search_tasks"),
            ("gobby-tasks", "suggest_next_task"),
            ("gobby-workflows", "evaluate_agent"),
        ]
        .into_iter()
        .chain(TASK_WRITE_TOOLS)
        .chain(CLOSE_AND_LANDING_TOOLS)
        .map(|(server, tool)| ToolKey::new(server, tool))
        .collect()
    });

/// Entry point for `gdaemon serve`. Builds a tokio runtime for this subcommand only.
/// `inherited` is the handoff tuple `main` captured, adopted before any startup effect.
#[cfg(unix)]
pub fn run(inherited: Option<InheritedClaimInput>) -> Result<ServeExit> {
    run_adopting(
        crate::startup::START_FORM,
        RUNNER_DEFAULT,
        GatewayMount::default(),
        &PRODUCTION_NATIVE_TOOLS,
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
        &PRODUCTION_NATIVE_TOOLS,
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
        &PRODUCTION_NATIVE_TOOLS,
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
    use std::collections::{BTreeMap, BTreeSet};

    use gobby_core::bootstrap::RouteBackend;
    use gobby_core::mcp::ToolRegistry;
    use gobby_core::route_family::RouteFamily;
    use gobby_ingress::family::HOOKS_FAMILY;
    use gobby_runtime::RuntimeFamily;

    use super::{MEMORY_TOOLS, PRODUCTION_NATIVE_TOOLS};
    use crate::front_door::registry::{FAMILIES, activation_plan};
    use crate::mcp::in_process::memory::MemoryToolsFamily;
    use crate::mcp::in_process::review_learning::ReviewLearningFamily;

    #[test]
    fn production_selects_both_native_evaluation_tools() {
        for (server, tool) in [
            ("gobby-workflows", "evaluate_agent"),
            ("gobby-agents", "evaluate_spawn"),
        ] {
            assert!(
                PRODUCTION_NATIVE_TOOLS
                    .iter()
                    .any(|key| key.server == server && key.tool == tool),
                "{server}:{tool} must use the native evaluation path"
            );
        }
    }

    #[test]
    fn production_selects_all_reviewed_task_reads() {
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
    fn production_tasks_selectors_match_the_reviewed_reads_writes_and_close() {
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
                    "add_dependency",
                    "add_label",
                    "auto_link_commits",
                    "backup_tasks",
                    "claim_task",
                    "close_task",
                    "create_task",
                    "de_escalate_task",
                    "delegate_task",
                    "delete_task",
                    "escalate_task",
                    "hand_off_task_claim",
                    "link_commit",
                    "link_task_to_session",
                    "list_attestations",
                    "record_attestation",
                    "release_task_claim",
                    "remove_dependency",
                    "remove_label",
                    "reopen_task",
                    "repair_closed_candidate",
                    "unlink_commit",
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
                    "land_commit",
                    "reindex_tasks",
                    "restore_tasks",
                    "set_affected_files",
                    "set_artifact",
                    "set_artifacts_atomic",
                    "set_landing_freeze",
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
    fn every_registered_memory_tool_has_a_reviewed_routing_decision() {
        let registry = ToolRegistry::new(vec![
            Box::new(MemoryToolsFamily::new(&gobby_memory::MEMORY)),
            Box::new(ReviewLearningFamily::new(&gobby_memory::MEMORY)),
        ])
        .expect("the two Memory servers register");
        let registered: BTreeSet<_> = registry
            .servers()
            .flat_map(|(server, _)| {
                registry
                    .tools(server)
                    .map(move |tool| (server.to_owned(), tool.name().to_owned()))
            })
            .collect();
        let reviewed: BTreeSet<_> = MEMORY_TOOLS
            .map(|(server, tool)| (server.to_owned(), tool.to_owned()))
            .into();
        assert_eq!(registered, reviewed);
        assert_eq!(
            reviewed.len(),
            MEMORY_TOOLS.len(),
            "no tool is listed twice"
        );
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

    /// HOOK-3 C2: the worker preflight answers no tool scope, so native Memory tools require the
    /// hooks family, and with it the hook door's gateway policy, to resolve Native by default.
    #[test]
    fn a_native_memory_tool_requires_native_hooks() {
        let plan = activation_plan(FAMILIES, &BTreeMap::new());
        for family in ["memory", HOOKS_FAMILY] {
            assert!(
                plan.iter().any(|entry| {
                    entry.family.name() == family && entry.backend == RouteBackend::Native
                }),
                "{family} runs natively by default"
            );
        }
    }

    /// The Tasks family handles explicit close. It takes claim only once its start has bound
    /// the assignment notifier, so a family that has not started leaves claim to the proxy.
    #[test]
    fn production_tasks_claims_close_and_leaves_claim_to_proxy_before_start() {
        use axum::http::{Method, Request};

        let tasks = activation_plan(FAMILIES, &BTreeMap::new())
            .into_iter()
            .find(|entry| entry.family.name() == "tasks")
            .expect("production Tasks family");
        assert_eq!(tasks.backend, RouteBackend::Native);
        for (method, path, owned) in [
            (Method::GET, "/api/tasks/1", true),
            (Method::DELETE, "/api/tasks/1", true),
            (Method::POST, "/api/tasks/1/close", true),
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
    }
}
