use std::{collections::BTreeMap, sync::Arc, time::Duration};

use axum::{
    body::Body,
    http::{Method, StatusCode},
};
use gobby_core::{
    bootstrap::RouteBackend,
    family::FamilyContext,
    mcp::{ToolCaller, ToolContext, ToolRegistry},
    postgres_pool::{Pool, PoolSettings},
    route_family::RouteFamily,
};
use gobby_daemon::front_door::{
    FrontDoorState, auth::AuthState, health::BackendState, routes::RouteTable,
};
use gobby_daemon::mcp::in_process::memory::MemoryWriteFamily;
use gobby_memory::{
    MEMORY, MemoryFamily,
    dream::{DreamPlanner, DreamPlannerRequest, DreamServiceConfig, MemoryDreamService},
};
use serde_json::{Value, json};

pub(crate) struct IdlePlanner;

impl DreamPlanner for IdlePlanner {
    async fn generate(&self, _request: DreamPlannerRequest) -> Result<Value, String> {
        Err("the route fixture plans nothing".into())
    }
}

/// A dream service to bind where a test needs the routes claimed and runs no dream.
pub(crate) fn idle_service(pool: Arc<Pool>) -> Arc<MemoryDreamService<IdlePlanner>> {
    Arc::new(MemoryDreamService::new(
        pool,
        IdlePlanner,
        DreamServiceConfig::default(),
    ))
}

#[tokio::test]
async fn dream_mcp_selectors_are_dormant_and_classified() {
    let family = Arc::new(MemoryFamily::record_fixture());
    let default = ToolRegistry::new(vec![Box::new(MemoryWriteFamily::new(Arc::clone(&family)))])
        .expect("register existing memory writes");
    let native = ToolRegistry::new(vec![Box::new(
        MemoryWriteFamily::new(family).with_dream_tools(),
    )])
    .expect("register dormant dream tools alongside memory writes");
    let server = MemoryWriteFamily::SERVER;
    let context = ToolContext {
        caller: Some(ToolCaller::ApiKey {
            user_id: "fixture-user".into(),
        }),
        ..ToolContext::default()
    };
    for (tool, read_only) in [
        ("memory_dream", false),
        ("memory_dream_status", true),
        ("memory_dream_decisions", true),
        ("memory_dream_revert", false),
    ] {
        assert!(
            default.tool(server, tool).is_none(),
            "{tool} must stay dormant"
        );
        let registered = native
            .tool(server, tool)
            .unwrap_or_else(|| panic!("missing dormant selector {tool}"));
        assert_eq!(
            registered.read_only(),
            read_only,
            "{tool} shadow eligibility"
        );
        let args = if tool == "memory_dream" {
            json!({})
        } else {
            json!({"run_id": "00000000-0000-0000-0000-000000000001"})
        };
        let body = native
            .call(server, tool, context.clone(), args)
            .await
            .expect("dispatch unbound selector");
        assert_eq!(
            body,
            json!({"success": false, "error": "memory dream coordinator is unavailable"})
        );
    }
    assert!(native.tool(server, "create_memory").is_some());
}

/// Selecting memory Native claims no dream route until a dream service is bound to it.
#[tokio::test]
async fn dream_routes_use_the_dormant_memory_family() {
    let auth = AuthState::new("fixture-boot-secret".into(), None, Default::default()).unwrap();
    let state = FrontDoorState::new(
        super::common::refused_addr().await,
        BackendState::Down,
        Arc::new(auth),
    );
    let proxy = BTreeMap::from([("memory".to_string(), RouteBackend::Proxy)]);
    let proxy_table = RouteTable::new(&[&MEMORY], &proxy, &state);
    let native = BTreeMap::from([("memory".to_string(), RouteBackend::Native)]);
    let unbound_table = RouteTable::new(&[&MEMORY], &native, &state);
    assert!(!proxy_table.native_path(&state, &Method::POST, "/memory/dream", false));
    let trigger = || {
        axum::http::Request::post("/memory/dream")
            .body(Body::from("malformed request body"))
            .expect("build unauthenticated trigger request")
    };
    let forwarded = unbound_table.dispatch(&state, trigger()).await;
    assert_eq!(
        forwarded.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "an unbound trigger goes to Python, which is down here"
    );

    let bound: &'static MemoryFamily = Box::leak(Box::new(MemoryFamily::record_fixture()));
    RouteFamily::<FrontDoorState>::start(bound, &FamilyContext::unconfigured())
        .await
        .expect("start the memory fixture");
    let pool = Pool::build(
        "postgresql://127.0.0.1:1/dream_route_fixture",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-memory-dream-route-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )
    .expect("build a pool that never connects");
    assert!(bound.bind_dream_http(idle_service(Arc::new(pool))));
    let native_table = RouteTable::new(&[bound], &native, &state);
    assert!(native_table.native_path(&state, &Method::POST, "/memory/dream", false));
    assert!(!native_table.native_path(&state, &Method::POST, "/memory/dreaming", false));
    let response = native_table.dispatch(&state, trigger()).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}
