//! The production registry hook: the one ordered place native tool families join the
//! gateway registry (GW-2 ruling 9e9ce3a3).

use std::sync::Arc;
use std::time::Duration;

use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_families, production_registry};
use gobby_daemon::mcp::routing::BackendTable;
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

#[cfg(unix)]
#[test]
fn the_production_hook_registers_terminal_tools_without_activating_them() {
    let deps = ServeDeps {
        pool: lazy_pool(),
        worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
            tokio::sync::watch::channel(None).1,
        ),
    };
    assert_eq!(production_families(&deps).len(), 1);
    let registry = production_registry(&deps).expect("registry");
    let terminal_tools = [
        "capture_output",
        "send_keys",
        "send_wake",
        "terminate_terminal",
    ];
    assert!(
        registry
            .tools("gobby-sessions")
            .map(|tool| tool.name())
            .eq(terminal_tools)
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
    for tool in terminal_tools {
        assert_eq!(
            table.backend("gobby-sessions", tool),
            gobby_daemon::mcp::routing::Backend::Proxy,
        );
    }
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
