//! Source-control ownership and admission at the front-door boundary.

use super::common;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::fixture_database::ready_database;

use anyhow::{Result, anyhow};
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, Response, StatusCode, header};
use gobby_core::admission::{
    ADMISSION_UNAVAILABLE, Admission, AgentClaims, BrowserScope, Caller, ObjectScope,
};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions as ContextExtensions, FamilyContext,
    config_channel,
};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{BoxFut, Credential, Gate, PathMatch, RouteClaim, RouteFamily};
use gobby_core::write_fence::WriteFence;
use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::browser_testing::{ObservedPeer, Step, step};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::proxy::client_for;
use gobby_daemon::front_door::registry::FAMILIES;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::startup::StartForm;
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_source::SourceControlFamily;
use tokio::net::TcpListener;
use tokio::sync::mpsc::{self, Receiver, Sender};

const FAMILY: &str = "source_control";

#[path = "src_admission/merge_operator.rs"]
mod merge_operator;

const STATUS: &str = "/api/source-control/status";
const BRANCHES: &str = "/api/source-control/branches";
const COMMITS: &str = "/api/source-control/branches/topic/fixture/commits";
const DIFF: &str = "/api/source-control/diff";
const CHECKOUT: &str = "/api/source-control/branches/checkout";
const PROJECT: &str = "21000000-0000-4000-8000-000000000001";
const IDENTITY: &str = "21000000-0000-4000-8000-000000000002";
const NOW: i64 = 1_700_000_000;
const PEER: SocketAddr = SocketAddr::V4(std::net::SocketAddrV4::new(
    std::net::Ipv4Addr::LOCALHOST,
    4000,
));
const MARKER: &str = "x-src-fixture";
const REQUEST_BODY: &str = r#"{"branch_name":"fixture"}"#;
const BACKEND_BODY: &str = "isolated source-control backend";
const ROUTES: [(Method, &str); 5] = [
    (Method::GET, STATUS),
    (Method::GET, BRANCHES),
    (Method::GET, COMMITS),
    (Method::GET, DIFF),
    (Method::POST, CHECKOUT),
];

fn source_family() -> Result<&'static dyn RouteFamily<FrontDoorState>> {
    let family = FAMILIES
        .iter()
        .copied()
        .find(|family| family.name() == FAMILY);
    assert!(family.is_some(), "the front door must register {FAMILY}");
    family.ok_or_else(|| anyhow!("missing {FAMILY}"))
}

fn agent_claims() -> AgentClaims {
    agent_claims_for(PROJECT)
}

fn agent_claims_for(project: &str) -> AgentClaims {
    AgentClaims {
        kind: "agent_run".into(),
        session_id: IDENTITY.into(),
        project_id: project.into(),
        machine_id: IDENTITY.into(),
        agent_run_id: Some(IDENTITY.into()),
        managed_execution_id: None,
        iat: NOW,
        exp: NOW + 3600,
    }
}

fn unconfigured_state(addr: SocketAddr) -> Result<FrontDoorState> {
    let auth = AuthState::new("source-fixture-auth".into(), None, Default::default())?;
    Ok(FrontDoorState::new(
        addr,
        BackendState::Down,
        Arc::new(auth),
    ))
}

struct LiveFixture;

impl CapabilityLiveness for LiveFixture {
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }
}

struct FixtureKey(&'static str);

impl KeyResolver for FixtureKey {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            Ok(Some(KeyIdentity {
                user_id: self.0.into(),
                machine_id: IDENTITY.into(),
                key_id: IDENTITY.into(),
            }))
        })
    }
}

fn browser_state(addr: SocketAddr) -> Result<(FrontDoorState, String)> {
    browser_state_for(addr, PROJECT)
}

/// A front door whose class B cookie confines its caller to `project`.
fn browser_state_for(addr: SocketAddr, project: &str) -> Result<(FrontDoorState, String)> {
    browser_state_for_user(addr, project, IDENTITY)
}

fn browser_state_for_user(
    addr: SocketAddr,
    project: &str,
    user: &'static str,
) -> Result<(FrontDoorState, String)> {
    let registry = Arc::new(BrowserTestingRegistry::with_clock(Arc::new(|| NOW as f64)));
    let cookie = format!(
        "gobby_session={}",
        registry.mint(user, &agent_claims_for(project))
    );
    let auth = AuthState::new(
        "source-fixture-auth".into(),
        Some(Arc::new(FixtureKey(user))),
        Default::default(),
    )?;
    let state = FrontDoorState::new(addr, BackendState::Down, Arc::new(auth)).with_browser_testing(
        BrowserTestingOwner::Native,
        registry,
        Arc::new(LiveFixture),
    );
    Ok((state, cookie))
}

/// Observe dispatch while supplying the enabled claim seam before SRC has live services.
struct ObservedFamily {
    inner: &'static dyn RouteFamily<FrontDoorState>,
    claim_calls: AtomicUsize,
    confined_claims: AtomicUsize,
    router_claims: AtomicUsize,
}

impl ObservedFamily {
    fn new(inner: &'static dyn RouteFamily<FrontDoorState>) -> &'static Self {
        Box::leak(Box::new(Self {
            inner,
            claim_calls: AtomicUsize::new(0),
            confined_claims: AtomicUsize::new(0),
            router_claims: AtomicUsize::new(0),
        }))
    }
}

impl RouteFamily<FrontDoorState> for ObservedFamily {
    fn name(&self) -> &'static str {
        self.inner.name()
    }

    fn prefixes(&self) -> &'static [&'static str] {
        self.inner.prefixes()
    }

    fn router(&self) -> Router<FrontDoorState> {
        self.inner.router()
    }

    fn claims(&self, parts: &Parts) -> bool {
        let claimed = self.inner.claims(parts);
        if claimed {
            self.router_claims.fetch_add(1, Ordering::SeqCst);
        }
        claimed
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        self.inner.browser_scope()
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        self.inner.route_claims()
    }

    fn serve_claim<'a>(
        &'a self,
        state: &'a FrontDoorState,
        peer: SocketAddr,
        request: Request,
    ) -> BoxFut<'a, Result<Request, Response<Body>>> {
        self.claim_calls.fetch_add(1, Ordering::SeqCst);
        if matches!(
            request.extensions().get::<Admission>(),
            Some(Admission::Admitted(Caller::BrowserConfined(confinement)))
                if confinement.project_id == PROJECT
        ) {
            self.confined_claims.fetch_add(1, Ordering::SeqCst);
        }
        self.inner.serve_claim(state, peer, request)
    }
}

