//! The production registry hook: the one ordered place native tool families join the
//! gateway registry (GW-2 ruling 9e9ce3a3).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::http::request::Parts;
use gobby_core::family::{ConfigEpoch, Extensions, FamilyContext};
use gobby_core::mcp::{
    ToolContext, ToolDefinition, ToolError, ToolFamily, ToolRegistry, ToolServer,
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::mcp::dispatch::CallContext;
#[cfg(unix)]
use gobby_daemon::mcp::dispatch::{CanonicalCall, PolicyError, PolicyOutcome, PreDispatch};
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::registry_hook::{
    NativeToolsSlot, ServeDeps, TemplatesHome, fill_native_tools, production_families,
    production_registry,
};
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_templates::agent_descriptors::agent_descriptor_data;
#[cfg(unix)]
use gobby_workflows::engine::hub_enforcement::ToolRegistrations;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::mcp_runtime::ContextHandles;

#[path = "mcp_agent_waits.rs"]
mod mcp_agent_waits;
#[path = "mcp_apply_agent_definition.rs"]
mod mcp_apply_agent_definition;
#[path = "mcp_apply_persona.rs"]
mod mcp_apply_persona;
#[cfg(unix)]
#[path = "mcp_merge.rs"]
mod mcp_merge;
#[path = "mcp_spawn_agent.rs"]
pub(crate) mod mcp_spawn_agent;

fn lazy_pool() -> Arc<Pool> {
    Arc::new(
        Pool::build(
            "postgresql://test@127.0.0.1:1/test",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-registry-hook-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("lazy pool"),
    )
}

#[derive(Deserialize, JsonSchema)]
struct NoArgs {}

async fn ok(_ctx: ToolContext, _args: NoArgs) -> Result<Value, gobby_core::mcp::ToolError> {
    Ok(json!({}))
}

struct Family(&'static [&'static str]);

impl ToolFamily for Family {
    fn server(&self) -> ToolServer {
        ToolServer::new(
            "synthetic",
            "A synthetic server.",
            self.0
                .iter()
                .map(|name| ToolDefinition::new(name, "A synthetic tool.", ok))
                .collect(),
        )
    }
}

/// The task and Projects fragments `production_families` composes first, in listing order.
fn task_and_project_fragments() -> Vec<(String, Vec<String>)> {
    let expected: [(&str, &[&str]); 14] = [
        ("gobby-tasks", &["create_task"]),
        ("gobby-tasks", &["get_task", "list_tasks"]),
        ("gobby-tasks", &["delete_task"]),
        ("gobby-tasks", &["get_session_tasks", "get_task_sessions"]),
        ("gobby-tasks", &["search_tasks"]),
        ("gobby-tasks", &["add_dependency", "remove_dependency"]),
        (
            "gobby-tasks",
            &["get_dependency_tree", "check_dependency_cycles"],
        ),
        (
            "gobby-tasks",
            &[
                "list_ready_tasks",
                "list_blocked_tasks",
                "suggest_next_task",
            ],
        ),
        ("gobby-tasks", &["get_task_diff"]),
        (
            "gobby-tasks-ops",
            &["get_affected_files", "find_file_overlaps"],
        ),
        ("gobby-tasks-ops", &["get_artifacts"]),
        ("gobby-hub", &["get_machine_id"]),
        ("gobby-hub", &["list_all_projects"]),
        ("gobby-hub", &["list_cross_project_tasks"]),
    ];
    expected
        .into_iter()
        .map(|(server, tools)| {
            let tools = tools.iter().map(|tool| (*tool).to_owned());
            (server.to_owned(), tools.collect())
        })
        .collect()
}

/// The session reads `production_families` lists on gobby-sessions, in listing order.
const SESSION_READS: [&str; 7] = [
    "get_session",
    "get_current_session",
    "list_sessions",
    "session_stats",
    "get_usage_breakdown",
    "get_session_commits",
    "query_readonly",
];

/// The session write, handoff, control, message and transcript tools gobby-sessions lists after its reads.
const SESSION_WRITES: [&str; 13] = [
    "register_session",
    "set_status_line",
    "hold_session_claims",
    "release_session_claims_hold",
    "feedback",
    "get_handoff",
    "set_handoff",
    "release_composer",
    "mark_loop_complete",
    "get_session_messages",
    "search_session_messages",
    "get_transcript_status",
    "restore_session_transcript",
];

/// The registry and session fragments composed after the task reads.
fn registry_and_session_fragments() -> Vec<(String, Vec<String>)> {
    vec![
        (
            "gobby-hub".to_owned(),
            vec!["list_cross_project_sessions".to_owned()],
        ),
        ("gobby-hub".to_owned(), vec!["hub_stats".to_owned()]),
        (
            "gobby".to_owned(),
            [
                "list_mcp_servers",
                "add_mcp_server",
                "import_mcp_server",
                "remove_mcp_server",
            ]
            .map(str::to_owned)
            .to_vec(),
        ),
        (
            "gobby-sessions".to_owned(),
            SESSION_READS
                .into_iter()
                .chain(SESSION_WRITES)
                .map(str::to_owned)
                .collect(),
        ),
    ]
}

const RULE_WORKFLOW_TOOLS: [&str; 13] = [
    "evaluate_agent",
    "list_rules",
    "get_rule",
    "toggle_rule",
    "list_variables",
    "get_variable_definition",
    "export_variable",
    "create_rule",
    "update_rule",
    "delete_rule",
    "create_variable",
    "update_variable",
    "delete_variable",
];
const SESSION_VARIABLE_TOOLS: [&str; 2] = ["get_variable", "set_variable"];

const AGENT_TOOLS: &[&str] = &[
    "apply_persona",
    "apply_agent_definition",
    "send_attachment",
    "get_attachment",
    "get_agent_result",
    "get_agent_capture",
    "get_agent_live_output",
    "get_running_agent",
    "list_agent_runs",
    "list_running_agents",
    "running_agent_stats",
    "send_message",
    "get_inter_session_message",
    "get_inter_session_messages",
    "can_spawn_agent",
    "evaluate_spawn",
    "wait_for_agent",
    "wait_for_output",
    "spawn_agent",
    "checkpoint_agent_worktree",
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    "stop_agent",
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    "kill_agent",
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    "cancel_stale_helpers",
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    "end_agent_run",
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    "unregister_agent",
];

const METRICS_TOOLS: [&str; 15] = [
    "get_tool_metrics",
    "get_provider_capacity",
    "get_top_tools",
    "get_failing_tools",
    "get_tool_success_rate",
    "reset_metrics",
    "reset_tool_metrics",
    "cleanup_old_metrics",
    "get_retention_stats",
    "get_usage_report",
    "get_usage_ledger",
    "get_session_tools",
    "get_rule_metrics",
    "get_skill_metrics",
    "get_metrics_timeseries",
];

/// The templates agent-definition tools, in the order their existing descriptors list them.
fn agent_definition_tools() -> Vec<String> {
    let tools: Vec<String> = agent_descriptor_data()
        .iter()
        .map(|descriptor| {
            descriptor["full"]["name"]
                .as_str()
                .expect("descriptor name")
                .to_owned()
        })
        .collect();
    assert_eq!(tools.len(), 8, "the eight agent-definition descriptors");
    tools
}

/// The dormant review-learning server, which serves only the six ledger tools.
const REVIEW_LEARNING: &str = "gobby-review-learning";

/// The review-learning tools, in the order Python's gateway lists them.
fn review_learning_tools() -> Vec<String> {
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/memory_mcp_list_tools_review_learning.json"
    ))
    .expect("review-learning listing recording");
    let tools: Vec<String> = recording["response"]["result"]["structuredContent"]["tools"]
        .as_array()
        .expect("listed tools")
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name").to_owned())
        .collect();
    assert_eq!(tools.len(), 6, "the six review-learning ledger tools");
    tools
}

