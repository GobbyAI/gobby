use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, request::Parts};
use gobby_core::admission::{Admission, Caller};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::mcp::ToolRegistry;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch,
};
use gobby_daemon::mcp::external::ExternalBackend;
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::routing::BackendTable;
use gobby_daemon::mcp_client::PoolConfig;
use serde_json::{Map, Value};
use tower_service::Service as _;

use super::{BRIDGE, READY, TIMEOUTS, json_body, published, state};

const OPERATIONS: &str = "mcp-operations";
const STATUS_PENDING: &str = include_str!("../../../../tests/contracts/v3/mux_status_pending.json");
const REFRESH_STDIO: &str = include_str!("../../../../tests/contracts/v3/mux_refresh_stdio.json");
const REFRESH_UNKNOWN: &str =
    include_str!("../../../../tests/contracts/v3/mux_refresh_unknown_server.json");
const FIXTURE_TIMEOUT: Duration = Duration::from_secs(5);

#[test]
fn operations_and_bridge_default_to_native_and_can_be_proxied_independently() -> Result<()> {
    let state = state(ConfigEpoch::unpublished())?;
    let default = RouteTable::new(FAMILIES, &BTreeMap::new(), &state);
    let bridge_proxied = RouteTable::new(
        FAMILIES,
        &BTreeMap::from([(BRIDGE.into(), RouteBackend::Proxy)]),
        &state,
    );
    let operations_proxied = RouteTable::new(
        FAMILIES,
        &BTreeMap::from([(OPERATIONS.into(), RouteBackend::Proxy)]),
        &state,
    );

    let status: Value = serde_json::from_str(STATUS_PENDING)?;
    let refresh: Value = serde_json::from_str(REFRESH_STDIO)?;
    for (method, path) in [
        (
            Method::GET,
            status["request"]["path"].as_str().context("status path")?,
        ),
        (
            Method::POST,
            refresh["request"]["path"]
                .as_str()
                .context("refresh path")?,
        ),
    ] {
        assert_eq!(
            default.claim_owner(&method, path, false),
            Some(OPERATIONS),
            "{path}"
        );
        assert_eq!(
            bridge_proxied.claim_owner(&method, path, false),
            Some(OPERATIONS),
            "{path}"
        );
        assert_eq!(
            operations_proxied.claim_owner(&method, path, false),
            None,
            "{path}"
        );
    }
    for (method, path) in [(Method::GET, TIMEOUTS), (Method::POST, READY)] {
        assert_eq!(
            operations_proxied.claim_owner(&method, path, false),
            Some(BRIDGE)
        );
        assert_eq!(bridge_proxied.claim_owner(&method, path, false), None);
    }
    Ok(())
}

struct RefuseToolDispatch;

impl PreDispatch for RefuseToolDispatch {
    fn deadline(&self) -> Duration {
        FIXTURE_TIMEOUT
    }

    fn before<'a>(
        &'a self,
        _context: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async { Err(PolicyError::Refused) })
    }
}

struct NoCallers;

impl CallerSessions for NoCallers {
    fn resolve<'a>(
        &'a self,
        _inbound: &'a Parts,
        _reference: &'a str,
        _project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async { None })
    }
}

#[tokio::test]
async fn refresh_of_an_unknown_server_matches_the_recording() -> Result<()> {
    let database = tokio::task::spawn_blocking(crate::fixture_database::ready_database)
        .await?
        .context("MCP operations require an isolated hub")?;
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 4,
            application_name: "gobby-gdaemon-mcp-operations-test".into(),
            acquire_timeout: FIXTURE_TIMEOUT,
        },
    )?);
    let _owner = crate::ag4_checkouts_fence::arm(&database, &pool).await?;
    let home = tempfile::tempdir()?;
    let external = Arc::new(ExternalBackend::new(
        Arc::clone(&pool),
        home.path(),
        PoolConfig::default(),
        Arc::new(RefuseToolDispatch),
    ));
    let epoch = published(Map::new());
    let mut state = state(epoch.clone())?;
    let (config_publisher, config) = config_channel(epoch);
    let mut extensions = Extensions::new();
    extensions.insert_shared(external.clone());
    let registry = ToolRegistry::new(Vec::new())?;
    let table = BackendTable::compiled_default(&registry);
    extensions.insert(NativeTools::new(registry, table, Arc::new(NoCallers)));
    state.context = Arc::new(FamilyContext::new(ContextParts {
        publisher: state.context.publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home: home.path().to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    }));

    let fixture: Value = serde_json::from_str(REFRESH_UNKNOWN)?;
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(
            fixture["request"]["path"]
                .as_str()
                .context("refresh path")?,
        )
        .header("content-type", "application/json")
        .body(Body::from(serde_json::to_vec(&fixture["request"]["body"])?))?;
    request
        .extensions_mut()
        .insert(Admission::Admitted(Caller::BreakGlass));
    let mut router = FAMILIES
        .iter()
        .find(|family| family.name() == OPERATIONS)
        .map_or_else(Router::new, |family| family.router().with_state(state));
    let response = router.call(request).await?;
    assert_eq!(
        u64::from(response.status().as_u16()),
        fixture["response"]["status"].as_u64().context("status")?
    );
    assert_eq!(json_body(response).await?, fixture["response"]["body"]);
    assert!(external.status().is_empty());
    Ok(())
}