fn native_door(
    family: &'static dyn RouteFamily<FrontDoorState>,
    state: FrontDoorState,
) -> FrontDoor {
    let routes = BTreeMap::from([(FAMILY.into(), RouteBackend::Native)]);
    let table = RouteTable::new(&[family], &routes, &state);
    FrontDoor::new(state, table)
}

fn no_worker(mut state: FrontDoorState) -> FrontDoorState {
    state.client = client_for(StartForm::NoWorker);
    state
}

#[derive(Debug, Eq, PartialEq)]
struct Forwarded {
    method: Method,
    target: String,
    marker: HeaderValue,
    body: Bytes,
}

async fn record_backend(State(tx): State<Sender<Forwarded>>, request: Request) -> Response<Body> {
    let (parts, body) = request.into_parts();
    let recorded = Forwarded {
        method: parts.method,
        target: parts
            .uri
            .path_and_query()
            .expect("stub request target")
            .to_string(),
        marker: parts.headers[MARKER].clone(),
        body: to_bytes(body, 4096).await.expect("stub request body"),
    };
    tx.try_send(recorded).expect("stub receives one request");
    Response::builder()
        .status(StatusCode::ACCEPTED)
        .header(header::CONTENT_TYPE, "text/plain")
        .body(Body::from(BACKEND_BODY))
        .expect("stub response")
}

async fn stub_backend() -> Result<(SocketAddr, Receiver<Forwarded>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (tx, rx) = mpsc::channel(1);
    let router = Router::new().fallback(record_backend).with_state(tx);
    tokio::spawn(async move { axum::serve(listener, router).await });
    Ok((addr, rx))
}

fn browser_request(
    method: Method,
    target: &str,
    cookie: &str,
    body: &'static str,
) -> Result<Request> {
    Ok(Request::builder()
        .method(method)
        .uri(target)
        .header(header::HOST, "127.0.0.1")
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .header(MARKER, "forward unchanged")
        .body(Body::from(body))?)
}

async fn assert_backend_response(response: Response<Body>) -> Result<()> {
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(response.headers()[header::CONTENT_TYPE], "text/plain");
    assert_eq!(to_bytes(response.into_body(), 4096).await?, BACKEND_BODY);
    Ok(())
}

async fn assert_refusal(response: Response<Body>, status: StatusCode, code: &str) -> Result<()> {
    assert_eq!(response.status(), status);
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
    assert_eq!(body["code"], code);
    Ok(())
}

#[tokio::test]
async fn five_routes_match_python_admission_matrix() -> Result<()> {
    let family = source_family()?;
    assert!(family.prefixes().is_empty());
    assert_eq!(family.default_backend(), RouteBackend::Proxy);
    let claims = family.route_claims();
    assert_eq!(claims.len(), ROUTES.len() + 5);
    let scope = family
        .browser_scope()
        .ok_or_else(|| anyhow!("missing SRC browser scope"))?;
    let state = unconfigured_state(PEER)?;

    for (method, path) in ROUTES {
        let matching: Vec<_> = claims
            .iter()
            .filter(|row| row.matches(&method, path, false))
            .collect();
        assert_eq!(matching.len(), 1, "{method} {path}");
        let claim = matching[0];
        assert_eq!(claim.method.as_ref(), Some(&method), "{path}");
        assert_eq!(claim.gate, Gate::AfterRefusal, "{path}");
        assert_eq!(claim.credential, Credential::AfterAuthenticate, "{path}");
        let expected_path = if path == COMMITS {
            PathMatch::RawPrefix("/api/source-control/branches/")
        } else {
            PathMatch::Exact(path)
        };
        assert_eq!(claim.path, expected_path);
        assert_eq!(
            scope.object_scope(&method, path),
            Some(ObjectScope::ProjectSelector)
        );

        let missing = Request::builder()
            .method(method.clone())
            .uri(path)
            .body(Body::empty())?;
        let decision = family.serve_claim(&state, PEER, missing).await;
        assert!(
            decision.is_err(),
            "unclassified native request {method} {path}"
        );
        if let Err(response) = decision {
            assert_refusal(
                response,
                StatusCode::SERVICE_UNAVAILABLE,
                ADMISSION_UNAVAILABLE,
            )
            .await?;
        }

        for caller in [
            Caller::ApiKey {
                user_id: IDENTITY.into(),
                machine_id: IDENTITY.into(),
                key_id: IDENTITY.into(),
            },
            Caller::BreakGlass,
            Caller::Browser {
                user_id: IDENTITY.into(),
            },
        ] {
            let class = caller.class();
            let mut request = Request::builder()
                .method(method.clone())
                .uri(path)
                .body(Body::empty())?;
            request.extensions_mut().insert(Admission::Admitted(caller));
            assert!(
                family.serve_claim(&state, PEER, request).await.is_ok(),
                "{class:?} should pass through while SRC is unconfigured: {method} {path}",
            );
        }

        let mut agent = Request::builder()
            .method(method.clone())
            .uri(path)
            .body(Body::empty())?;
        agent
            .extensions_mut()
            .insert(Admission::Admitted(Caller::Agent(agent_claims())));
        let decision = family.serve_claim(&state, PEER, agent).await;
        assert!(
            decision.is_err(),
            "agent must be refused on {method} {path}"
        );
        if let Err(response) = decision {
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        }
    }
    Ok(())
}