const MEMORY_SERVER: &str = "gobby-memory";

/// The Memory tools in the order Python lists them.
fn memory_tools() -> Vec<String> {
    let recording: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/memory_mcp_list_tools_memory.json"
    ))
    .expect("Memory listing recording");
    let tools: Vec<String> = recording["response"]["result"]["structuredContent"]["tools"]
        .as_array()
        .expect("listed tools")
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name").to_owned())
        .collect();
    assert_eq!(tools.len(), 26, "the twenty-six Memory ledger tools");
    tools
}

#[test]
fn the_production_hook_contributes_task_session_and_rule_tools_on_proxy() {
    let mut services = Extensions::new();
    let mut deps = serve_deps(&mut services);
    let fragments: Vec<(String, Vec<String>)> = production_families(&mut deps)
        .into_iter()
        .map(|family| {
            let alone = ToolRegistry::new(vec![family]).expect("one fragment");
            let (server, _) = alone.servers().next().expect("its server");
            let tools = alone.tools(server).map(|tool| tool.name().to_owned());
            (server.to_owned(), tools.collect())
        })
        .collect();
    let mut expected = task_and_project_fragments();
    expected.extend(registry_and_session_fragments());
    #[cfg(unix)]
    expected.push((
        "gobby-sessions".to_owned(),
        [
            "capture_output",
            "send_keys",
            "send_wake",
            "terminate_terminal",
        ]
        .map(str::to_owned)
        .to_vec(),
    ));
    expected.push((
        "gobby-voice".to_owned(),
        ["add_vocab", "remove_vocab", "list_vocab", "clear_vocab"]
            .map(str::to_owned)
            .to_vec(),
    ));
    expected.push((
        "gobby-workflows".to_owned(),
        RULE_WORKFLOW_TOOLS.map(str::to_owned).to_vec(),
    ));
    // Python lists pipeline definitions between rule and variable tools and agent definitions.
    let pipeline_tools = [
        "list_pipelines",
        "get_pipeline",
        "create_pipeline",
        "update_pipeline",
        "delete_pipeline",
        "export_pipeline",
    ];
    expected.push((
        "gobby-workflows".to_owned(),
        pipeline_tools.map(str::to_owned).to_vec(),
    ));
    let execution_tools = [
        "run_pipeline",
        "resume_pipeline",
        "cancel_pipeline",
        "fail_pipeline",
        "approve_pipeline",
        "reject_pipeline",
        "get_pipeline_status",
        "get_step_status",
        "list_pipeline_executions",
        "search_pipeline_executions",
        "clear_pipeline_execution_history",
        "evaluate_pipeline",
        "pipeline_eval",
    ];
    expected.push((
        "gobby-workflows".to_owned(),
        execution_tools.map(str::to_owned).to_vec(),
    ));
    expected.push(("gobby-workflows".to_owned(), agent_definition_tools()));
    expected.push((
        "gobby".to_owned(),
        SESSION_VARIABLE_TOOLS.map(str::to_owned).to_vec(),
    ));
    expected.push((
        "gobby-agents".to_owned(),
        AGENT_TOOLS.iter().copied().map(str::to_owned).collect(),
    ));
    let checkouts = ToolRegistry::new(gobby_agents::checkout_tools::families(
        FamilyContext::unconfigured(),
    ))
    .expect("checkout tools");
    for (server, count) in [("gobby-worktrees", 18), ("gobby-clones", 13)] {
        let tools: Vec<_> = checkouts
            .tools(server)
            .map(|tool| tool.name().to_owned())
            .collect();
        assert_eq!(tools.len(), count, "{server}");
        expected.push((server.to_owned(), tools));
    }
    expected.push((
        "gobby-communications".to_owned(),
        [
            "get_messages",
            "link_identity",
            "list_identities",
            "unlink_identity",
        ]
        .map(str::to_owned)
        .to_vec(),
    ));
    expected.push((
        "gobby-config".to_owned(),
        [
            "get_config_schema",
            "get_config_values",
            "patch_config_values",
        ]
        .map(str::to_owned)
        .to_vec(),
    ));
    expected.push((
        "gobby-results".to_owned(),
        ["search_tool_result", "get_tool_result"]
            .map(str::to_owned)
            .to_vec(),
    ));
    expected.push((
        "gobby-metrics".to_owned(),
        METRICS_TOOLS.map(str::to_owned).to_vec(),
    ));
    expected.push(("gobby-decisions".to_owned(), vec!["evaluate".to_owned()]));
    #[cfg(unix)]
    expected.push((
        "gobby-merge".to_owned(),
        MERGE_TOOLS
            .iter()
            .map(|(name, _)| (*name).to_owned())
            .collect(),
    ));
    expected.push((REVIEW_LEARNING.to_owned(), review_learning_tools()));
    expected.push((MEMORY_SERVER.to_owned(), memory_tools()));
    #[cfg(unix)]
    expected.push((
        "gobby-plans".to_owned(),
        [
            "create_plan",
            "get_plan",
            "list_plans",
            "archive_plan",
            "update_plan_hash",
            "regenerate_coverage_manifest",
            "delete_plan",
            "validate_plan",
            "list_plan_review_evidence",
            "get_coverage_snapshot",
            "prepare_plan_review_round",
            "get_plan_review_snapshot",
            "bind_static_review_seats",
            "expire_plan_review_evidence",
            "verify_plan_unchanged",
            "validate_plan_review_coverage",
            "finalize_plan_review_evidence",
            "checkpoint_plan_review_lesson_mint",
            "derive_plan_review_manifest",
            "apply_plan_review_manifest",
            "derive_plan_handoff_manifest",
            "apply_plan_handoff_manifest",
            "apply_plan_review_repairs",
            "render_plan_changelog_round",
            "append_plan_changelog_round",
        ]
        .map(str::to_owned)
        .to_vec(),
    ));
    expected.push((
        "gobby-feedback".to_owned(),
        [
            "get_review_observations",
            "get_review_results",
            "submit_review",
        ]
        .map(str::to_owned)
        .to_vec(),
    ));
    assert_eq!(fragments, expected);

    let registry = production_registry(&mut deps).expect("registry");
    assert!(registry.tool("gobby-tasks", "backup_tasks").is_none());
    // Python declares the project, task and session listings in this order (hub.py).
    let hub: Vec<&str> = registry
        .tools("gobby-hub")
        .map(|tool| tool.name())
        .collect();
    assert_eq!(
        hub,
        [
            "get_machine_id",
            "list_all_projects",
            "list_cross_project_tasks",
            "list_cross_project_sessions",
            "hub_stats",
        ]
    );
    let workflows: Vec<String> = registry
        .tools("gobby-workflows")
        .map(|tool| tool.name().to_owned())
        .collect();
    let mut listed = RULE_WORKFLOW_TOOLS.map(str::to_owned).to_vec();
    listed.extend(pipeline_tools.map(str::to_owned));
    listed.extend(execution_tools.map(str::to_owned));
    listed.extend(agent_definition_tools());
    assert_eq!(workflows, listed);
    let routed: BTreeMap<ToolKey, Backend> = BackendTable::compiled_default(&registry)
        .entries()
        .map(|(key, backend)| (key.clone(), backend))
        .collect();
    let mut proxied = BTreeMap::new();
    for (server, tools) in &expected {
        for tool in tools {
            proxied.insert(ToolKey::new(server, tool), Backend::Proxy);
        }
    }
    assert_eq!(routed, proxied);
}

