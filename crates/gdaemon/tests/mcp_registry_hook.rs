//! The production registry hook: the one ordered place native tool families join the
//! gateway registry (GW-2 ruling 9e9ce3a3).

use std::sync::Arc;
use std::time::Duration;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_families, production_registry};
use gobby_daemon::mcp::routing::{Backend, BackendTable};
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
fn the_production_hook_contributes_the_sessions_reads_and_keeps_every_tool_on_proxy() {
    let deps = ServeDeps { pool: lazy_pool() };
    assert_eq!(production_families(&deps).len(), 2);
    let registry = production_registry(&deps).expect("registry");
    let contributed: Vec<(&str, Vec<&str>)> = registry
        .servers()
        .map(|(server, _)| {
            let tools = registry.tools(server).map(|tool| tool.name()).collect();
            (server, tools)
        })
        .collect();
    assert_eq!(
        contributed,
        [
            ("gobby-hub", vec!["list_cross_project_sessions"]),
            (
                "gobby-sessions",
                vec![
                    "get_session",
                    "get_current_session",
                    "list_sessions",
                    "session_stats",
                    "get_usage_breakdown",
                    "get_session_commits",
                    "query_readonly",
                ]
            ),
        ]
    );
    let table = BackendTable::compiled_default(&registry);
    assert_eq!(table.entries().count(), 8);
    assert!(
        table
            .entries()
            .all(|(_, backend)| backend == Backend::Proxy)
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