async fn confined_stays_on_python(method: Method, path: &str) -> Result<String> {
    let family = ObservedFamily::new(source_family()?);
    let (addr, mut rx) = stub_backend().await?;
    let (state, cookie) = browser_state(addr)?;
    let target = format!("{path}?project_id={PROJECT}");
    let (request, body) = if method == Method::POST {
        // Test the claim with a verified admission. The real door refuses this method,
        // covered separately below. A harmless GET supplies the shared verifier's fact.
        let admitted_target = format!("{STATUS}?project_id={PROJECT}");
        let mut request = browser_request(Method::GET, &admitted_target, &cookie, "")?;
        request.extensions_mut().insert(ObservedPeer(PEER));
        let Step::Proceed(mut request) = step(&state, request).await else {
            return Err(anyhow!("the fixture GET did not receive browser admission"));
        };
        *request.method_mut() = method.clone();
        *request.uri_mut() = target.parse()?;
        *request.body_mut() = Body::from(REQUEST_BODY);
        (request, REQUEST_BODY)
    } else {
        (browser_request(method.clone(), &target, &cookie, "")?, "")
    };

    let door = native_door(family, state);
    let response = door.handle(request, PEER, false).await;
    assert_eq!(family.confined_claims.load(Ordering::SeqCst), 1);
    assert_eq!(family.router_claims.load(Ordering::SeqCst), 0);
    assert_backend_response(response).await?;
    let forwarded = rx.try_recv()?;
    assert_eq!(forwarded.method, method);
    assert_eq!(
        forwarded.marker,
        HeaderValue::from_static("forward unchanged")
    );
    assert_eq!(forwarded.body, Bytes::from_static(body.as_bytes()));
    assert!(
        rx.try_recv().is_err(),
        "backend must receive exactly one request"
    );
    Ok(forwarded.target)
}

#[tokio::test]
async fn confined_status_stays_on_python() -> Result<()> {
    let target = confined_stays_on_python(Method::GET, STATUS).await?;
    assert_eq!(target, format!("{STATUS}?project_id={PROJECT}"));
    Ok(())
}

#[tokio::test]
async fn confined_branches_stays_on_python() -> Result<()> {
    let target = confined_stays_on_python(Method::GET, BRANCHES).await?;
    assert_eq!(target, format!("{BRANCHES}?project_id={PROJECT}"));
    Ok(())
}

#[tokio::test]
async fn confined_commits_stays_on_python() -> Result<()> {
    let target = confined_stays_on_python(Method::GET, COMMITS).await?;
    assert_eq!(target, format!("{COMMITS}?project_id={PROJECT}"));
    Ok(())
}

#[tokio::test]
async fn confined_diff_stays_on_python() -> Result<()> {
    let target = confined_stays_on_python(Method::GET, DIFF).await?;
    assert_eq!(target, format!("{DIFF}?project_id={PROJECT}"));
    Ok(())
}

#[tokio::test]
async fn confined_checkout_stays_on_python() -> Result<()> {
    let target = confined_stays_on_python(Method::POST, CHECKOUT).await?;
    assert_eq!(target, format!("{CHECKOUT}?project_id={PROJECT}"));
    Ok(())
}