#[test]
fn metrics_tools_keep_the_recorded_schema_and_default_route() -> anyhow::Result<()> {
    let mut services = Extensions::new();
    let registry = production_registry(&mut serve_deps(&mut services))?;
    let routing = BackendTable::compiled_default(&registry);
    let corpus = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/v3");
    for suffix in [
        "tool_metrics_unknown_argument",
        "provider_capacity_missing_provider",
        "top_tools_unknown_argument",
        "failing_tools_unknown_argument",
        "success_rate_unknown_argument",
        "retention_stats_unknown_argument",
        "usage_report_unknown_argument",
        "session_tools_missing_session",
        "rule_metrics_unknown_argument",
        "skill_metrics_unknown_argument",
        "timeseries_bad_argument",
    ] {
        let fixture: Value = serde_json::from_slice(&std::fs::read(
            corpus.join(format!("obs_mcp_metrics_{suffix}.json")),
        )?)?;
        let name = fixture["invocation"]["tool"]
            .as_str()
            .expect("recorded tool name");
        let tool = registry
            .tool("gobby-metrics", name)
            .unwrap_or_else(|| panic!("metrics tool {name} is missing"));
        let expected = &fixture["response"]["schema"];
        let actual = tool.input_schema();
        for field in ["type", "properties", "required"] {
            assert_eq!(actual[field], expected[field], "{name} schema {field}");
        }
        assert_eq!(routing.backend("gobby-metrics", name), Backend::Proxy);
    }
    // No validation response was captured for these four tools. Their Python
    // descriptors derive these properties from the handlers in tools/metrics.py.
    let optional_string = json!({"type": "string"});
    let filters = json!({"server_name": optional_string, "tool_name": optional_string});
    for (name, properties) in [
        ("reset_metrics", filters.clone()),
        ("reset_tool_metrics", filters),
        (
            "cleanup_old_metrics",
            json!({"retention_days": {"type": "integer", "default": 7}}),
        ),
        (
            "get_usage_ledger",
            json!({
                "session_id": optional_string,
                "task_id": optional_string,
                "cursor": optional_string,
                "limit": {"type": "integer", "default": 200}
            }),
        ),
    ] {
        let tool = registry
            .tool("gobby-metrics", name)
            .unwrap_or_else(|| panic!("metrics tool {name} is missing"));
        let schema = tool.input_schema();
        assert_eq!(schema["type"], "object", "{name}");
        assert_eq!(schema["properties"], properties, "{name}");
        assert_eq!(schema["required"], json!([]), "{name}");
        assert_eq!(routing.backend("gobby-metrics", name), Backend::Proxy);
    }
    Ok(())
}

