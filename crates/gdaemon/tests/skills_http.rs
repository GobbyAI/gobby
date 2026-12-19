//! Selection through the real front door, with a loopback worker as the Proxy oracle.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, Response, StatusCode};
use gobby_core::bootstrap::RouteBackend;
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use tokio::net::TcpListener;

const PROXY_MARKER: &str = "x-skills-fixture-worker";

mod global_scope;
mod hub_reads;
mod install_import;
mod replay;
mod restore_defaults;
mod update_presence;

struct FixtureKey;

impl KeyResolver for FixtureKey {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async {
            Ok(Some(KeyIdentity {
                user_id: "fixture-user".into(),
                machine_id: "fixture-machine".into(),
                key_id: "fixture-key".into(),
            }))
        })
    }
}

async fn dispatch(method: Method, uri: &str, select_native: bool) -> Result<Response<Body>> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let backend = listener.local_addr()?;
    let worker = Router::new().fallback(|| async { ([(PROXY_MARKER, "proxy")], StatusCode::OK) });
    let auth = Arc::new(AuthState::new(
        "fixture-machine-credential".into(),
        Some(Arc::new(FixtureKey)),
        Default::default(),
    )?);
    let state = FrontDoorState::new(backend, BackendState::Down, auth);
    let overrides = if select_native {
        BTreeMap::from([("skills".into(), RouteBackend::Native)])
    } else {
        BTreeMap::new()
    };
    let door = FrontDoor::new(state.clone(), RouteTable::new(FAMILIES, &overrides, &state));
    let key = gobby_core::api_key_format::encode(&[7; 32]);
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "127.0.0.1")
        .header("authorization", format!("Bearer {key}"))
        .body(Body::empty())?;
    tokio::select! {
        response = tokio::time::timeout(Duration::from_secs(10), door.handle(request, backend, false)) => {
            response.with_context(|| format!("Skills front door timed out for {uri}"))
        }
        result = axum::serve(listener, worker) => {
            result.context("Skills fixture worker failed")?;
            bail!("Skills fixture worker stopped before answering {uri}");
        }
    }
}

async fn selected_backend(method: Method, uri: &str) -> Result<RouteBackend> {
    let baseline = dispatch(method.clone(), uri, false).await?;
    assert_eq!(baseline.status(), StatusCode::OK, "{method} {uri}");
    assert_eq!(
        baseline
            .headers()
            .get(PROXY_MARKER)
            .and_then(|value| value.to_str().ok()),
        Some("proxy"),
        "{method} {uri} must reach the Python worker by default"
    );

    let selected = dispatch(method, uri, true).await?;
    Ok(if selected.headers().contains_key(PROXY_MARKER) {
        RouteBackend::Proxy
    } else {
        RouteBackend::Native
    })
}

#[tokio::test]
async fn skills_http_list() -> Result<()> {
    assert_eq!(
        selected_backend(Method::GET, "/api/skills").await?,
        RouteBackend::Native
    );
    Ok(())
}

#[tokio::test]
async fn skills_http_search() -> Result<()> {
    assert_eq!(
        selected_backend(Method::GET, "/api/skills/search?q=fixture").await?,
        RouteBackend::Native
    );
    Ok(())
}

#[tokio::test]
async fn skills_http_stats() -> Result<()> {
    assert_eq!(
        selected_backend(Method::GET, "/api/skills/stats").await?,
        RouteBackend::Native
    );
    Ok(())
}

#[tokio::test]
async fn skills_http_create() -> Result<()> {
    assert_eq!(
        selected_backend(Method::POST, "/api/skills").await?,
        RouteBackend::Native
    );
    Ok(())
}

#[tokio::test]
async fn skills_http_update() -> Result<()> {
    assert_eq!(
        selected_backend(
            Method::PUT,
            "/api/skills/42000000-0000-4000-8000-000000000001",
        )
        .await?,
        RouteBackend::Native
    );
    Ok(())
}