#[tokio::test]
async fn confined_checkout_is_refused_before_claim_or_write() -> Result<()> {
    let family = ObservedFamily::new(source_family()?);
    let (addr, mut rx) = stub_backend().await?;
    let (state, cookie) = browser_state(addr)?;
    let target = format!("{CHECKOUT}?project_id={PROJECT}");
    for state in [state.clone(), no_worker(state)] {
        let request = browser_request(Method::POST, &target, &cookie, REQUEST_BODY)?;
        let response = native_door(family, state)
            .handle(request, PEER, false)
            .await;
        assert_refusal(response, StatusCode::FORBIDDEN, "browser_authority_refused").await?;
    }
    assert_eq!(family.claim_calls.load(Ordering::SeqCst), 0);
    assert_eq!(family.confined_claims.load(Ordering::SeqCst), 0);
    assert_eq!(family.router_claims.load(Ordering::SeqCst), 0);
    assert!(rx.try_recv().is_err(), "refusal must stay at the door");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn agent_token_is_refused_at_the_door_on_all_five_routes() -> Result<()> {
    use common::rest_fixture::{EveryAgentLive, SIGNING_KEY, agent_bearer, credential_home};

    let family = ObservedFamily::new(source_family()?);
    let (addr, mut rx) = stub_backend().await?;
    let home = credential_home();
    let state = unconfigured_state(addr)?
        .with_credential_home(home.path().to_owned())
        .with_agent_authority(Arc::new(EveryAgentLive));
    let bearer = agent_bearer(&SIGNING_KEY);

    for state in [state.clone(), no_worker(state)] {
        let door = native_door(family, state);
        for (method, path) in ROUTES {
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header(header::AUTHORIZATION, bearer.as_str())
                .body(Body::empty())?;
            let response = door.handle(request, PEER, false).await;
            assert_refusal(response, StatusCode::UNAUTHORIZED, "route_not_permitted").await?;
        }
    }
    assert_eq!(family.claim_calls.load(Ordering::SeqCst), 0);
    assert_eq!(family.router_claims.load(Ordering::SeqCst), 0);
    assert!(
        rx.try_recv().is_err(),
        "agent refusal must stay at the door"
    );
    Ok(())
}

#[tokio::test]
async fn non_commit_branch_paths_proxy_for_api_key_and_confined_callers() -> Result<()> {
    let family = ObservedFamily::new(source_family()?);
    let (addr, mut rx) = stub_backend().await?;
    let (state, cookie) = browser_state(addr)?;
    let door = native_door(family, state);
    let authorization = format!("Bearer {}", gobby_core::api_key_format::generate());

    for path in [
        "/api/source-control/branches/fixture",
        CHECKOUT,
        "/api/source-control/branches//commits",
        "/api/source-control/branches/commits",
        "/api/source-control/branches/topic/fixture/commits/unknown",
    ] {
        let target = format!("{path}?project_id={PROJECT}");
        let requests = [
            browser_request(Method::GET, &target, &cookie, "")?,
            Request::get(target.as_str())
                .header(header::AUTHORIZATION, authorization.as_str())
                .header(MARKER, "forward unchanged")
                .body(Body::empty())?,
        ];
        for request in requests {
            assert_backend_response(door.handle(request, PEER, false).await).await?;
            assert_eq!(
                rx.try_recv()?,
                Forwarded {
                    method: Method::GET,
                    target: target.clone(),
                    marker: HeaderValue::from_static("forward unchanged"),
                    body: Bytes::new(),
                }
            );
        }
    }
    assert_eq!(family.claim_calls.load(Ordering::SeqCst), 10);
    assert_eq!(family.confined_claims.load(Ordering::SeqCst), 5);
    assert_eq!(family.router_claims.load(Ordering::SeqCst), 0);
    assert!(rx.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn unconfigured_src_proxies_without_claiming() -> Result<()> {
    let family = source_family()?;
    let (addr, mut rx) = stub_backend().await?;
    let state = unconfigured_state(addr)?;
    assert!(!family.claim_enabled(&state));
    let forwarding_door = native_door(family, state.clone());
    let workerless_door = native_door(family, no_worker(state));
    for path in [
        STATUS,
        "/api/source-controlx/status",
        "/api/source-control/worktrees",
        "/api/source-control/worktrees/fixture",
        "/api/source-control/clones",
        "/api/source-control/clones/fixture",
        "/api/source-control/status/unknown",
        "/api/source-control/branches/topic/fixture/commits/unknown",
    ] {
        let request = Request::get(path)
            .header(MARKER, "unconfigured")
            .body(Body::empty())?;
        let (parts, body) = request.into_parts();
        assert!(!family.claims(&parts), "{path}");
        let response = forwarding_door
            .handle(Request::from_parts(parts, body), PEER, false)
            .await;
        assert_backend_response(response).await?;
        assert_eq!(rx.try_recv()?.target, path);

        let response = workerless_door
            .handle(Request::get(path).body(Body::empty())?, PEER, false)
            .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
        assert_eq!(body, serde_json::json!({"detail": "Not Found"}), "{path}");
        assert!(rx.try_recv().is_err(), "{path} has no worker to forward to");
    }
    Ok(())
}

// A confined caller with no project selector. Python serves such a request from the first
// project, by name, that holds a checkout on this machine (`_resolve_project` in
// src/gobby/servers/routes/source_control_git.py), whichever project confines the caller.
// The native family resolves that project once, refuses a caller it does not confine to it,
// and forwards the resolved project as the selector so the backend does not resolve again.

const OTHER: &str = "21000000-0000-4000-8000-000000000003";
const LOCAL_MACHINE: &str = "21000000-0000-4000-8000-000000000004";
const REMOTE_MACHINE: &str = "21000000-0000-4000-8000-000000000005";
const ZETA: &str = "21000000-0000-4000-8000-000000000006";
const YEW: &str = "21000000-0000-4000-8000-000000000007";
const DELETED: &str = "21000000-0000-4000-8000-000000000008";
const REMOTE_ONLY: &str = "21000000-0000-4000-8000-000000000009";
const OWNER: &str = "21000000-0000-4000-8000-00000000000a";
/// Checkout-free sentinel projects the schema baseline inserts; `_orphaned` is also hidden.
const ORPHANED: &str = "00000000-0000-0000-0000-000000000000";
const PERSONAL: &str = "00000000-0000-0000-0000-000000060887";
const GET_ROUTES: [&str; 4] = [STATUS, BRANCHES, COMMITS, DIFF];

/// The family under test, resolving checkouts through `pool` as this machine's daemon.
fn resolving_family(pool: Arc<Pool>) -> &'static dyn RouteFamily<FrontDoorState> {
    Box::leak(Box::new(SourceControlFamily::with_checkouts(
        pool,
        LOCAL_MACHINE,
    )))
}

async fn started_family(pool: Arc<Pool>) -> Result<&'static dyn RouteFamily<FrontDoorState>> {
    let home = tempfile::tempdir()?;
    std::fs::write(home.path().join("machine_id"), LOCAL_MACHINE)?;
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let ctx = FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default())),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool),
        config,
        home: home.path().to_path_buf(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions: ContextExtensions::new(),
    });
    let family: &'static dyn RouteFamily<FrontDoorState> =
        Box::leak(Box::new(SourceControlFamily::default()));
    family
        .start(&ctx)
        .await
        .map_err(|error| anyhow!("starting source-control family: {error:?}"))?;
    Ok(family)
}

fn source_state(addr: SocketAddr, user: &'static str) -> Result<FrontDoorState> {
    let auth = AuthState::new(
        "source-fixture-auth".into(),
        Some(Arc::new(FixtureKey(user))),
        Default::default(),
    )?;
    Ok(FrontDoorState::new(
        addr,
        BackendState::Down,
        Arc::new(auth),
    ))
}

fn source_request(method: Method, target: &str, body: &'static str) -> Result<Request> {
    Ok(Request::builder()
        .method(method)
        .uri(target)
        .header(
            header::AUTHORIZATION,
            format!("Bearer {}", gobby_core::api_key_format::generate()),
        )
        .header(header::CONTENT_TYPE, "application/json")
        .header(MARKER, "native source fixture")
        .body(Body::from(body))?)
}

async fn arm_checkout_fence(pool: &Pool) -> Result<()> {
    let token = "source-checkout-fixture";
    pool.get()
        .await?
        .execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret) \
             VALUES ($1, 1, 'fixture')",
            &[&token],
        )
        .await?;
    pool.rebind_fence(WriteFence::new(token, 1));
    Ok(())
}