/// The fixture is Python's own `evaluate` descriptor, dumped from its registry.
#[test]
fn the_production_registry_lists_the_python_decisions_descriptor_on_proxy() {
    let expected: Value = serde_json::from_str(include_str!("fixtures/decisions_evaluate.json"))
        .expect("the Python descriptor");
    let mut services = Extensions::new();
    let registry = production_registry(&mut serve_deps(&mut services)).expect("registry");
    let tool = registry
        .tool("gobby-decisions", "evaluate")
        .expect("registered decisions tool");
    assert_eq!(Some(tool.description()), expected["description"].as_str());
    assert_eq!(tool.input_schema(), &expected["inputSchema"]);
    assert!(tool.read_only());
    assert_eq!(
        BackendTable::compiled_default(&registry).backend("gobby-decisions", "evaluate"),
        Backend::Proxy
    );
}

#[test]
fn the_production_hook_registers_review_learning_on_proxy_with_only_the_six_tools() {
    let mut services = Extensions::new();
    let registry = production_registry(&mut serve_deps(&mut services)).expect("registry");
    let listed: Vec<String> = registry
        .tools(REVIEW_LEARNING)
        .map(|tool| tool.name().to_owned())
        .collect();
    assert_eq!(listed, review_learning_tools(), "exactly the six, in order");

    // Each tool uses its native descriptor and generates its brief from the schema.
    let read_only = [
        "recall_review_lessons_for_files",
        "recall_review_lessons_by_class",
        "list_check_keys",
    ];
    for descriptor in [
        gobby_memory::mcp::review_context::recall_context_descriptor(),
        gobby_memory::mcp::review_files::recall_for_files_descriptor(),
        gobby_memory::mcp::review_tools::recall_by_class_descriptor(),
        gobby_memory::mcp::review_tools::list_check_keys_descriptor(),
        gobby_memory::mcp::review_retire::retire_lesson_descriptor(),
        gobby_memory::mcp::review_record::record_lesson_descriptor(),
    ] {
        let name = descriptor.name;
        let tool = registry
            .tool(REVIEW_LEARNING, name)
            .expect("registered review-learning tool");
        assert_eq!(tool.description(), descriptor.description, "{name}");
        assert_eq!(tool.brief(), None, "{name}");
        assert_eq!(tool.input_schema(), &descriptor.input_schema, "{name}");
        assert_eq!(tool.read_only(), read_only.contains(&name), "{name}");
    }

    // On code defaults all six stay on Proxy.
    let six: Vec<ToolKey> = review_learning_tools()
        .into_iter()
        .map(|tool| ToolKey::new(REVIEW_LEARNING, tool))
        .collect();
    let routed: BTreeMap<ToolKey, Backend> = BackendTable::compiled_default(&registry)
        .entries()
        .filter(|(key, _)| key.server == REVIEW_LEARNING)
        .map(|(key, backend)| (key.clone(), backend))
        .collect();
    let proxied: BTreeMap<ToolKey, Backend> = six
        .iter()
        .map(|key| (key.clone(), Backend::Proxy))
        .collect();
    assert_eq!(routed, proxied);

    // A harness selection of the six turns only those keys Native.
    #[cfg(unix)]
    {
        // Serve binds the gateway policy; a Native selection without one is refused.
        let policy: Arc<dyn PreDispatch> = Arc::new(AllowAll);
        let table = gobby_daemon::serve::backend_table(&registry, &six, Some(policy))
            .expect("the harness selects the six review-learning tools");
        for (key, backend) in table.entries() {
            let expected = if key.server == REVIEW_LEARNING {
                Backend::Native
            } else {
                Backend::Proxy
            };
            assert_eq!(backend, expected, "{}:{}", key.server, key.tool);
        }
    }
}

#[cfg(unix)]
const MERGE_TOOLS: [(&str, bool); 12] = [
    ("merge_start", false),
    ("merge_status", false),
    ("merge_resolve", false),
    ("merge_apply", false),
    ("merge_abort", false),
    ("probe_branch_protection", true),
    ("analyze_merge_landscape", true),
    ("predict_conflicts", true),
    ("cherry_pick_into_worktree", false),
    ("merge_subset", false),
    ("verify_in_worktree", false),
    ("inspect_merge_state", true),
];

