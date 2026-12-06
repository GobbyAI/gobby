use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{Response, StatusCode};
use axum::routing::get;
use gobby_core::bootstrap::{RouteBackend, parse_hub_database_bootstrap};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::state::NodeServices;
use tokio::net::TcpListener;

struct TestKey;

impl KeyResolver for TestKey {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async {
            Ok(Some(KeyIdentity {
                user_id: "test-user".into(),
                machine_id: "test-machine".into(),
                key_id: "test-key".into(),
            }))
        })
    }
}

#[tokio::test]
async fn registered_cron_defaults_to_proxy_and_native_reuses_admission() -> Result<()> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let backend = listener.local_addr()?;
    let app = Router::new().route("/api/cron/jobs", get(|| async { "recorded backend" }));
    let backend_task = tokio::spawn(async move { axum::serve(listener, app).await });
    let auth = Arc::new(AuthState::new(
        "test-secret".into(),
        Some(Arc::new(TestKey)),
        Default::default(),
    )?);
    let state = FrontDoorState::new(backend, BackendState::Down, auth);
    let key = format!("Bearer {}", gobby_core::api_key_format::encode(&[7; 32]));
    for (routes, expected) in [
        (BTreeMap::new(), StatusCode::OK),
        (
            BTreeMap::from([("cron".into(), RouteBackend::Native)]),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
    ] {
        let door = FrontDoor::new(state.clone(), RouteTable::new(FAMILIES, &routes, &state));
        let request = Request::builder()
            .uri("/api/cron/jobs")
            .header("authorization", &key)
            .body(Body::empty())?;
        let response = door.handle(request, backend, false).await;
        assert_eq!(response.status(), expected);
        let body = to_bytes(response.into_body(), 4096).await?;
        if routes.is_empty() {
            assert_eq!(body, "recorded backend");
        } else {
            let result: serde_json::Value = serde_json::from_slice(&body)?;
            assert_eq!(result["message"], "Hub temporarily unavailable");
            let request = Request::builder()
                .uri("/api/cron/jobs")
                .body(Body::empty())?;
            let response = door.handle(request, backend, false).await;
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        }
    }
    backend_task.abort();
    Ok(())
}

#[tokio::test]
async fn node_relays_cron_range_to_hub() -> Result<()> {
    const PATH: &str = "/api/cron/runs/650b0000-0000-4000-8000-000000000001/output";
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let hub = listener.local_addr()?;
    let app = Router::new().route(
        PATH,
        get(|request: Request| async move {
            assert_eq!(request.headers()["range"], "bytes=1-2");
            Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header("accept-ranges", "bytes")
                .header("content-type", "application/octet-stream")
                .header("content-range", "bytes 1-2/4")
                .body(Body::from(&[0xff, 0x00][..]))
                .expect("static range response")
        }),
    );
    let hub_task = tokio::spawn(async move { axum::serve(listener, app).await });
    let bootstrap = parse_hub_database_bootstrap(&format!(
        "datastore_mode: remote\nhub_daemon_url: http://{hub}\napi_key: synthetic-key\n"
    ))?
    .context("fixture bootstrap")?;
    let home = tempfile::tempdir()?;
    let path = home.path().join("bootstrap.yaml");
    let (node, _claim) =
        NodeServices::prepare(&bootstrap, &path, home.path())?.context("isolated node owner")?;
    let door = FrontDoor::node(node, false);
    let request = Request::builder()
        .uri(PATH)
        .header("range", "bytes=1-2")
        .body(Body::empty())?;
    let response = door.handle(request, hub, false).await;
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.headers()["accept-ranges"], "bytes");
    assert_eq!(
        response.headers()["content-type"],
        "application/octet-stream"
    );
    assert_eq!(response.headers()["content-range"], "bytes 1-2/4");
    assert_eq!(
        to_bytes(response.into_body(), 2).await?.as_ref(),
        &[0xff, 0x00]
    );
    hub_task.abort();
    Ok(())
}
