//! The production registry hook: the one ordered place native tool families join the
//! gateway registry (GW-2 ruling 9e9ce3a3).

use std::sync::Arc;
use std::time::Duration;

use axum::http::request::Parts;
use gobby_core::family::{ConfigEpoch, Extensions};
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::mcp::dispatch::CallContext;
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::registry_hook::{
    NativeToolsSlot, ServeDeps, fill_native_tools, production_families, production_registry,
};
use gobby_daemon::mcp::routing::{Backend, BackendTable};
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

#[cfg(unix)]
#[test]
fn the_production_hook_contributes_the_sessions_then_terminal_tools_all_on_proxy() {
    let mut services = Extensions::new();
    let mut deps = serve_deps(&mut services);
    assert_eq!(production_families(&mut deps).len(), 2);
    let registry = production_registry(&mut deps).expect("registry");
    let terminal_tools = [
        "capture_output",
        "send_keys",
        "send_wake",
        "terminate_terminal",
    ];
    let mut expected = SESSIONS_TOOLS.to_vec();
    expected.extend(terminal_tools);
    assert_eq!(
        contributed(&registry),
        [("gobby-sessions", SESSIONS_DESCRIPTION, expected)]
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
    assert_eq!(
        table.entries().count(),
        SESSIONS_TOOLS.len() + terminal_tools.len()
    );
    assert!(
        table
            .entries()
            .all(|(_, backend)| backend == Backend::Proxy)
    );
}

#[cfg(not(unix))]
#[test]
fn the_production_hook_contributes_only_the_sessions_tools_off_unix() {
    let mut services = Extensions::new();
    let mut deps = serve_deps(&mut services);
    assert_eq!(production_families(&mut deps).len(), 1);
    let registry = production_registry(&mut deps).expect("registry");
    assert_eq!(
        contributed(&registry),
        [(
            "gobby-sessions",
            SESSIONS_DESCRIPTION,
            SESSIONS_TOOLS.to_vec()
        )]
    );
    let table = BackendTable::compiled_default(&registry);
    assert_eq!(table.entries().count(), SESSIONS_TOOLS.len());
    assert!(
        table
            .entries()
            .all(|(_, backend)| backend == Backend::Proxy)
    );
}

/// The canonical Python Sessions server description.
const SESSIONS_DESCRIPTION: &str =
    "Session management and message querying - CRUD, retrieval, search";

/// The Sessions family's tools, in discovery order.
const SESSIONS_TOOLS: [&str; 11] = [
    "get_session",
    "get_current_session",
    "register_session",
    "set_status_line",
    "hold_session_claims",
    "release_session_claims_hold",
    "feedback",
    "get_handoff",
    "set_handoff",
    "release_composer",
    "mark_loop_complete",
];

/// Every listed server, its description, and its tools in discovery order.
fn contributed(registry: &ToolRegistry) -> Vec<(&str, &str, Vec<&str>)> {
    registry
        .servers()
        .map(|(server, description)| {
            let tools = registry.tools(server).map(|tool| tool.name()).collect();
            (server, description, tools)
        })
        .collect()
}

fn serve_deps(services: &mut Extensions) -> ServeDeps<'_> {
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