#[test]
fn native_source_reads_use_the_registered_checkout_without_forwarding() -> Result<()> {
    with_checkout_database(|pool| async move {
        let repo = tempfile::tempdir()?;
        let git = |args: &[&str]| -> Result<Vec<u8>> {
            let output = std::process::Command::new("git")
                .current_dir(repo.path())
                .args(args)
                .output()?;
            anyhow::ensure!(output.status.success(), "fixture git failed: {args:?}");
            Ok(output.stdout)
        };
        git(&["init", "-b", "main"])?;
        git(&[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "commit",
            "--allow-empty",
            "-m",
            "initial",
        ])?;
        git(&["branch", "topic/fixture"])?;
        let before = git(&["status", "--porcelain=v2", "--branch"])?;
        seed_project(&pool, PROJECT, "src-case", false).await?;
        seed_checkout(&pool, LOCAL_MACHINE, PROJECT).await?;
        let canonical_root = repo.path().canonicalize()?;
        let root = canonical_root.to_string_lossy();
        pool.get()
            .await?
            .execute(
                "UPDATE project_checkouts SET root_path = $1 WHERE project_id = $2::text::uuid",
                &[&root.as_ref(), &PROJECT],
            )
            .await?;
        arm_checkout_fence(&pool).await?;
        let (addr, mut rx) = stub_backend().await?;
        let family = started_family(Arc::clone(&pool)).await?;
        let state = source_state(addr, OWNER)?;
        assert!(family.claim_enabled(&state));
        let door = native_door(family, state);
        for path in GET_ROUTES {
            let request = source_request(Method::GET, &format!("{path}?project_id={PROJECT}"), "")?;
            let response = door.handle(request, PEER, false).await;
            assert!(rx.try_recv().is_err(), "{path} reached the worker");
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            let body: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
            match path {
                STATUS | BRANCHES => assert_eq!(body["current_branch"], "main"),
                COMMITS => assert_eq!(body["commits"].as_array().map(Vec::len), Some(1)),
                DIFF => assert!(body.is_object()),
                _ => unreachable!(),
            }
        }
        // Python resolves an explicit malformed selector to no checkout. The
        // registered repository above must never become an implicit fallback.
        let foreign = native_door(family, source_state(addr, IDENTITY)?);
        for (path, status, expected) in [
            (
                STATUS,
                StatusCode::OK,
                serde_json::json!({
                    "current_branch": null, "branch_count": 0, "worktree_count": 0,
                    "clone_count": 0, "repo_path": null, "ahead": null, "behind": null
                }),
            ),
            (
                BRANCHES,
                StatusCode::OK,
                serde_json::json!({"branches": [], "current_branch": null}),
            ),
            (COMMITS, StatusCode::OK, serde_json::json!({"commits": []})),
            (
                DIFF,
                StatusCode::BAD_REQUEST,
                serde_json::json!({"detail": "No repository path for project"}),
            ),
        ] {
            let request = source_request(Method::GET, &format!("{path}?project_id=malformed"), "")?;
            let response = door.handle(request, PEER, false).await;
            assert_eq!(response.status(), status, "{path}");
            let body: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
            assert_eq!(body, expected, "{path}");
            let request = source_request(Method::GET, &format!("{path}?project_id={PROJECT}"), "")?;
            let response = foreign.handle(request, PEER, false).await;
            if path == STATUS {
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
                let body: serde_json::Value =
                    serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
                assert_eq!(body["error_code"], "machine_not_owned");
            } else {
                assert_eq!(response.status(), StatusCode::OK, "{path}");
            }
        }
        let encoded = format!("{BRANCHES}/to%70ic/fixture/commits?project_id={PROJECT}&limit=1");
        let response = door
            .handle(source_request(Method::GET, &encoded, "")?, PEER, false)
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 65536).await?)?;
        assert_eq!(body["commits"].as_array().map(Vec::len), Some(1));
        let ambiguous = format!("{BRANCHES}/topic%2Ffixture/commits?project_id={PROJECT}");
        let response = door
            .handle(source_request(Method::GET, &ambiguous, "")?, PEER, false)
            .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
        assert_eq!(body["detail"], "Invalid request path");
        for target in [
            format!("{BRANCHES}/%2Dhelp/commits?project_id={PROJECT}"),
            format!("{BRANCHES}/topic%252Ffixture/commits?project_id={PROJECT}"),
            format!("{DIFF}?project_id={PROJECT}&base=.."),
        ] {
            let response = door
                .handle(source_request(Method::GET, &target, "")?, PEER, false)
                .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        }
        let (state, cookie) = browser_state_for_user(addr, PROJECT, OWNER)?;
        let browser = native_door(family, state);
        for path in GET_ROUTES {
            let request = browser_request(Method::GET, path, &cookie, "")?;
            let response = browser.handle(request, PEER, false).await;
            assert_eq!(response.status(), StatusCode::OK, "{path}");
        }
        let target = format!("{STATUS}?project_id={PROJECT}&project_id={OTHER}");
        let request = browser_request(Method::GET, &target, &cookie, "")?;
        assert_eq!(
            browser.handle(request, PEER, false).await.status(),
            StatusCode::FORBIDDEN
        );
        let request = browser_request(Method::POST, CHECKOUT, &cookie, REQUEST_BODY)?;
        assert_refusal(
            browser.handle(request, PEER, false).await,
            StatusCode::FORBIDDEN,
            "browser_authority_refused",
        )
        .await?;
        assert_eq!(git(&["status", "--porcelain=v2", "--branch"])?, before);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let hook = repo.path().join(".git/hooks/post-checkout");
            // This inert hook would make a switch return failure if Git ran it.
            std::fs::write(&hook, "#!/bin/sh\nexit 1\n")?;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700))?;
        }
        let request = source_request(
            Method::POST,
            &format!("{CHECKOUT}?project_id={PROJECT}"),
            r#"{"branch_name":"topic/fixture"}"#,
        )?;
        let response = door.handle(request, PEER, false).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
        assert_eq!(
            body,
            serde_json::json!({
                "success": true,
                "current_branch": "topic/fixture",
                "repo_path": &*root,
            })
        );
        assert!(
            rx.try_recv().is_err(),
            "checkout must not fall through to a worker"
        );
        assert_eq!(git(&["branch", "--show-current"])?, b"topic/fixture\n");
        assert!(git(&["status", "--porcelain=v2"])?.is_empty());

        let untracked = repo.path().join("untracked.txt");
        std::fs::write(&untracked, "local draft\n")?;
        let switched = git(&["status", "--porcelain=v2", "--branch"])?;
        let refs = git(&["show-ref", "--heads"])?;
        pool.revoke_fence();
        let request = source_request(
            Method::POST,
            &format!("{CHECKOUT}?project_id={PROJECT}"),
            r#"{"branch_name":"main"}"#,
        )?;
        let response = door.handle(request, PEER, false).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(
            rx.try_recv().is_err(),
            "revoked checkout reached the worker"
        );
        assert_eq!(git(&["status", "--porcelain=v2", "--branch"])?, switched);
        assert_eq!(git(&["show-ref", "--heads"])?, refs);
        assert_eq!(std::fs::read_to_string(untracked)?, "local draft\n");
        Ok(())
    })
}

