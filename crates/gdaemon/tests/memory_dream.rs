use std::{collections::BTreeMap, sync::Arc};

use axum::{
    body::Body,
    http::{Method, StatusCode},
};
use gobby_core::{
    bootstrap::RouteBackend,
    mcp::{ToolCaller, ToolContext, ToolRegistry},
};
use gobby_daemon::front_door::{
    FrontDoorState, auth::AuthState, health::BackendState, routes::RouteTable,
};
use gobby_daemon::mcp::in_process::memory::MemoryWriteFamily;
use gobby_memory::{MEMORY, MemoryFamily};
use serde_json::json;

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

#[tokio::test]
async fn dream_routes_use_the_dormant_memory_family() {
    let auth = AuthState::new("fixture-boot-secret".into(), None, Default::default()).unwrap();
    let state = FrontDoorState::new(
        super::common::refused_addr().await,
        BackendState::Down,
        Arc::new(auth),
    );
    let default_table = RouteTable::new(&[&MEMORY], &BTreeMap::new(), &state);
    let native = BTreeMap::from([("memory".to_string(), RouteBackend::Native)]);
    let native_table = RouteTable::new(&[&MEMORY], &native, &state);
    assert!(!default_table.native_path(&state, &Method::POST, "/memory/dream", false));
    assert!(native_table.native_path(&state, &Method::POST, "/memory/dream", false));
    assert!(!native_table.native_path(&state, &Method::POST, "/memory/dreaming", false));
    let request = axum::http::Request::post("/memory/dream")
        .body(Body::from("malformed request body"))
        .expect("build unauthenticated trigger request");
    let response = native_table.dispatch(&state, request).await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}
