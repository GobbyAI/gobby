use std::{collections::BTreeMap, sync::Arc};

use axum::{
    body::Body,
    http::{Method, StatusCode},
};
use gobby_core::bootstrap::RouteBackend;
use gobby_daemon::front_door::{
    FrontDoorState, auth::AuthState, health::BackendState, routes::RouteTable,
};
use gobby_memory::MEMORY;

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