#[test]
fn native_checkout_replays_python_refusals_without_changing_git_state() -> Result<()> {
    with_checkout_database(|pool| async move {
        let repo = tempfile::tempdir()?;
        let git = |args: &[&str]| -> Result<std::process::Output> {
            Ok(std::process::Command::new("git")
                .current_dir(repo.path())
                .env("LC_ALL", "C")
                .args(args)
                .output()?)
        };
        let checked = |args: &[&str]| -> Result<Vec<u8>> {
            let output = git(args)?;
            anyhow::ensure!(output.status.success(), "fixture git setup failed");
            Ok(output.stdout)
        };
        let commit = [
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "commit",
            "-m",
            "fixture",
        ];
        let tracked = repo.path().join("tracked.txt");
        checked(&["init", "-b", "main"])?;
        std::fs::write(&tracked, "main\n")?;
        checked(&["add", "tracked.txt"])?;
        checked(&commit)?;
        checked(&["switch", "-c", "topic"])?;
        std::fs::write(&tracked, "topic\n")?;
        checked(&["add", "tracked.txt"])?;
        checked(&commit)?;
        checked(&["switch", "main"])?;
        checked(&["remote", "add", "origin", "."])?;
        checked(&["update-ref", "refs/remotes/origin/remote-only", "HEAD"])?;
        std::fs::write(&tracked, "local edits\n")?;
        let before = checked(&["status", "--porcelain=v2", "--branch"])?;
        let refs = checked(&["show-ref", "--heads"])?;

        // Python returns Git's stripped stderr for a failed switch.
        let dirty = git(&["switch", "topic"])?;
        assert!(!dirty.status.success());
        let dirty_detail = std::str::from_utf8(&dirty.stderr)?.trim();
        assert!(dirty_detail.contains("would be overwritten by checkout"));

        seed_project(&pool, PROJECT, "src-checkout", false).await?;
        seed_checkout(&pool, LOCAL_MACHINE, PROJECT).await?;
        let canonical_root = repo.path().canonicalize()?;
        let root = canonical_root.to_string_lossy();
        pool.get()
            .await?
            .execute(
                "UPDATE project_checkouts SET root_path = $1 WHERE project_id = $2::text::uuid",
                &[&root.as_ref(), &PROJECT],
            )
            .await?;
        arm_checkout_fence(&pool).await?;
        let (addr, mut rx) = stub_backend().await?;
        let door = native_door(started_family(pool).await?, source_state(addr, OWNER)?);
        let target = format!("{CHECKOUT}?project_id={PROJECT}");
        for (payload, status, detail) in [
            (
                r#"{"branch_name":"missing"}"#,
                StatusCode::NOT_FOUND,
                "Local branch not found: missing",
            ),
            (
                r#"{"branch_name":"remote-only"}"#,
                StatusCode::NOT_FOUND,
                "Local branch not found: remote-only",
            ),
            (
                r#"{"branch_name":"bad..ref"}"#,
                StatusCode::BAD_REQUEST,
                "Invalid git ref for branch_name: 'bad..ref'",
            ),
            (
                r#"{"branch_name":"-topic"}"#,
                StatusCode::BAD_REQUEST,
                "Invalid git ref for branch_name: '-topic'",
            ),
            (
                r#"{"branch_name":"topic"}"#,
                StatusCode::CONFLICT,
                dirty_detail,
            ),
        ] {
            let request = source_request(Method::POST, &target, payload)?;
            let response = door.handle(request, PEER, false).await;
            assert_eq!(response.status(), status, "{payload}");
            let body: serde_json::Value =
                serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
            assert_eq!(body, serde_json::json!({"detail": detail}), "{payload}");
            assert_eq!(checked(&["status", "--porcelain=v2", "--branch"])?, before);
            assert_eq!(checked(&["show-ref", "--heads"])?, refs);
            assert_eq!(std::fs::read_to_string(&tracked)?, "local edits\n");
        }
        let target_lock = repo.path().join(".git/refs/heads/topic.lock");
        std::fs::write(&target_lock, "existing lock\n")?;
        let request = source_request(Method::POST, &target, r#"{"branch_name":"topic"}"#)?;
        let response = door.handle(request, PEER, false).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(checked(&["status", "--porcelain=v2", "--branch"])?, before);
        assert_eq!(checked(&["show-ref", "--heads"])?, refs);
        assert_eq!(std::fs::read_to_string(&tracked)?, "local edits\n");
        assert_eq!(std::fs::read_to_string(target_lock)?, "existing lock\n");
        assert!(rx.try_recv().is_err(), "checkout reached the worker");
        Ok(())
    })
}

#[test]
fn native_status_binds_node_commands_to_the_admitted_checkout() -> Result<()> {
    use gobby_daemon::node_commands::{
        CommandFrame, OkReply, ReplyFrame, ReplyResult, ReplyTag, StatusResult, TrueFlag,
    };
    use gobby_daemon::nodes::{HubNodes, NativeRoutes};

    with_checkout_database(|pool| async move {
        seed_project(&pool, PROJECT, "src-case", false).await?;
        seed_project(&pool, OTHER, "other", false).await?;
        seed_checkout(&pool, REMOTE_MACHINE, PROJECT).await?;
        let nodes = Arc::new(HubNodes {
            db: Arc::clone(&pool),
            registry: Default::default(),
            timing: Default::default(),
        });
        let machine = uuid::Uuid::parse_str(REMOTE_MACHINE)?;
        let (connection, _close, mut commands) = nodes.registry.register(machine);
        assert!(nodes.registry.mark_live(machine, connection));
        let (addr, mut rx) = stub_backend().await?;
        let mut state = source_state(addr, OWNER)?;
        state.native = NativeRoutes::Hub(Arc::clone(&nodes));
        let family = started_family(Arc::clone(&pool)).await?;
        let door = native_door(family, state.clone());
        let remote = format!("{STATUS}?machine_id={REMOTE_MACHINE}");
        let target = format!("{remote}&project_id={PROJECT}");
        let mut foreign = source_state(addr, IDENTITY)?;
        foreign.native = state.native;
        let denied = native_door(family, foreign);
        for (door, uri, expected) in [
            (&denied, target.clone(), StatusCode::FORBIDDEN),
            (&door, remote.clone(), StatusCode::UNPROCESSABLE_ENTITY),
            (
                &door,
                format!("{remote}&project_id={OTHER}"),
                StatusCode::NOT_FOUND,
            ),
        ] {
            let response = door
                .handle(source_request(Method::GET, &uri, "")?, PEER, false)
                .await;
            assert_eq!(response.status(), expected, "{uri}");
            assert!(rx.try_recv().is_err());
        }
        let answer = door.handle(source_request(Method::GET, &target, "")?, PEER, false);
        let node = async {
            let frame = tokio::time::timeout(Duration::from_secs(3), commands.recv()).await?;
            let Some(CommandFrame::Status(status)) = frame else {
                anyhow::bail!("expected checkout.status");
            };
            assert_eq!(status.payload.project_id, PROJECT);
            assert_eq!(status.payload.root_path, format!("/checkouts/{PROJECT}"));
            commands.resolve(ReplyFrame::Ok(OkReply {
                frame_type: ReplyTag,
                v: status.v,
                request_id: status.request_id,
                ok: TrueFlag,
                result: ReplyResult::Status(StatusResult {
                    current_branch: Some("node-main".into()),
                    branch_count: 3,
                    ahead: Some(1),
                    behind: None,
                }),
            }));
            Ok::<_, anyhow::Error>(())
        };
        let (response, result) = tokio::join!(answer, node);
        result?;
        assert_eq!(response.status(), StatusCode::OK);
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
        assert_eq!(body["current_branch"], "node-main");
        assert_eq!(body["worktree_count"], 0);
        assert_eq!(body["clone_count"], 0);
        pool.get().await?.batch_execute(&format!(
            "INSERT INTO worktrees (id, project_id, machine_id, branch_name, worktree_path)
             VALUES ('{ZETA}', '{PROJECT}', '{REMOTE_MACHINE}', 'remote', '/remote/worktree'),
                    ('{YEW}', '{PROJECT}', '{LOCAL_MACHINE}', 'local', '/local/worktree');
             INSERT INTO clones (id, project_id, machine_id, clone_path, status)
             VALUES ('{DELETED}', '{PROJECT}', '{REMOTE_MACHINE}', '/remote/clone', 'active'),
                    ('{REMOTE_ONLY}', '{PROJECT}', '{REMOTE_MACHINE}', '/remote/removed', 'cleanup'),
                    ('{OTHER}', '{OTHER}', '{REMOTE_MACHINE}', '/other/clone', 'active');"
        )).await?;
        let response = door
            .handle(source_request(Method::GET, &target, "")?, PEER, false)
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let cached: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
        assert_eq!(cached["current_branch"], "node-main");
        assert_eq!(cached["worktree_count"], 1);
        assert_eq!(cached["clone_count"], 1);
        let response = denied
            .handle(source_request(Method::GET, &target, "")?, PEER, false)
            .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        let refusal: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
        assert_eq!(refusal["error_code"], "machine_not_owned");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), commands.recv())
                .await
                .is_err(),
            "a cached or refused request must not dispatch another node command"
        );
        nodes.registry.remove(machine, connection);
        let response = door
            .handle(source_request(Method::GET, &target, "")?, PEER, false)
            .await;
        let body: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
        assert_eq!(body["current_branch"], serde_json::Value::Null);
        assert_eq!(body["repo_path"], format!("/checkouts/{PROJECT}"));
        assert!(rx.try_recv().is_err());
        Ok(())
    })
}