#[cfg(unix)]
#[test]
fn the_production_gateway_registers_the_source_merge_catalog_on_proxy() {
    let mut services = Extensions::new();
    let registry = production_registry(&mut serve_deps(&mut services)).expect("registry");
    let server = "gobby-merge";
    let catalog: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/family_policy/catalog_src.json"
    ))
    .expect("source catalog");
    let rows = catalog["tools"][server].as_array().expect("merge rows");
    assert_eq!(rows.len(), MERGE_TOOLS.len());
    assert_eq!(registry.tools(server).count(), rows.len());
    let defaults = BackendTable::compiled_default(&registry);
    let mut keys = Vec::new();
    for (name, read_only) in MERGE_TOOLS {
        assert!(
            rows.iter()
                .any(|row| row["server"] == server && row["tool"] == name)
        );
        let tool = registry.tool(server, name).expect("registered merge tool");
        assert_eq!(tool.read_only(), read_only, "{name}");
        assert_eq!(defaults.backend(server, name), Backend::Proxy);
        keys.push(ToolKey::new(server, name));
    }
    #[cfg(unix)]
    {
        let policy: Arc<dyn PreDispatch> = Arc::new(AllowAll);
        let selected = gobby_daemon::serve::backend_table(&registry, &keys, Some(policy))
            .expect("select the merge tools");
        for (key, backend) in selected.entries() {
            let expected = if key.server == server {
                Backend::Native
            } else {
                Backend::Proxy
            };
            assert_eq!(backend, expected, "{}:{}", key.server, key.tool);
        }
    }
}

#[test]
fn the_production_hook_registers_the_memory_tools_on_proxy() {
    let mut services = Extensions::new();
    let registry = production_registry(&mut serve_deps(&mut services)).expect("registry");
    let listed: Vec<String> = registry
        .tools(MEMORY_SERVER)
        .map(|tool| tool.name().to_owned())
        .collect();
    assert_eq!(listed, memory_tools(), "exactly Python's tools, in order");
    // Python's server description (memory.py).
    assert_eq!(
        registry
            .servers()
            .find_map(|(server, description)| (server == MEMORY_SERVER).then_some(description)),
        Some(
            "Memory management - create_memory, search_memories, review_task_memories, \
             delete_memory, get_related_memories"
        )
    );

    // Each tool carries its native descriptor and Python's read-only flag.
    let read_only = [
        "list_memories",
        "get_related_memories",
        "memory_stats",
        "search_knowledge_graph",
        "memory_dream_status",
        "memory_dream_decisions",
    ];
    for descriptor in gobby_memory::mcp::descriptors::descriptors() {
        let name = descriptor.name;
        let tool = registry
            .tool(MEMORY_SERVER, name)
            .expect("registered Memory tool");
        assert_eq!(tool.description(), descriptor.description, "{name}");
        assert_eq!(tool.brief(), Some(descriptor.brief), "{name}");
        assert_eq!(tool.input_schema(), &descriptor.input_schema, "{name}");
        assert_eq!(tool.read_only(), read_only.contains(&name), "{name}");
    }

    // On code defaults every Memory tool stays on Proxy.
    let keys: Vec<ToolKey> = memory_tools()
        .into_iter()
        .map(|tool| ToolKey::new(MEMORY_SERVER, tool))
        .collect();
    let routed: BTreeMap<ToolKey, Backend> = BackendTable::compiled_default(&registry)
        .entries()
        .filter(|(key, _)| key.server == MEMORY_SERVER)
        .map(|(key, backend)| (key.clone(), backend))
        .collect();
    let proxied: BTreeMap<ToolKey, Backend> = keys
        .iter()
        .map(|key| (key.clone(), Backend::Proxy))
        .collect();
    assert_eq!(routed, proxied);

    // A harness selection of the Memory tools turns only those keys Native.
    #[cfg(unix)]
    {
        // Serve binds the gateway policy; a Native selection without one is refused.
        let policy: Arc<dyn PreDispatch> = Arc::new(AllowAll);
        let table = gobby_daemon::serve::backend_table(&registry, &keys, Some(policy))
            .expect("the harness selects the Memory tools");
        for (key, backend) in table.entries() {
            let expected = if key.server == MEMORY_SERVER {
                Backend::Native
            } else {
                Backend::Proxy
            };
            assert_eq!(backend, expected, "{}:{}", key.server, key.tool);
        }
    }
}

#[test]
fn the_production_hook_leaves_the_agent_definition_tools_out_without_a_home() {
    let mut services = Extensions::new();
    let mut deps = ServeDeps {
        composer_release: None,
        pool: lazy_pool(),
        services: &mut services,
        #[cfg(unix)]
        worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
            tokio::sync::watch::channel(None).1,
        ),
    };
    let registry = production_registry(&mut deps).expect("registry");
    for tool in agent_definition_tools() {
        assert!(registry.tool("gobby-workflows", &tool).is_none(), "{tool}");
    }
}

#[test]
fn the_production_registry_serves_the_python_sessions_description() {
    let mut services = Extensions::new();
    let mut deps = serve_deps(&mut services);
    let registry = production_registry(&mut deps).expect("registry");
    // Python's sessions registry (src/gobby/mcp_proxy/tools/sessions/_factory.py).
    assert_eq!(
        registry
            .servers()
            .find(|(server, _)| *server == "gobby-sessions"),
        Some((
            "gobby-sessions",
            "Session management and message querying - CRUD, retrieval, search"
        ))
    );
}

