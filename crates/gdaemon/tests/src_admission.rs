//! Source-control ownership and admission at the front-door boundary.

use super::common;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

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
use gobby_core::route_family::{BoxFut, Credential, Gate, PathMatch, RouteClaim, RouteFamily};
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
use tokio::net::TcpListener;
use tokio::sync::mpsc::{self, Receiver, Sender};

const FAMILY: &str = "source_control";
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
    AgentClaims {
        kind: "agent_run".into(),
        session_id: IDENTITY.into(),
        project_id: PROJECT.into(),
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
    fn is_live<'a>(&'a self, _claims: &'a AgentClaims) -> BoxFut<'a, bool> {
        Box::pin(async { true })
    }
}

struct FixtureKey;

impl KeyResolver for FixtureKey {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async {
            Ok(Some(KeyIdentity {
                user_id: IDENTITY.into(),
                machine_id: IDENTITY.into(),
                key_id: IDENTITY.into(),
            }))
        })
    }
}

fn browser_state(addr: SocketAddr) -> Result<(FrontDoorState, String)> {
    let registry = Arc::new(BrowserTestingRegistry::with_clock(Arc::new(|| NOW as f64)));
    let cookie = format!("gobby_session={}", registry.mint(IDENTITY, &agent_claims()));
    let auth = AuthState::new(
        "source-fixture-auth".into(),
        Some(Arc::new(FixtureKey)),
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
    assert_eq!(claims.len(), 5);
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

async fn confined_stays_on_python(method: Method, path: &str) -> Result<()> {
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
    assert_eq!(
        rx.try_recv()?,
        Forwarded {
            method,
            target,
            marker: HeaderValue::from_static("forward unchanged"),
            body: Bytes::from_static(body.as_bytes()),
        }
    );
    assert!(
        rx.try_recv().is_err(),
        "backend must receive exactly one request"
    );
    Ok(())
}

#[tokio::test]
async fn confined_status_stays_on_python() -> Result<()> {
    confined_stays_on_python(Method::GET, STATUS).await
}

#[tokio::test]
async fn confined_branches_stays_on_python() -> Result<()> {
    confined_stays_on_python(Method::GET, BRANCHES).await
}

#[tokio::test]
async fn confined_commits_stays_on_python() -> Result<()> {
    confined_stays_on_python(Method::GET, COMMITS).await
}

#[tokio::test]
async fn confined_diff_stays_on_python() -> Result<()> {
    confined_stays_on_python(Method::GET, DIFF).await
}

#[tokio::test]
async fn confined_checkout_stays_on_python() -> Result<()> {
    confined_stays_on_python(Method::POST, CHECKOUT).await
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
    let authorization = format!("Bearer {}", common::channel::KEY);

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
