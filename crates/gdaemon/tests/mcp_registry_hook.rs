//! The production registry hook: the one ordered place native tool families join the
//! gateway registry (GW-2 ruling 9e9ce3a3).

use std::sync::Arc;
use std::time::Duration;

use gobby_core::family::{ConfigEpoch, Extensions};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_families, production_registry};
use gobby_daemon::mcp::routing::BackendTable;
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
fn the_production_hook_contributes_nothing_yet_and_compiles_the_current_table() {
    let mut services = Extensions::new();
    let mut deps = ServeDeps {
        pool: lazy_pool(),
        services: &mut services,
    };
    assert!(production_families(&mut deps).is_empty());
    let registry = production_registry(&mut deps).expect("registry");
    assert_eq!(registry.servers().count(), 0);
    let empty = ToolRegistry::new(Vec::new()).expect("empty registry");
    let hooked: Vec<_> = BackendTable::compiled_default(&registry)
        .entries()
        .map(|(key, backend)| (key.clone(), backend))
        .collect();
    let current: Vec<_> = BackendTable::compiled_default(&empty)
        .entries()
        .map(|(key, backend)| (key.clone(), backend))
        .collect();
    assert_eq!(hooked, current);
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