#[test]
fn the_production_registry_lists_the_python_agent_tool_schemas_on_proxy() {
    let mut services = Extensions::new();
    let registry = production_registry(&mut serve_deps(&mut services)).expect("registry");
    assert_eq!(
        registry.servers().find(|(name, _)| *name == "gobby-agents"),
        Some((
            "gobby-agents",
            "Agent spawning - start, monitor, and manage subagents"
        ))
    );
    let names = registry.tools("gobby-agents").map(|tool| tool.name());
    assert!(names.eq(AGENT_TOOLS.iter().copied()));
    let backends = BackendTable::compiled_default(&registry);
    for (name, read_only) in [
        ("send_attachment", false),
        ("get_attachment", true),
        ("get_agent_result", true),
        ("get_agent_capture", true),
        ("get_agent_live_output", true),
        ("get_running_agent", true),
        ("list_agent_runs", true),
        ("list_running_agents", true),
        ("running_agent_stats", true),
        ("send_message", false),
        ("get_inter_session_message", true),
        ("get_inter_session_messages", true),
        ("wait_for_agent", false),
        ("wait_for_output", true),
        ("spawn_agent", false),
    ] {
        let tool = registry.tool("gobby-agents", name).expect("agent tool");
        assert_eq!(tool.read_only(), read_only);
        assert_eq!(backends.backend("gobby-agents", name), Backend::Proxy);
    }
    for (name, recorded) in [
        (
            "apply_persona",
            include_str!("../../../tests/contracts/v3/agents_mcp_schema_apply_persona.json"),
        ),
        (
            "apply_agent_definition",
            include_str!(
                "../../../tests/contracts/v3/agents_mcp_schema_apply_agent_definition.json"
            ),
        ),
    ] {
        let recording: Value = serde_json::from_str(recorded).expect("agent tool recording");
        let expected = &recording["response"]["result"]["structuredContent"]["tool"];
        let tool = registry.tool("gobby-agents", name).expect("agent tool");
        assert_eq!(Some(tool.name()), expected["name"].as_str());
        assert_eq!(Some(tool.description()), expected["description"].as_str());
        assert_eq!(tool.input_schema(), &expected["inputSchema"]);
        assert!(!tool.read_only());
        assert_eq!(backends.backend("gobby-agents", name), Backend::Proxy);
    }
}

#[cfg(unix)]
#[test]
fn the_production_hook_registers_terminal_tools_without_activating_them() {
    let mut services = Extensions::new();
    let mut deps = serve_deps(&mut services);
    let registry = production_registry(&mut deps).expect("registry");
    let terminal_tools = [
        "capture_output",
        "send_keys",
        "send_wake",
        "terminate_terminal",
    ];
    // The session tools list first, as Python registers them before the terminal tools.
    assert!(
        registry
            .tools("gobby-sessions")
            .map(|tool| tool.name())
            .eq(SESSION_READS
                .into_iter()
                .chain(SESSION_WRITES)
                .chain(terminal_tools))
    );

    let recorded_schemas = [
        include_str!("../../../tests/contracts/v3/sessions_mcp_schema_capture_output.json"),
        include_str!("../../../tests/contracts/v3/sessions_mcp_schema_send_keys.json"),
        include_str!("../../../tests/contracts/v3/sessions_mcp_schema_send_wake.json"),
        include_str!("../../../tests/contracts/v3/sessions_mcp_schema_terminate_terminal.json"),
    ];
    for (name, recording) in terminal_tools.into_iter().zip(recorded_schemas) {
        let recording: Value = serde_json::from_str(recording).expect("terminal schema recording");
        let expected = &recording["response"]["result"]["structuredContent"]["tool"];
        let tool = registry
            .tool("gobby-sessions", name)
            .expect("terminal tool");
        assert_eq!(Some(tool.name()), expected["name"].as_str(), "{name} name");
        assert_eq!(
            Some(tool.description()),
            expected["description"].as_str(),
            "{name} description"
        );
        assert_eq!(
            tool.input_schema(),
            &expected["inputSchema"],
            "{name} schema"
        );
    }

    let table = BackendTable::compiled_default(&registry);
    assert!(
        table
            .entries()
            .all(|(_, backend)| backend == Backend::Proxy)
    );
}

#[cfg(unix)]
#[test]
fn hook_registration_policy_reads_production_operator_tags() {
    let mut services = Extensions::new();
    let registry = production_registry(&mut serve_deps(&mut services)).expect("registry");
    let tools = Arc::new(native_tools(registry));
    let slot = NativeToolsSlot::default();
    slot.fill(&tools);

    let policy = slot.tool_class_policy();
    let classifications = [
        Some("capture_output"),
        Some("send_keys"),
        Some("send_wake"),
        Some("terminate_terminal"),
        Some("unknown_tool"),
        None,
    ]
    .map(|name| policy.is_operator_tool(name));
    assert_eq!(classifications, [true, true, false, false, false, false]);
}

