use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Result;
use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use gobby_core::bootstrap::RouteBackend;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::{BackendState, SERVED_BY_HEADER};
use gobby_daemon::front_door::registry::{FAMILIES, activation_plan};
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use http_body_util::BodyExt;
use tokio::net::TcpListener;

#[tokio::test]
async fn dormant_defaults_proxy_without_native_effects() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let backend = Router::new().route(
        "/api/skills",
        axum::routing::get(|| async { "fixture Python Skills response" }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, backend).await });
    let auth = Arc::new(AuthState::new(
        "fixture-skills".into(),
        None,
        Default::default(),
    )?);
    let state = FrontDoorState::new(address, BackendState::Down, auth);
    let overrides = BTreeMap::new();
    let table = RouteTable::new(FAMILIES, &overrides, &state);
    let native_path = table.native_path(&state, &Method::GET, "/api/skills", false);
    let door = FrontDoor::new(state, table);
    let request = Request::get("/api/skills")
        .header("host", "127.0.0.1")
        .body(Body::empty())?;
    let response = door
        .handle(request, SocketAddr::from(([127, 0, 0, 1], 49152)), false)
        .await;
    let (parts, body) = response.into_parts();
    let body = body.collect().await;
    server.abort();
    let _ = server.await;

    assert_eq!(parts.status, StatusCode::OK);
    assert!(!native_path);
    assert!(!parts.headers.contains_key(SERVED_BY_HEADER));
    assert_eq!(body?.to_bytes().as_ref(), b"fixture Python Skills response");
    let plan = activation_plan(FAMILIES, &overrides);
    let skills: Vec<_> = plan
        .iter()
        .filter(|entry| entry.family.name() == "skills")
        .map(|entry| entry.backend)
        .collect();
    assert_eq!(
        skills,
        [RouteBackend::Proxy],
        "register one dormant Skills family"
    );
    Ok(())
}
