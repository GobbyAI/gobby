//! The production registry hook: the one ordered place native tool families join the
//! gateway registry (GW-2 ruling 9e9ce3a3).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_families, production_registry};
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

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

#[test]
fn the_production_hook_contributes_the_task_and_session_reads_on_proxy() {
    let deps = ServeDeps { pool: lazy_pool() };
    let fragments: Vec<(String, Vec<String>)> = production_families(&deps)
        .into_iter()
        .map(|family| {
            let alone = ToolRegistry::new(vec![family]).expect("one fragment");
            let (server, _) = alone.servers().next().expect("its server");
            let tools = alone.tools(server).map(|tool| tool.name().to_owned());
            (server.to_owned(), tools.collect())
        })
        .collect();
    let expected: [(&str, &[&str]); 11] = [
        ("gobby-tasks", &["get_task", "list_tasks"]),
        ("gobby-tasks", &["get_session_tasks", "get_task_sessions"]),
        ("gobby-tasks", &["search_tasks"]),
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
        ("gobby-hub", &["list_cross_project_tasks"]),
        ("gobby-hub", &["list_cross_project_sessions"]),
        (
            "gobby-sessions",
            &[
                "get_session",
                "get_current_session",
                "list_sessions",
                "session_stats",
                "get_usage_breakdown",
                "get_session_commits",
                "query_readonly",
            ],
        ),
    ];
    let expected = expected.map(|(server, tools)| {
        let tools = tools.iter().map(|tool| (*tool).to_owned());
        (server.to_owned(), tools.collect::<Vec<_>>())
    });
    assert_eq!(fragments, expected);

    let registry = production_registry(&deps).expect("registry");
    // Python declares the hub's task listing before its session listing (hub.py).
    let hub: Vec<&str> = registry
        .tools("gobby-hub")
        .map(|tool| tool.name())
        .collect();
    assert_eq!(
        hub,
        ["list_cross_project_tasks", "list_cross_project_sessions"]
    );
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