#[cfg(unix)]
#[tokio::test]
async fn hook_registration_policy_reads_production_read_only_flags() {
    let mut services = Extensions::new();
    let registry = production_registry(&mut serve_deps(&mut services)).expect("registry");
    let tools = Arc::new(native_tools(registry));
    let slot = NativeToolsSlot::default();
    slot.fill(&tools);

    let read_only = [
        slot.is_read_only("gobby-sessions", "capture_output").await,
        slot.is_read_only("gobby-sessions", "send_keys").await,
        slot.is_read_only("gobby-sessions", "unknown_tool").await,
        slot.is_read_only("unknown_server", "capture_output").await,
    ];
    assert_eq!(read_only, [Ok(true), Ok(false), Ok(false), Ok(false)]);
    for (server, tool) in [
        ("gobby-config", "get_config_schema"),
        ("gobby-config", "get_config_values"),
        ("gobby-hub", "get_machine_id"),
    ] {
        assert_eq!(slot.is_read_only(server, tool).await, Ok(true), "{tool}");
    }
}

/// A Python tool that raises answers its exception's text as an execution error.
#[cfg(unix)]
fn execution_error(answer: Result<Value, ToolError>) -> String {
    match answer {
        Err(ToolError::Failed { code, message }) if code == "EXECUTION_ERROR" => message,
        other => panic!("no execution error: {other:?}"),
    }
}

#[cfg(unix)]
#[tokio::test]
async fn config_values_before_the_runtime_is_ready_are_an_execution_error() {
    let mut services = Extensions::new();
    let registry = production_registry(&mut serve_deps(&mut services)).expect("registry");
    let answer = registry
        .call(
            "gobby-config",
            "get_config_values",
            ToolContext::default(),
            json!({}),
        )
        .await;
    assert_eq!(
        execution_error(answer),
        "Configuration runtime is not ready"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn the_machine_id_tool_reads_the_served_homes_file() {
    const MACHINE: &str = "27722000-0000-4000-8000-000000000001";
    let home = tempfile::tempdir().expect("home");
    let file = home.path().join("machine_id");
    let mut services = Extensions::new();
    let mut deps = serve_deps(&mut services);
    deps.services.insert(TemplatesHome(home.path().to_owned()));
    let registry = production_registry(&mut deps).expect("registry");
    let call = || {
        registry.call(
            "gobby-hub",
            "get_machine_id",
            ToolContext::default(),
            json!({}),
        )
    };
    let missing = json!({
        "success": false,
        "error": "machine_id not found - daemon may not have initialized properly",
    });
    assert_eq!(call().await.expect("an absent file"), missing);
    std::fs::write(&file, "\n").expect("empty machine id");
    assert_eq!(call().await.expect("an empty file"), missing);
    std::fs::write(&file, format!("{MACHINE}\n")).expect("machine id");
    assert_eq!(
        call().await.expect("a machine id"),
        json!({"success": true, "machine_id": MACHINE})
    );
    const FAILED: &str = "Failed to retrieve or create machine ID: ";
    std::fs::write(&file, "7".repeat(4097)).expect("an oversized machine id");
    assert!(execution_error(call().await).starts_with(FAILED));
    std::fs::remove_file(&file).expect("remove the machine id");
    let made = std::process::Command::new("mkfifo").arg(&file).status();
    assert!(made.expect("mkfifo").success());
    assert!(execution_error(call().await).starts_with(FAILED));
    std::fs::remove_file(&file).expect("remove the pipe");
    std::fs::create_dir(&file).expect("an unreadable machine id");
    assert!(execution_error(call().await).starts_with(FAILED));
}

fn serve_deps(services: &mut Extensions) -> ServeDeps<'_> {
    // A synthetic home that no test writes under, as serve's resolved one would be.
    services.insert(TemplatesHome(PathBuf::from(
        "/nonexistent/synthetic-gobby-home",
    )));
    ServeDeps {
        composer_release: None,
        pool: lazy_pool(),
        services,
        #[cfg(unix)]
        worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
            tokio::sync::watch::channel(None).1,
        ),
    }
}

#[cfg(not(unix))]
#[test]
fn the_production_hook_contributes_no_terminal_tools_on_non_unix() {
    let mut services = Extensions::new();
    let registry = production_registry(&mut serve_deps(&mut services)).expect("registry");
    assert!(
        registry
            .tools("gobby-sessions")
            .map(|tool| tool.name())
            .eq(SESSION_READS.into_iter().chain(SESSION_WRITES))
    );
    assert!(
        BackendTable::compiled_default(&registry)
            .entries()
            .all(|(_, backend)| backend == Backend::Proxy)
    );
}

#[test]
fn a_service_a_family_shares_reaches_its_routes_context() {
    struct Service(&'static str);
    struct RouteService(Arc<Service>);
    struct ServiceFamily(Arc<Service>);

    impl ToolFamily for ServiceFamily {
        fn server(&self) -> ToolServer {
            let service = Arc::clone(&self.0);
            let tool =
                ToolDefinition::new("read", "Read the shared service.", move |_, _: NoArgs| {
                    let service = Arc::clone(&service);
                    async move { Ok(json!({"value": service.0})) }
                });
            ToolServer::new("fixture-service", "A synthetic service family.", vec![tool])
        }
    }

    fn contribute(deps: &mut ServeDeps<'_>) -> ServiceFamily {
        let service = Arc::new(Service("shared"));
        deps.services.insert(RouteService(Arc::clone(&service)));
        ServiceFamily(service)
    }

    let mut services = Extensions::new();
    let mut deps = serve_deps(&mut services);
    let family = contribute(&mut deps);
    let context = ContextHandles::new(None, ConfigEpoch::unpublished()).context(services);
    let route_service = context.extension::<RouteService>().expect("route service");
    assert!(Arc::ptr_eq(&family.0, &route_service.0));
    let registry = ToolRegistry::new(vec![Box::new(family)]).expect("registry");
    assert!(registry.tool("fixture-service", "read").is_some());
}

/// A policy that allows every call: the one serve binds is the gateway's.
#[cfg(unix)]
struct AllowAll;

#[cfg(unix)]
impl PreDispatch for AllowAll {
    fn deadline(&self) -> Duration {
        Duration::from_secs(1)
    }

    fn before<'a>(
        &'a self,
        _ctx: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async { Ok(PolicyOutcome::Allow) })
    }
}

