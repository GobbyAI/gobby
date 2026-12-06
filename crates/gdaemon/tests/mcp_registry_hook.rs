//! The production registry hook: the one ordered place native tool families join the
//! gateway registry (GW-2 ruling 9e9ce3a3).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::family::{ConfigEpoch, Extensions};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_families, production_registry};
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::mcp_runtime::ContextHandles;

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
fn the_production_hook_contributes_the_task_reads_and_writes_on_proxy() {
    let mut services = Extensions::new();
    let mut deps = ServeDeps {
        pool: lazy_pool(),
        services: &mut services,
    };
    let fragments: Vec<(String, Vec<String>)> = production_families(&mut deps)
        .into_iter()
        .map(|family| {
            let alone = ToolRegistry::new(vec![family]).expect("one fragment");
            let (server, _) = alone.servers().next().expect("its server");
            let tools = alone.tools(server).map(|tool| tool.name().to_owned());
            (server.to_owned(), tools.collect())
        })
        .collect();
    let expected: [(&str, &[&str]); 12] = [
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
        ("gobby-hub", &["list_cross_project_tasks"]),
    ];
    let expected = expected.map(|(server, tools)| {
        let tools = tools.iter().map(|tool| (*tool).to_owned());
        (server.to_owned(), tools.collect::<Vec<_>>())
    });
    assert_eq!(fragments, expected);

    let registry = production_registry(&mut deps).expect("registry");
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
    let mut deps = ServeDeps {
        pool: lazy_pool(),
        services: &mut services,
    };
    let family = contribute(&mut deps);
    let context = ContextHandles::new(None, ConfigEpoch::unpublished()).context(services);
    let route_service = context.extension::<RouteService>().expect("route service");
    assert!(Arc::ptr_eq(&family.0, &route_service.0));
    let registry = ToolRegistry::new(vec![Box::new(family)]).expect("registry");
    assert!(registry.tool("fixture-service", "read").is_some());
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
