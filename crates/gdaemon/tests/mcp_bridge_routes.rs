//! Replay the bridge's independent HTTP contracts with no worker or hub.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use gobby_core::admission::{Admission, Caller};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{ConfigEpoch, ContextParts, FamilyContext, config_channel};
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use serde_json::{Map, Value, json};
use tower_service::Service;

mod admission;
mod operations;

const BRIDGE: &str = "mcp-bridge";
const TIMEOUTS: &str = "/api/mcp/bridge/tool-timeouts";
const READY: &str = "/api/mcp/bridge/ready";
const EMPTY_TIMEOUTS: &str =
    include_str!("../../../tests/contracts/v3/mux_bridge_tool_timeouts.json");
const NO_SESSION: &str =
    include_str!("../../../tests/contracts/v3/mux_bridge_ready_no_session.json");

fn state(epoch: ConfigEpoch) -> Result<FrontDoorState> {
    let auth = Arc::new(AuthState::new(
        "unserved-bridge-fixture".into(),
        None,
        Default::default(),
    )?);
    state_with(epoch, auth, None)
}

fn state_with(
    epoch: ConfigEpoch,
    auth: Arc<AuthState>,
    serve_pool: Option<Arc<gobby_core::postgres_pool::Pool>>,
) -> Result<FrontDoorState> {
    let mut state = FrontDoorState::new("127.0.0.1:0".parse()?, BackendState::Down, auth);
    let (config_publisher, config) = config_channel(epoch);
    state.context = Arc::new(FamilyContext::new(ContextParts {
        publisher: state.context.publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool,
        config,
        home: Default::default(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: Default::default(),
    }));
    Ok(state)
}

fn published(active_values: Map<String, Value>) -> ConfigEpoch {
    ConfigEpoch {
        revision: 1,
        active_values: Arc::new(active_values),
    }
}

async fn admitted_bridge(
    epoch: ConfigEpoch,
    method: Method,
    path: &str,
    body: Body,
) -> Result<axum::response::Response> {
    let state = state(epoch)?;
    let mut router = FAMILIES
        .iter()
        .find(|family| family.name() == BRIDGE)
        .map_or_else(Router::new, |family| {
            family.router().with_state(state.clone())
        });
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(body)?;
    request
        .extensions_mut()
        .insert(Admission::Admitted(Caller::BreakGlass));
    Ok(router.call(request).await?)
}

async fn json_body(response: axum::response::Response) -> Result<Value> {
    let bytes = to_bytes(response.into_body(), 4096).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[test]
fn bridge_routes_are_selectable_and_default_to_proxy() -> Result<()> {
    let state = state(ConfigEpoch::unpublished())?;
    let default = RouteTable::new(FAMILIES, &BTreeMap::new(), &state);
    let selected = RouteTable::new(
        FAMILIES,
        &BTreeMap::from([(BRIDGE.into(), RouteBackend::Native)]),
        &state,
    );
    for (method, path) in [(Method::GET, TIMEOUTS), (Method::POST, READY)] {
        assert_eq!(default.claim_owner(&method, path, false), None);
        assert_eq!(selected.claim_owner(&method, path, false), Some(BRIDGE));
    }
    Ok(())
}

#[tokio::test]
async fn bridge_tool_timeouts_match_the_empty_recording() -> Result<()> {
    let recorded: Value = serde_json::from_str(EMPTY_TIMEOUTS)?;
    let response = admitted_bridge(
        published(Map::new()),
        Method::GET,
        recorded["request"]["path"]
            .as_str()
            .context("recorded path")?,
        Body::empty(),
    )
    .await?;
    assert_eq!(
        u64::from(response.status().as_u16()),
        recorded["response"]["status"]
            .as_u64()
            .context("recorded status")?
    );
    assert_eq!(json_body(response).await?, recorded["response"]["body"]);
    Ok(())
}

#[tokio::test]
async fn bridge_tool_timeouts_disclose_only_the_active_map() -> Result<()> {
    let epoch = published(Map::from_iter([
        (
            "mcp_client_proxy.tool_timeouts.sample_tool".into(),
            json!(1.25),
        ),
        ("mcp_client_proxy.tool_timeout".into(), json!(30.0)),
    ]));
    let response = admitted_bridge(epoch, Method::GET, TIMEOUTS, Body::empty()).await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        json_body(response).await?,
        json!({"success": true, "tool_timeouts": {"sample_tool": 1.25}})
    );
    Ok(())
}

#[tokio::test]
async fn bridge_tool_timeouts_report_unavailable_configuration() -> Result<()> {
    let response = admitted_bridge(
        ConfigEpoch::unpublished(),
        Method::GET,
        TIMEOUTS,
        Body::empty(),
    )
    .await?;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        json_body(response).await?,
        json!({"detail": "Daemon configuration unavailable"})
    );
    Ok(())
}

#[tokio::test]
async fn bridge_ready_without_operator_session_matches_the_recording() -> Result<()> {
    let recorded: Value = serde_json::from_str(NO_SESSION)?;
    let response = admitted_bridge(
        ConfigEpoch::unpublished(),
        Method::POST,
        recorded["request"]["path"]
            .as_str()
            .context("recorded path")?,
        Body::from(serde_json::to_vec(&recorded["request"]["body"])?),
    )
    .await?;
    assert_eq!(
        u64::from(response.status().as_u16()),
        recorded["response"]["status"]
            .as_u64()
            .context("recorded status")?
    );
    assert_eq!(json_body(response).await?, recorded["response"]["body"]);
    Ok(())
}