#[tokio::test]
async fn skills_http_delete() -> Result<()> {
    assert_eq!(
        selected_backend(
            Method::DELETE,
            "/api/skills/42000000-0000-4000-8000-000000000001",
        )
        .await?,
        RouteBackend::Native
    );
    Ok(())
}

#[tokio::test]
async fn skills_http_move_to_project() -> Result<()> {
    assert_eq!(
        selected_backend(
            Method::POST,
            "/api/skills/42000000-0000-4000-8000-000000000001/move-to-project",
        )
        .await?,
        RouteBackend::Native
    );
    Ok(())
}

#[tokio::test]
async fn skills_http_move_to_installed() -> Result<()> {
    assert_eq!(
        selected_backend(
            Method::POST,
            "/api/skills/42000000-0000-4000-8000-000000000001/move-to-installed",
        )
        .await?,
        RouteBackend::Native
    );
    Ok(())
}

#[tokio::test]
async fn skills_http_restore() -> Result<()> {
    assert_eq!(
        selected_backend(
            Method::POST,
            "/api/skills/42000000-0000-4000-8000-000000000001/restore",
        )
        .await?,
        RouteBackend::Native
    );
    Ok(())
}

#[tokio::test]
async fn skills_http_file_write() -> Result<()> {
    assert_eq!(
        selected_backend(
            Method::PUT,
            "/api/skills/42000000-0000-4000-8000-000000000001/files/references/guide.md",
        )
        .await?,
        RouteBackend::Native
    );
    Ok(())
}

#[tokio::test]
async fn skills_http_scan() -> Result<()> {
    assert_eq!(
        selected_backend(Method::POST, "/api/skills/scan").await?,
        RouteBackend::Native
    );
    Ok(())
}

#[tokio::test]
async fn skills_http_get() -> Result<()> {
    assert_eq!(
        selected_backend(
            Method::GET,
            "/api/skills/42000000-0000-4000-8000-000000000001",
        )
        .await?,
        RouteBackend::Native
    );
    Ok(())
}

#[tokio::test]
async fn skills_http_export() -> Result<()> {
    assert_eq!(
        selected_backend(
            Method::GET,
            "/api/skills/42000000-0000-4000-8000-000000000001/export",
        )
        .await?,
        RouteBackend::Native
    );
    Ok(())
}

#[tokio::test]
async fn skills_http_file_list() -> Result<()> {
    assert_eq!(
        selected_backend(
            Method::GET,
            "/api/skills/42000000-0000-4000-8000-000000000001/files",
        )
        .await?,
        RouteBackend::Native
    );
    Ok(())
}

#[tokio::test]
async fn skills_http_file_read() -> Result<()> {
    assert_eq!(
        selected_backend(
            Method::GET,
            "/api/skills/42000000-0000-4000-8000-000000000001/files/references/guide.md",
        )
        .await?,
        RouteBackend::Native
    );
    Ok(())
}

#[tokio::test]
async fn skills_http_unselected_rows_remain_proxy_with_native_override() -> Result<()> {
    for (method, uri) in [
        (Method::GET, "/api/skills/"),
        (Method::POST, "/api/skills/"),
        (Method::PATCH, "/api/skills"),
        (Method::GET, "/api/skills/unknown/deeper"),
        (Method::PUT, "/api/skills/stats"),
        (Method::DELETE, "/api/skills/hubs"),
        (Method::GET, "/api/skills/hubs"),
        (Method::GET, "/api/skills/hubs/search"),
        (Method::POST, "/api/skills/hubs/install"),
        (Method::POST, "/api/skills/import"),
        (Method::POST, "/api/skills/restore-defaults"),
    ] {
        let response = dispatch(method.clone(), uri, true).await?;
        assert_eq!(response.status(), StatusCode::OK, "{method} {uri}");
        assert_eq!(
            response
                .headers()
                .get(PROXY_MARKER)
                .and_then(|value| value.to_str().ok()),
            Some("proxy"),
            "{method} {uri} must reach the Python worker"
        );
    }
    Ok(())
}