/// Run `body` against a migrated run database's pool, then drop the database. The runtime is
/// built here so the database is dropped outside it, even when `body` panics. Fails when
/// DATABASE_URL names no test hub.
fn with_checkout_database<Fut>(body: impl FnOnce(Arc<Pool>) -> Fut) -> Result<()>
where
    Fut: std::future::Future<Output = Result<()>>,
{
    let Some(run) = ready_database() else {
        return Ok(());
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let outcome = runtime.block_on(async {
        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-src-admission-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        seed_machines(&pool).await?;
        body(Arc::new(pool)).await
    });
    drop(runtime);
    run.teardown()?;
    outcome
}

/// A pool whose every checkout fails: nothing listens on port 1.
fn unreachable_pool() -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        "postgresql://test@127.0.0.1:1/test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-src-admission-test".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?))
}

/// This machine and another one, owned by one user: `project_checkouts.machine_id` references
/// `machines`.
async fn seed_machines(pool: &Pool) -> Result<()> {
    pool.get()
        .await?
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) \
             VALUES ('{OWNER}', 'src-admission@example.test', 'Synthetic', 'synthetic'); \
             INSERT INTO machines (id, hostname, owner_user_id) \
             VALUES ('{LOCAL_MACHINE}', 'src-local', '{OWNER}'), \
                    ('{REMOTE_MACHINE}', 'src-remote', '{OWNER}');"
        ))
        .await?;
    Ok(())
}

async fn seed_project(pool: &Pool, id: &str, name: &str, deleted: bool) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO projects (id, name, deleted_at) \
             VALUES ($1::text::uuid, $2, CASE WHEN $3 THEN now() END)",
            &[&id, &name, &deleted],
        )
        .await?;
    Ok(())
}