struct NoSessions;

impl CallerSessions for NoSessions {
    fn resolve<'a>(
        &'a self,
        _inbound: &'a Parts,
        _reference: &'a str,
        _project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async { None })
    }
}

/// Native tools over `registry` and its compiled default table, as serve builds them.
fn native_tools(registry: ToolRegistry) -> NativeTools {
    let entries: Vec<_> = BackendTable::compiled_default(&registry)
        .entries()
        .map(|(key, backend)| (key.clone(), backend))
        .collect();
    let table = BackendTable::new(entries, None).expect("the default table builds");
    NativeTools::new(registry, table, Arc::new(NoSessions))
}

#[test]
fn a_family_reaches_the_native_tools_serve_builds_after_it() {
    let mut services = Extensions::new();
    let registry = production_registry(&mut serve_deps(&mut services)).expect("registry");
    // serve builds the tools after composing the families, then inserts them in the bag.
    services.insert(native_tools(registry));
    let context = ContextHandles::new(None, ConfigEpoch::unpublished()).context(services);
    let slot = context
        .extension::<NativeToolsSlot>()
        .expect("the composer puts a slot in the bag before the families compose");
    assert!(
        slot.get().is_none(),
        "the slot is empty until serve fills it"
    );

    fill_native_tools(&context);

    let tools = context.extension::<NativeTools>().expect("serve's tools");
    let reached = slot.get().expect("the filled slot reaches the tools");
    assert!(Arc::ptr_eq(&reached, &tools));
}

#[test]
fn the_native_tools_slot_is_empty_until_filled_and_does_not_keep_tools_alive() {
    let slot = NativeToolsSlot::default();
    assert!(slot.get().is_none());
    let first = Arc::new(native_tools(ToolRegistry::new(Vec::new()).expect("empty")));
    let second = Arc::new(native_tools(ToolRegistry::new(Vec::new()).expect("empty")));
    slot.fill(&first);
    slot.fill(&second);
    let reached = slot.get().expect("filled");
    assert!(Arc::ptr_eq(&reached, &first), "the first fill stays");
    drop(reached);
    drop(first);
    assert!(
        slot.get().is_none(),
        "the slot holds the tools weakly, so dropping serve's Arc empties it"
    );
}

#[test]
fn composer_position_is_the_listing_order_within_a_server() {
    let families: Vec<Box<dyn ToolFamily>> = vec![
        Box::new(Family(&["zeta", "alpha"])),
        Box::new(Family(&["mid"])),
    ];
    let registry = ToolRegistry::new(families).expect("registry");
    let listed: Vec<&str> = registry
        .tools("synthetic")
        .map(|tool| tool.name())
        .collect();
    assert_eq!(listed, ["zeta", "alpha", "mid"]);
}

/// The Sessions routes read the terminal owner from the same bag the gateway fills, so
/// building the production families binds it for both.
#[cfg(unix)]
#[test]
fn the_production_hook_binds_the_sessions_terminal_owner() {
    let mut services = Extensions::new();
    let mut deps = ServeDeps {
        composer_release: None,
        pool: lazy_pool(),
        services: &mut services,
        worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
            tokio::sync::watch::channel(None).1,
        ),
    };
    drop(production_families(&mut deps));
    assert!(
        services
            .get::<gobby_sessions::ports::SessionTerminalsPort>()
            .is_some()
    );
}

/// The owner the production hook binds stops tracked terminals through the host the
/// served home names. With a UUID machine id the owner has a host, so expiry goes on to
/// read the row and meets the unreachable pool; with none it answers unavailable at once.
#[cfg(unix)]
#[test]
fn the_production_hook_binds_the_expiry_host_from_the_served_home() {
    use gobby_core::domain_error::DomainErrorClass;

    let bound = tempfile::tempdir().expect("bound home");
    std::fs::write(
        bound.path().join("machine_id"),
        "26589000-0000-4000-8000-000000000001\n",
    )
    .expect("machine id");
    let unbound = tempfile::tempdir().expect("unbound home");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let classes: Vec<DomainErrorClass> = [bound.path(), unbound.path()]
        .into_iter()
        .map(|home| {
            let mut services = Extensions::new();
            services.insert(TemplatesHome(home.to_owned()));
            let mut deps = ServeDeps {
                composer_release: None,
                pool: lazy_pool(),
                services: &mut services,
                worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
                    tokio::sync::watch::channel(None).1,
                ),
            };
            drop(production_families(&mut deps));
            let port = services
                .get::<gobby_sessions::ports::SessionTerminalsPort>()
                .expect("the hook binds the owner");
            let answer = runtime.block_on(port.0.terminate_tracked(
                uuid::Uuid::from_u128(0x26589000_0000_4000_8000_000000000002),
                uuid::Uuid::from_u128(0x26589000_0000_4000_8000_000000000003),
            ));
            answer.expect_err("nothing is killed").class()
        })
        .collect();
    assert_eq!(
        classes,
        [DomainErrorClass::Internal, DomainErrorClass::Unavailable]
    );
}