async fn seed_checkout(pool: &Pool, machine: &str, project: &str) -> Result<()> {
    let root = format!("/checkouts/{project}");
    pool.get()
        .await?
        .execute(
            "INSERT INTO project_checkouts (machine_id, project_id, root_path) \
             VALUES ($1::text::uuid, $2::text::uuid, $3)",
            &[&machine, &project, &root],
        )
        .await?;
    Ok(())
}

/// One GET through a native door on `family`, from a caller confined to `project`: the
/// answer, and the request the backend received, if any.
async fn confined_get(
    family: &'static dyn RouteFamily<FrontDoorState>,
    project: &str,
    target: &str,
) -> Result<(Response<Body>, Option<Forwarded>)> {
    let (addr, mut rx) = stub_backend().await?;
    let (state, cookie) = browser_state_for(addr, project)?;
    let door = native_door(ObservedFamily::new(family), state);
    let request = browser_request(Method::GET, target, &cookie, "")?;
    let response = door.handle(request, PEER, false).await;
    Ok((response, rx.try_recv().ok()))
}

async fn assert_project_mismatch(
    (response, forwarded): (Response<Body>, Option<Forwarded>),
    what: &str,
) -> Result<()> {
    assert!(
        forwarded.is_none(),
        "{what}: the backend must not be reached"
    );
    assert_eq!(response.status(), StatusCode::FORBIDDEN, "{what}");
    let body: serde_json::Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4096).await?)?;
    assert_eq!(
        body,
        serde_json::json!({"error": "Browser project mismatch"}),
        "{what}"
    );
    Ok(())
}

async fn assert_admission_unavailable(
    (response, forwarded): (Response<Body>, Option<Forwarded>),
    what: &str,
) -> Result<()> {
    assert!(
        forwarded.is_none(),
        "{what}: no relay to Python on a resolver failure"
    );
    assert_refusal(
        response,
        StatusCode::SERVICE_UNAVAILABLE,
        ADMISSION_UNAVAILABLE,
    )
    .await
}

async fn assert_forwarded_as(
    (response, forwarded): (Response<Body>, Option<Forwarded>),
    target: &str,
) -> Result<()> {
    assert_eq!(
        forwarded.map(|request| request.target),
        Some(target.to_owned()),
        "the backend receives the resolved project as the selector"
    );
    assert_backend_response(response).await
}

#[test]
fn a_caller_confined_elsewhere_is_refused_where_python_answers_the_first_checkout() -> Result<()> {
    with_checkout_database(|pool| async move {
        seed_project(&pool, PROJECT, "src-case", false).await?;
        seed_project(&pool, OTHER, "src-other", false).await?;
        seed_checkout(&pool, LOCAL_MACHINE, PROJECT).await?;
        let family = resolving_family(pool);
        for route in GET_ROUTES {
            let answer = confined_get(family, OTHER, route).await?;
            assert_project_mismatch(answer, route).await?;
            // Positive control: the caller the resolved project confines is still served.
            let answer = confined_get(family, PROJECT, route).await?;
            assert_forwarded_as(answer, &format!("{route}?project_id={PROJECT}")).await?;
        }
        let answer = confined_get(family, PROJECT, &format!("{DIFF}?base=main&head=main")).await?;
        assert_forwarded_as(
            answer,
            &format!("{DIFF}?base=main&head=main&project_id={PROJECT}"),
        )
        .await?;
        // A selector the door has already matched to the confinement is forwarded unchanged.
        let own = format!("{STATUS}?project_id={OTHER}");
        assert_forwarded_as(confined_get(family, OTHER, &own).await?, &own).await
    })
}

#[test]
fn resolution_follows_python_name_order_and_checkout_filters() -> Result<()> {
    with_checkout_database(|pool| async move {
        // Inserted out of name order: the name, never the insertion, picks the project.
        seed_project(&pool, ZETA, "src-zeta", false).await?;
        seed_project(&pool, YEW, "src-yew", false).await?;
        seed_project(&pool, DELETED, "src-aaa", true).await?;
        seed_project(&pool, REMOTE_ONLY, "src-aab", false).await?;
        for project in [ZETA, YEW, DELETED, ORPHANED, PERSONAL] {
            seed_checkout(&pool, LOCAL_MACHINE, project).await?;
        }
        seed_checkout(&pool, REMOTE_MACHINE, REMOTE_ONLY).await?;
        let family = resolving_family(pool);
        let answer = confined_get(family, YEW, STATUS).await?;
        assert_forwarded_as(answer, &format!("{STATUS}?project_id={YEW}")).await?;
        for (project, what) in [
            (ZETA, "a later name"),
            (DELETED, "a soft-deleted project"),
            (REMOTE_ONLY, "a checkout on another machine"),
            (ORPHANED, "a hidden checkout-free project"),
            (PERSONAL, "a checkout-free project"),
        ] {
            assert_project_mismatch(confined_get(family, project, STATUS).await?, what).await?;
        }
        Ok(())
    })
}

#[test]
fn no_checkout_owning_project_is_refused() -> Result<()> {
    with_checkout_database(|pool| async move {
        seed_project(&pool, PROJECT, "src-case", false).await?;
        seed_checkout(&pool, REMOTE_MACHINE, PROJECT).await?;
        let family = resolving_family(pool);
        for route in GET_ROUTES {
            assert_project_mismatch(confined_get(family, PROJECT, route).await?, route).await?;
        }
        Ok(())
    })
}

#[tokio::test]
async fn a_resolver_failure_is_a_terminal_refusal() -> Result<()> {
    let family = resolving_family(unreachable_pool()?);
    for route in GET_ROUTES {
        assert_admission_unavailable(confined_get(family, PROJECT, route).await?, route).await?;
    }
    Ok(())
}

#[tokio::test]
async fn a_family_without_checkouts_refuses_the_selectorless_confined_caller() -> Result<()> {
    let family = source_family()?;
    for route in GET_ROUTES {
        assert_admission_unavailable(confined_get(family, PROJECT, route).await?, route).await?;
    }
    Ok(())
}
