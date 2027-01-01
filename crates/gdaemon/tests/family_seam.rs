//! Route-family seam, driven through the front door: claims, the registry and the
//! native surfaces.
//!
//! Tests named by a red expectation fail until the claim runner and the registry land.
//! The guard tests pin behaviour that must hold before and after those changes.

use super::common;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::{Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, Response, StatusCode};
use bytes::Bytes;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::lifecycle::{StartReport, start_families};
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, IDENTITY_ENTRY_HEADERS,
    config_channel,
};
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use gobby_daemon::front_door::auth::{AuthState, KeyResolver, authenticated_headers};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::registry::{FAMILIES, activation_plan, selectable, surfaces};
use gobby_daemon::front_door::routes::{RouteTable, unimplemented_families};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher, ConnectionId};
use gobby_daemon::websocket::subscriptions::EntryMode;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio_tungstenite::tungstenite::Message;

#[cfg(unix)]
use gobby_core::bootstrap::{RunMode, parse_hub_database_bootstrap};
#[cfg(unix)]
use gobby_core::postgres_pool::{Pool, PoolSettings};
#[cfg(unix)]
use gobby_daemon::front_door::auth::{KeyIdentity, ResolveFuture};
#[cfg(unix)]
use gobby_daemon::lease::{ActiveDaemonLease, NamedLock};
#[cfg(unix)]
use gobby_daemon::lifecycle::backend::BackendStatus;
#[cfg(unix)]
use gobby_daemon::state::{NodeServices, RuntimeState};
#[cfg(unix)]
use gobby_terminals::write_api::TokenSlot;

#[cfg(unix)]
#[path = "family_seam/comms_routes.rs"]
mod comms_routes;

/// A family whose claim rows answer with a fixed marker and count their handler runs.
struct Fixture {
    claims: &'static [RouteClaim],
    status: StatusCode,
    marker: &'static str,
    backend: RouteBackend,
    runs: AtomicUsize,
}

impl Fixture {
    fn leak(
        claims: &'static [RouteClaim],
        status: StatusCode,
        marker: &'static str,
        backend: RouteBackend,
    ) -> &'static Fixture {
        Box::leak(Box::new(Fixture {
            claims,
            status,
            marker,
            backend,
            runs: AtomicUsize::new(0),
        }))
    }

    fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }
}

impl RouteFamily<FrontDoorState> for Fixture {
    fn name(&self) -> &'static str {
        "fixture"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn default_backend(&self) -> RouteBackend {
        self.backend
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        self.claims
    }

    fn serve_claim<'a>(
        &'a self,
        _state: &'a FrontDoorState,
        _peer: SocketAddr,
        _request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            self.runs.fetch_add(1, Ordering::SeqCst);
            Err(marker_response(self.status, self.marker))
        })
    }
}

fn marker_response(status: StatusCode, marker: &'static str) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("x-fixture", marker)
        .body(Body::from(marker))
        .expect("fixture response")
}

static WS_CLAIM: &[RouteClaim] = &[RouteClaim {
    method: None,
    path: PathMatch::Exact("/fixture/ws"),
    gate: Gate::BeforeRefusal,
    credential: Credential::Unchecked,
    peer: PeerRule::Any,
    kind: Kind::UpgradeOnly,
}];

static PRE_AUTH_CLAIM: &[RouteClaim] = &[RouteClaim {
    method: None,
    path: PathMatch::Exact("/fixture/pre"),
    gate: Gate::BeforeRefusal,
    credential: Credential::Unchecked,
    peer: PeerRule::Any,
    kind: Kind::Any,
}];

static BYPASS_CLAIM: &[RouteClaim] = &[RouteClaim {
    method: None,
    path: PathMatch::Exact("/fixture/bypass"),
    gate: Gate::BeforeRefusal,
    credential: Credential::Unchecked,
    peer: PeerRule::Any,
    kind: Kind::Any,
}];

static AFTER_CLAIM: &[RouteClaim] = &[RouteClaim {
    method: None,
    path: PathMatch::Exact("/fixture/after"),
    gate: Gate::AfterRefusal,
    credential: Credential::AfterAuthenticate,
    peer: PeerRule::Any,
    kind: Kind::Any,
}];

static GET_CLAIM: &[RouteClaim] = &[RouteClaim {
    method: Some(Method::GET),
    path: PathMatch::Exact("/fixture/get"),
    gate: Gate::BeforeRefusal,
    credential: Credential::Unchecked,
    peer: PeerRule::Any,
    kind: Kind::Any,
}];

static LOOPBACK_CLAIM: &[RouteClaim] = &[RouteClaim {
    method: None,
    path: PathMatch::Exact("/fixture/loopback"),
    gate: Gate::BeforeRefusal,
    credential: Credential::Unchecked,
    peer: PeerRule::LoopbackOnly,
    kind: Kind::Any,
}];

/// A named family with a start rank whose claim rows answer with its name.
struct Ranked {
    name: &'static str,
    rank: u8,
    claims: &'static [RouteClaim],
    runs: AtomicUsize,
}

impl Ranked {
    fn leak(name: &'static str, rank: u8, claims: &'static [RouteClaim]) -> &'static Ranked {
        Box::leak(Box::new(Ranked {
            name,
            rank,
            claims,
            runs: AtomicUsize::new(0),
        }))
    }

    fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }
}

impl RouteFamily<FrontDoorState> for Ranked {
    fn name(&self) -> &'static str {
        self.name
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        self.claims
    }

    fn start_rank(&self) -> u8 {
        self.rank
    }

    fn serve_claim<'a>(
        &'a self,
        _state: &'a FrontDoorState,
        _peer: SocketAddr,
        _request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            self.runs.fetch_add(1, Ordering::SeqCst);
            Err(marker_response(StatusCode::OK, self.name))
        })
    }
}

static TIE_CLAIM: &[RouteClaim] = &[RouteClaim {
    method: None,
    path: PathMatch::Exact("/fixture/tie"),
    gate: Gate::BeforeRefusal,
    credential: Credential::Unchecked,
    peer: PeerRule::Any,
    kind: Kind::Any,
}];

static TIE_SEGMENT_CLAIM: &[RouteClaim] = &[RouteClaim {
    method: None,
    path: PathMatch::Segment("/fixture/tie"),
    gate: Gate::BeforeRefusal,
    credential: Credential::Unchecked,
    peer: PeerRule::Any,
    kind: Kind::Any,
}];

/// The same row the machines surface declares, so the two tie on specificity.
static MACHINES_TWIN_CLAIM: &[RouteClaim] = &[RouteClaim {
    method: None,
    path: PathMatch::Segment("/api/machines"),
    gate: Gate::AfterRefusal,
    credential: Credential::AfterAuthenticate,
    peer: PeerRule::Any,
    kind: Kind::Any,
}];

/// Accepts any key and names one fixed identity.
#[cfg(unix)]
struct FixedKey;

#[cfg(unix)]
impl KeyResolver for FixedKey {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async {
            Ok(Some(KeyIdentity {
                user_id: "user-1".into(),
                machine_id: "machine-1".into(),
                key_id: "key-1".into(),
            }))
        })
    }
}

fn auth(resolver: Option<Arc<dyn KeyResolver>>) -> Arc<AuthState> {
    Arc::new(
        AuthState::new("boot-secret".into(), resolver, Default::default()).expect("auth state"),
    )
}

fn door(
    state: FrontDoorState,
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    routes: &BTreeMap<String, RouteBackend>,
) -> FrontDoor {
    let table = RouteTable::new(families, routes, &state);
    FrontDoor::new(state, table)
}

/// Builds a front door with a runtime, as the native daemon does. Mirrors the
/// `write_door` helper in `tests/front_door.rs`, which is private to that module.
#[cfg(unix)]
fn write_door_harness(
    backend: SocketAddr,
    status: BackendStatus,
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    resolver: Option<Arc<dyn KeyResolver>>,
) -> FrontDoor {
    let (_status, receiver) = tokio::sync::watch::channel(status);
    let mut state = FrontDoorState::new(backend, BackendState::Down, auth(resolver));
    state.runtime = Some(Arc::new(RuntimeState {
        mode: RunMode::Standalone,
        lease: None,
        lease_state: None,
        backend: receiver,
        backend_wait: tokio::sync::watch::channel(None).1,
        write_token: TokenSlot::default(),
        terminal_route: Default::default(),
    }));
    door(state, families, &BTreeMap::new())
}

fn loopback_peer() -> SocketAddr {
    "127.0.0.1:4000".parse().expect("loopback peer")
}

fn get(path: &str) -> Request<Body> {
    Request::get(path).body(Body::empty()).expect("get request")
}

fn upgrade_request(path: &str) -> Request<Body> {
    Request::get(path)
        .header("connection", "upgrade")
        .header("upgrade", "websocket")
        .body(Body::empty())
        .expect("upgrade request")
}

async fn send(door: &FrontDoor, request: Request<Body>, peer: SocketAddr) -> Response<Body> {
    door.handle(request, peer, false).await
}

async fn body_text(response: Response<Body>) -> String {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// A backend that answers every request with the body `backend`.
async fn stub_backend() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("stub backend");
    let addr = listener.local_addr().expect("stub backend address");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let service = service_fn(|_request: Request<Incoming>| async {
                    Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"backend"))))
                });
                let _ = server_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    addr
}

/// One request as the upstream received it.
struct Seen {
    method: Method,
    /// The path and query, byte for byte.
    uri: String,
    headers: HeaderMap,
    body: Bytes,
}

/// A backend that answers every request with the body `backend` and reports each request
/// it receives: method, path and query, headers and body bytes.
async fn capturing_backend() -> (SocketAddr, UnboundedReceiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("capturing backend");
    let addr = listener.local_addr().expect("capturing backend address");
    let (sender, received) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let sender = sender.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let sender = sender.clone();
                    async move {
                        let (parts, body) = request.into_parts();
                        let body = body
                            .collect()
                            .await
                            .map(|collected| collected.to_bytes())
                            .unwrap_or_default();
                        let uri = parts
                            .uri
                            .path_and_query()
                            .map(|path| path.as_str().to_owned())
                            .unwrap_or_default();
                        let _ = sender.send(Seen {
                            method: parts.method,
                            uri,
                            headers: parts.headers,
                            body,
                        });
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(
                            b"backend",
                        ))))
                    }
                });
                let _ = server_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, received)
}

/// The one request the upstream received since the last call. The upstream reports a
/// request before it answers, so after a proxied answer the request is already queued.
fn only_forwarded(seen: &mut UnboundedReceiver<Seen>, label: &str) -> Seen {
    let first = seen.try_recv().ok();
    let extra = seen.try_recv().is_ok();
    assert!(
        !extra,
        "{label}: the upstream received more than one request"
    );
    first.unwrap_or_else(|| panic!("{label}: the upstream received no request"))
}

fn header_text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

#[tokio::test]
async fn native_family_claims_ws_upgrade() {
    let fixture = Fixture::leak(
        WS_CLAIM,
        StatusCode::IM_A_TEAPOT,
        "ws",
        RouteBackend::Native,
    );
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [fixture];
    let state = FrontDoorState::new(common::refused_addr().await, BackendState::Down, auth(None));
    let door = door(state, &families, &BTreeMap::new());

    let response = send(&door, upgrade_request("/fixture/ws"), loopback_peer()).await;

    assert_eq!(response.status(), StatusCode::IM_A_TEAPOT);
    assert_eq!(
        response
            .headers()
            .get("x-fixture")
            .and_then(|value| value.to_str().ok()),
        Some("ws")
    );
    assert_eq!(fixture.runs(), 1);
}

#[tokio::test]
async fn proxy_family_ws_claim_is_not_consulted() {
    let fixture = Fixture::leak(WS_CLAIM, StatusCode::IM_A_TEAPOT, "ws", RouteBackend::Proxy);
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [fixture];
    let state = FrontDoorState::new(common::refused_addr().await, BackendState::Down, auth(None));
    let door = door(state, &families, &BTreeMap::new());

    let response = send(&door, upgrade_request("/fixture/ws"), loopback_peer()).await;

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(response.headers().get("x-fixture").is_none());
    assert_eq!(fixture.runs(), 0);
}

#[tokio::test]
async fn pre_auth_claim_runs_before_the_credential_check() {
    let fixture = Fixture::leak(PRE_AUTH_CLAIM, StatusCode::OK, "pre", RouteBackend::Native);
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [fixture];
    let state = FrontDoorState::new(common::refused_addr().await, BackendState::Down, auth(None));
    let door = door(state, &families, &BTreeMap::new());
    let request = Request::get("/fixture/pre")
        .header("authorization", "Bearer not-a-key")
        .body(Body::empty())
        .expect("pre-auth request");

    let response = send(&door, request, loopback_peer()).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_text(response).await, "pre");
    assert_eq!(fixture.runs(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn bypass_claim_answers_while_the_gate_refuses() {
    let fixture = Fixture::leak(BYPASS_CLAIM, StatusCode::OK, "bypass", RouteBackend::Native);
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [fixture];
    let door = write_door_harness(
        common::refused_addr().await,
        BackendStatus::Refused {
            reason: "fixture refusal".into(),
        },
        &families,
        None,
    );

    let response = send(&door, get("/fixture/bypass"), loopback_peer()).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_text(response).await, "bypass");
    assert_eq!(fixture.runs(), 1);
}

#[tokio::test]
async fn after_claim_waits_for_authenticate() {
    let fixture = Fixture::leak(AFTER_CLAIM, StatusCode::OK, "after", RouteBackend::Native);
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [fixture];
    let state = FrontDoorState::new(common::refused_addr().await, BackendState::Down, auth(None));
    let door = door(state, &families, &BTreeMap::new());
    // A bare Authorization word that names no bearer is refused by authentication itself.
    let request = Request::get("/fixture/after")
        .header("authorization", "Token")
        .body(Body::empty())
        .expect("refused authorization request");

    let response = send(&door, request, loopback_peer()).await;

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(fixture.runs(), 0);
}

#[tokio::test]
async fn claimed_row_leaves_other_methods_proxied() {
    let backend = stub_backend().await;
    let fixture = Fixture::leak(GET_CLAIM, StatusCode::OK, "get", RouteBackend::Native);
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [fixture];
    let state = FrontDoorState::new(backend, BackendState::Down, auth(None));
    let door = door(state, &families, &BTreeMap::new());

    let claimed = send(&door, get("/fixture/get"), loopback_peer()).await;
    assert_eq!(claimed.status(), StatusCode::OK);
    assert_eq!(body_text(claimed).await, "get");

    let proxied = send(
        &door,
        Request::post("/fixture/get")
            .body(Body::empty())
            .expect("post request"),
        loopback_peer(),
    )
    .await;
    assert_eq!(proxied.status(), StatusCode::OK);
    assert_eq!(body_text(proxied).await, "backend");
    assert_eq!(fixture.runs(), 1);
}

#[tokio::test]
async fn loopback_only_claim_refuses_remote_peer() {
    let fixture = Fixture::leak(
        LOOPBACK_CLAIM,
        StatusCode::OK,
        "loopback",
        RouteBackend::Native,
    );
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [fixture];
    let state = FrontDoorState::new(common::refused_addr().await, BackendState::Down, auth(None));
    let door = door(state, &families, &BTreeMap::new());

    let remote: SocketAddr = "192.0.2.1:4000".parse().expect("remote peer");
    let refused = send(&door, get("/fixture/loopback"), remote).await;
    assert_eq!(refused.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_text(refused).await, r#"{"error":"not_found"}"#);
    assert_eq!(fixture.runs(), 0);

    let mapped = SocketAddr::new(
        Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0x7f00, 0x0001).into(),
        4000,
    );
    for peer in [loopback_peer(), mapped] {
        let response = send(&door, get("/fixture/loopback"), peer).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_text(response).await, "loopback");
    }
    assert_eq!(fixture.runs(), 2);
}

#[tokio::test]
async fn equal_specificity_claims_go_to_the_lower_start_rank() {
    let state = FrontDoorState::new(common::refused_addr().await, BackendState::Down, auth(None));

    // Equal ranks keep list order.
    let first = Ranked::leak("first", 1, TIE_CLAIM);
    let second = Ranked::leak("second", 1, TIE_CLAIM);
    let families: [&'static dyn RouteFamily<FrontDoorState>; 2] = [first, second];
    let table = RouteTable::new(&families, &BTreeMap::new(), &state);
    assert_eq!(
        table.claim_owner(&Method::GET, "/fixture/tie", false),
        Some("first")
    );

    // A more specific row wins even when its family starts later.
    let segment = Ranked::leak("segment", 0, TIE_SEGMENT_CLAIM);
    let exact = Ranked::leak("exact", 3, TIE_CLAIM);
    let families: [&'static dyn RouteFamily<FrontDoorState>; 2] = [segment, exact];
    let table = RouteTable::new(&families, &BTreeMap::new(), &state);
    assert_eq!(
        table.claim_owner(&Method::GET, "/fixture/tie", false),
        Some("exact")
    );

    // At equal specificity the lower rank wins. The later-starting family is listed
    // first, so list order alone would pick it.
    let late = Ranked::leak("late", 2, TIE_CLAIM);
    let early = Ranked::leak("early", 1, TIE_CLAIM);
    let families: [&'static dyn RouteFamily<FrontDoorState>; 2] = [late, early];
    let table = RouteTable::new(&families, &BTreeMap::new(), &state);
    assert_eq!(
        table.claim_owner(&Method::GET, "/fixture/tie", false),
        Some("early")
    );

    let door = door(state, &families, &BTreeMap::new());
    let response = send(&door, get("/fixture/tie"), loopback_peer()).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_text(response).await, "early");
    assert_eq!((early.runs(), late.runs()), (1, 0));
}

#[tokio::test]
async fn a_fixed_surface_keeps_an_equal_specificity_claim_from_a_later_rank() {
    let twin = Ranked::leak("machines_twin", 1, MACHINES_TWIN_CLAIM);
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [twin];
    let state = FrontDoorState::new(common::refused_addr().await, BackendState::Down, auth(None));
    let table = RouteTable::new(&families, &BTreeMap::new(), &state);

    // Supplied families precede the fixed surfaces in the table, so list order alone would
    // hand the machines path to the twin. The machines surface starts at rank 0.
    assert_eq!(
        table.claim_owner(&Method::GET, "/api/machines", false),
        Some("machines")
    );
    assert_eq!(
        table.claim_owner(&Method::GET, "/api/machines/m-1", false),
        Some("machines")
    );
}

#[test]
fn registry_file_lists_one_family_per_line_alphabetically() {
    let home = Path::new("/nonexistent/gobby-home");
    let selected: Vec<&str> = selectable(None, home)
        .iter()
        .map(|family| family.name())
        .collect();
    assert_eq!(
        selected,
        [
            "agents",
            "ai",
            "ai-embedding-switch",
            "attention",
            "auth",
            "admin_lifecycle",
            "chat",
            "checkouts",
            "communications",
            "cron",
            "code_index",
            "health",
            "hooks",
            "memory",
            "nodehub",
            "obs",
            "feedback",
            "pipelines",
            "projects",
            "providers",
            "rules",
            "runtime_signed",
            "sessions",
            "skills",
            "source_control",
            "startup_progress",
            "tasks",
            "templates",
            "terminal_ws",
            "voice",
            "webhooks",
            "mcp-bridge",
            "mcp-operations",
            "mcp-registry",
            "ui",
        ]
    );

    let mut ranked: Vec<(u8, usize, &str)> = FAMILIES
        .iter()
        .enumerate()
        .map(|(index, family)| (family.start_rank(), index, family.name()))
        .collect();
    ranked.sort_by_key(|(rank, index, _)| (*rank, *index));
    let ranked: Vec<&str> = ranked.into_iter().map(|(_, _, name)| name).collect();
    assert_eq!(
        selected, ranked,
        "selection is start_rank, then registry order"
    );

    let surface_names: Vec<&str> = surfaces().iter().map(|family| family.name()).collect();
    let expected: Vec<&str> = if cfg!(unix) {
        vec![
            "lease_admin",
            "machines",
            "node_channel",
            "node_internal",
            "runtime_challenge",
            "terminal_write",
            "ws_bridge",
            "ws_native",
        ]
    } else {
        vec![
            "machines",
            "node_channel",
            "node_internal",
            "runtime_challenge",
            "ws_bridge",
            "ws_native",
        ]
    };
    assert_eq!(surface_names, expected);

    let source = include_str!("../src/front_door/registry.rs");
    let block = source
        .split("pub static FAMILIES")
        .nth(1)
        .and_then(|rest| rest.split("];").next())
        .unwrap_or_default();
    let entries: Vec<&str> = block
        .lines()
        .map(str::trim)
        .filter(|line| line.starts_with('&'))
        .collect();
    assert_eq!(
        entries.len(),
        FAMILIES.len(),
        "one family per line in FAMILIES"
    );
    let mut sorted = entries.clone();
    sorted.sort_unstable();
    assert_eq!(entries, sorted, "FAMILIES is alphabetical");
}

/// Pin preflight ownership at the registered route prefixes and the complete Tasks
/// family. Update this inventory when a family changes `preflight_owned`.
#[test]
fn route_table_preflight_inventory_matches_owned_paths() {
    let methods: Vec<Method> = [
        "DELETE", "GET", "HEAD", "OPTIONS", "PATCH", "POST", "PUT", "QUERY",
    ]
    .into_iter()
    .map(|method| Method::from_bytes(method.as_bytes()).expect("a method"))
    .collect();
    let mut owning: Vec<(&str, String, &str)> = Vec::new();
    for family in FAMILIES.iter().copied().chain(surfaces()) {
        let claimed = family.route_claims().iter().map(|claim| match claim.path {
            PathMatch::Exact(path)
            | PathMatch::Segment(path)
            | PathMatch::RawPrefix(path)
            | PathMatch::Template(path) => path,
            PathMatch::Any | PathMatch::AnyExcept(_) => "/",
        });
        for path in family.prefixes().iter().copied().chain(claimed) {
            for method in &methods {
                if family.preflight_owned(method, path) {
                    owning.push((family.name(), method.to_string(), path));
                }
            }
        }
    }
    assert_eq!(
        owning,
        [
            ("rules", "GET".to_owned(), "/api/rules"),
            ("rules", "GET".to_owned(), "/api/variables"),
            ("skills", "GET".to_owned(), "/api/skills"),
            ("skills", "POST".to_owned(), "/api/skills"),
            ("tasks", "GET".to_owned(), "/api/tasks"),
            ("tasks", "HEAD".to_owned(), "/api/tasks"),
            ("tasks", "OPTIONS".to_owned(), "/api/tasks"),
            ("tasks", "POST".to_owned(), "/api/tasks"),
        ]
    );

    let tasks: &dyn RouteFamily<FrontDoorState> = &gobby_tasks::family::TASKS;
    for (method, path, expected) in [
        (Method::POST, "/api/tasks", true),
        (Method::POST, "/api/tasks/1/close", true),
        (Method::PUT, "/api/tasks/1/close", false),
        (Method::POST, "/api/tasks/1/claim", false),
    ] {
        assert_eq!(
            tasks.preflight_owned(&method, path),
            expected,
            "{method} {path}"
        );
    }
}

/// Only the families answering a route Python serves to a caller a class B cookie
/// confines declare a browser scope; every other registered family refuses that caller on
/// all of its routes. A family that serves a confined caller overrides `browser_scope` and
/// changes this list in the same commit.
#[test]
fn only_families_serving_a_confined_caller_declare_a_browser_scope() {
    let scoped: Vec<&str> = FAMILIES
        .iter()
        .copied()
        .chain(surfaces())
        .filter(|family| family.browser_scope().is_some())
        .map(|family| family.name())
        .collect();
    assert_eq!(
        scoped,
        [
            "attention",
            "auth",
            "communications",
            "cron",
            "code_index",
            "health",
            "memory",
            "obs",
            "feedback",
            "pipelines",
            "projects",
            "providers",
            "rules",
            "sessions",
            "skills",
            "source_control",
            "tasks",
            "ui",
            // #26014 Voice plan, HTTP admission / machine class (line 151):
            // confined browsers can read the global status.
            "voice",
            "webhooks",
            "ws_native"
        ]
    );
}

#[test]
fn families_list_holds_no_surface() {
    let names: Vec<&str> = FAMILIES.iter().map(|family| family.name()).collect();
    assert_eq!(
        names,
        [
            "agents",
            "ai",
            "ai-embedding-switch",
            "attention",
            "auth",
            "admin_lifecycle",
            "chat",
            "checkouts",
            "communications",
            "cron",
            "code_index",
            "health",
            "hooks",
            "memory",
            "nodehub",
            "obs",
            "feedback",
            "pipelines",
            "projects",
            "providers",
            "rules",
            "runtime_signed",
            "sessions",
            "skills",
            "source_control",
            "startup_progress",
            "tasks",
            "templates",
            "terminal_ws",
            "ui",
            "voice",
            "webhooks",
            "mcp-bridge",
            "mcp-operations",
            "mcp-registry",
        ]
    );
}

#[tokio::test]
async fn eight_surfaces_are_registered_families() {
    let state = FrontDoorState::new(common::refused_addr().await, BackendState::Down, auth(None));
    let table = RouteTable::new(FAMILIES, &BTreeMap::new(), &state);
    let mut cases: Vec<(Method, &str, bool, &str)> = vec![
        (Method::GET, "/_gobby/ws/bind", false, "ws_bridge"),
        (
            Method::POST,
            "/api/internal/nodes/x",
            false,
            "node_internal",
        ),
        (
            Method::POST,
            "/api/runtime/handshake/challenge",
            false,
            "runtime_challenge",
        ),
        (Method::GET, "/api/nodes/channel", false, "node_channel"),
        (Method::GET, "/api/machines", false, "machines"),
        (Method::GET, "/ws", true, "ws_native"),
    ];
    if cfg!(unix) {
        cases.push((
            Method::POST,
            "/api/internal/terminals/write",
            false,
            "terminal_write",
        ));
        cases.push((Method::GET, "/api/admin/lease/status", false, "lease_admin"));
    }
    for (method, path, upgrade, name) in cases {
        assert_eq!(
            table.claim_owner(&method, path, upgrade),
            Some(name),
            "{method} {path}"
        );
    }
}

#[test]
fn front_door_handle_has_no_hand_wired_surface() {
    let source = include_str!("../src/front_door/mod.rs");
    // The Node door arm keeps its own branches and ends at its relay forward. Every line
    // after that arm is the backend door, which must not wire a surface directly.
    let (_, backend_door) = source
        .split_once("node.relay.forward(request).await")
        .expect("node door arm");
    for call in [
        "publish::handle(",
        "terminal_api::handle(",
        "lease::admin_api::handle(",
        "internal_api::handle(",
        "challenge::answer(",
        "nodes::channel::handle(",
        "machines_api::handle(",
        "native_ws.accept(",
    ] {
        assert!(
            !backend_door.contains(call),
            "the backend door still calls {call} directly"
        );
    }
}

#[test]
fn identity_header_names_agree() {
    let written: Vec<&str> = authenticated_headers().collect();

    let mut expected: Vec<&str> = IDENTITY_ENTRY_HEADERS.to_vec();
    expected.push("x-gobby-front-door");
    assert_eq!(
        written, expected,
        "authentication writes the identity headers the entry strip removes, then the proof"
    );
}

#[tokio::test]
async fn listener_door_keeps_machines_before_any_upgrade() {
    let mut state =
        FrontDoorState::new(common::refused_addr().await, BackendState::Down, auth(None));
    state.ws_listener = true;
    let door = door(state, FAMILIES, &BTreeMap::new());

    let plain = send(&door, get("/api/machines"), loopback_peer()).await;
    let plain_status = plain.status();
    let plain_body = body_text(plain).await;
    assert_ne!(plain_status, StatusCode::UPGRADE_REQUIRED);

    let upgraded = send(&door, upgrade_request("/api/machines"), loopback_peer()).await;
    assert_eq!(upgraded.status(), plain_status);
    assert_eq!(body_text(upgraded).await, plain_body);
}

#[test]
fn health_is_a_registry_family() {
    let home = Path::new("/nonexistent/gobby-home");
    let health = selectable(None, home)
        .into_iter()
        .find(|family| family.name() == "health");
    assert!(health.is_some(), "health is not a registry family");
    if let Some(health) = health {
        assert!(health.prefixes().contains(&"/api/health"));
        assert_eq!(health.default_backend(), RouteBackend::Proxy);
    }
}

#[tokio::test]
async fn surface_claim_ignores_a_proxy_route() {
    let state = FrontDoorState::new(common::refused_addr().await, BackendState::Down, auth(None));
    let routes = BTreeMap::from([("machines".to_owned(), RouteBackend::Proxy)]);
    let table = RouteTable::new(FAMILIES, &routes, &state);
    assert_eq!(
        table.claim_owner(&Method::GET, "/api/machines", false),
        Some("machines")
    );
}

#[tokio::test]
async fn fixed_surface_names_in_routes_do_not_change_answers() {
    let mut answers = Vec::new();
    for backend in [
        RouteBackend::Native,
        RouteBackend::Compare,
        RouteBackend::Proxy,
    ] {
        let routes = BTreeMap::from([
            ("machines".to_owned(), backend),
            ("ws_bridge".to_owned(), backend),
        ]);
        let state =
            FrontDoorState::new(common::refused_addr().await, BackendState::Down, auth(None));
        let door = door(state, FAMILIES, &routes);
        let response = send(&door, get("/api/machines"), loopback_peer()).await;
        let status = response.status();
        answers.push((status, body_text(response).await));

        let unimplemented = unimplemented_families(FAMILIES, &routes);
        assert_eq!(
            unimplemented.contains(&"machines".to_owned()),
            backend != RouteBackend::Proxy,
            "unimplemented names for {backend:?}"
        );
    }
    assert!(
        answers.windows(2).all(|pair| pair[0] == pair[1]),
        "the machines answer changed with the routes map: {answers:?}"
    );
}

#[tokio::test]
async fn terminal_relay_stays_splice_for_unclaimed_upgrades() {
    let refused_state =
        FrontDoorState::new(common::refused_addr().await, BackendState::Down, auth(None));
    let refused_door = door(refused_state, FAMILIES, &BTreeMap::new());
    let refused = send(
        &refused_door,
        upgrade_request("/api/terminals/ws"),
        loopback_peer(),
    )
    .await;
    assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        body_text(refused)
            .await
            .contains(r#""status":"unavailable""#)
    );

    // A reachable backend answers the upgrade itself, which shows the request was spliced.
    let state = FrontDoorState::new(stub_backend().await, BackendState::Down, auth(None));
    let door = door(state, FAMILIES, &BTreeMap::new());
    let spliced = send(&door, upgrade_request("/api/terminals/ws"), loopback_peer()).await;
    assert_eq!(spliced.status(), StatusCode::OK);
    assert_eq!(body_text(spliced).await, "backend");
}

#[tokio::test]
async fn encoded_spelling_of_a_claimed_path_is_served_as_its_plain_spelling() {
    let state = FrontDoorState::new(stub_backend().await, BackendState::Down, auth(None));
    let door = door(state, FAMILIES, &BTreeMap::new());

    let mut actual = Vec::new();
    for target in [
        "/api/runtime/handshake/challenge",
        "/api/runtime/handshake/%63hallenge",
    ] {
        let response = send(
            &door,
            Request::post(target)
                .body(Body::empty())
                .expect("challenge request"),
            loopback_peer(),
        )
        .await;
        let status = response.status();
        actual.push((target, status, body_text(response).await));
    }
    // The challenge handler refuses an empty body itself, under either spelling; neither is
    // proxied, as Python routes the decoded path to the same handler.
    let refused = r#"{"detail":"invalid challenge request"}"#.to_owned();
    assert_eq!(
        actual,
        [
            (
                "/api/runtime/handshake/challenge",
                StatusCode::BAD_REQUEST,
                refused.clone()
            ),
            (
                "/api/runtime/handshake/%63hallenge",
                StatusCode::BAD_REQUEST,
                refused
            ),
        ]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn lease_admin_wrong_method_keeps_the_handler_answer() {
    let door = write_door_harness(
        common::refused_addr().await,
        BackendStatus::Standby,
        FAMILIES,
        Some(Arc::new(FixedKey)),
    );
    let keyed = format!("Bearer {}", common::channel::KEY);

    // A request with no credential on a protected path is refused by admission before the
    // handler runs, with Python's login guidance.
    let headerless = send(&door, get("/api/admin/lease/promote"), loopback_peer()).await;
    assert_eq!(headerless.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        body_text(headerless).await,
        serde_json::json!({
            "error": gobby_core::admission::LOGIN_GUIDANCE,
            "code": "missing_auth",
        })
        .to_string()
    );

    for method in [Method::POST, Method::GET] {
        let request = Request::builder()
            .method(method.clone())
            .uri("/api/admin/lease/status")
            .header("authorization", keyed.as_str())
            .body(Body::empty())
            .expect("keyed lease request");
        let response = send(&door, request, loopback_peer()).await;
        assert_ne!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{method} must not answer as a standby refusal"
        );
        assert_eq!(response.status(), StatusCode::CONFLICT, "{method}");
        assert!(body_text(response).await.contains("no singleton lease"));
    }

    // With a lease held, the handler's method switch answers. A POST to the status route is
    // refused before any database access, so the lease needs only a pool that is never dialed.
    let pool = Pool::build(
        "postgresql://gobby@127.0.0.1:1/unused",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-family-seam".into(),
            acquire_timeout: std::time::Duration::from_secs(1),
        },
    )
    .expect("lazy pool");
    let lease = ActiveDaemonLease::new(
        Arc::new(pool),
        "family-seam",
        "family-seam-token",
        RunMode::Hub,
    )
    .expect("lease");
    let lease_state = Some(lease.subscribe());
    let (_status, backend) = tokio::sync::watch::channel(BackendStatus::Standby);
    let runtime = Arc::new(RuntimeState {
        mode: RunMode::Hub,
        lease: Some(Arc::new(NamedLock::new(lease))),
        lease_state,
        backend,
        backend_wait: tokio::sync::watch::channel(None).1,
        write_token: TokenSlot::default(),
        terminal_route: Default::default(),
    });
    let mut state = FrontDoorState::new(
        common::refused_addr().await,
        BackendState::Down,
        auth(Some(Arc::new(FixedKey))),
    );
    state.runtime = Some(runtime);
    let table = RouteTable::new(FAMILIES, &BTreeMap::new(), &state);
    let leased = FrontDoor::new(state, table);
    let wrong_method = Request::post("/api/admin/lease/status")
        .header("authorization", keyed.as_str())
        .body(Body::empty())
        .expect("keyed post");
    let response = send(&leased, wrong_method, loopback_peer()).await;
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        body_text(response).await,
        r#"{"detail":"method not allowed"}"#
    );
}

static CALLER_CLAIM: &[RouteClaim] = &[RouteClaim {
    method: None,
    path: PathMatch::Exact("/fixture/caller"),
    gate: Gate::AfterRefusal,
    credential: Credential::AfterAuthenticate,
    peer: PeerRule::Any,
    kind: Kind::Any,
}];

/// A Native family whose authenticated row answers `<caller>|<header>`: the user the
/// context reads from the request, or `none`, and the user-id header the handler sees.
struct CallerEcho {
    runs: AtomicUsize,
}

impl CallerEcho {
    fn leak() -> &'static CallerEcho {
        Box::leak(Box::new(CallerEcho {
            runs: AtomicUsize::new(0),
        }))
    }
}

impl RouteFamily<FrontDoorState> for CallerEcho {
    fn name(&self) -> &'static str {
        "caller_echo"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        CALLER_CLAIM
    }

    fn serve_claim<'a>(
        &'a self,
        state: &'a FrontDoorState,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        let (parts, _body) = request.into_parts();
        let caller = state
            .context
            .caller(&parts)
            .map_or_else(|| "none".to_owned(), |caller| caller.user_id);
        let header = parts
            .headers
            .get("x-gobby-user-id")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        Box::pin(async move { Err(Response::new(Body::from(format!("{caller}|{header}")))) })
    }
}

#[cfg(unix)]
#[tokio::test]
async fn caller_identity_reaches_authenticated_claims_only() {
    assert!(
        gobby_core::api_key_format::parse(common::channel::KEY).is_some(),
        "the fixture key is a checksum-valid API key"
    );
    let echo = CallerEcho::leak();
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [echo];
    let door = write_door_harness(
        common::refused_addr().await,
        BackendStatus::Standby,
        &families,
        Some(Arc::new(FixedKey)),
    );
    let request = Request::get("/fixture/caller")
        .header("authorization", format!("Bearer {}", common::channel::KEY))
        .body(Body::empty())
        .expect("keyed caller request");

    let response = send(&door, request, loopback_peer()).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_text(response).await, "user-1|user-1");
    assert_eq!(echo.runs.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn after_authenticate_handler_sees_no_caller_for_headerless() {
    let echo = CallerEcho::leak();
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [echo];
    let state = FrontDoorState::new(common::refused_addr().await, BackendState::Down, auth(None));
    let door = door(state, &families, &BTreeMap::new());

    let response = send(&door, get("/fixture/caller"), loopback_peer()).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_text(response).await, "none|");
    assert_eq!(echo.runs.load(Ordering::SeqCst), 1);
}

#[derive(Debug)]
struct SubscriberGone;

#[tokio::test]
async fn broker_publisher_delivers_to_a_subscriber() {
    let broker = BroadcastBroker::default();
    let (tx, mut received) = tokio::sync::mpsc::unbounded_channel::<Message>();
    let sink = futures_util::sink::unfold(tx, |tx, message: Message| async move {
        tx.send(message).map_err(|_| SubscriberGone)?;
        Ok::<_, SubscriberGone>(tx)
    });
    let _registration = broker
        .register(
            ConnectionId::new(1),
            EntryMode::Browser,
            false,
            Box::pin(sink),
            || {},
        )
        .expect("a fresh connection registers");
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let ctx = FamilyContext::new(ContextParts {
        publisher: Arc::new(BroadcastBrokerPublisher::new(broker.clone())),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: std::path::PathBuf::new(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions: Extensions::new(),
    });

    let published = ctx
        .publisher()
        .publish_frames(&json!({"type": "fixture_event"}), vec!["frame-1".into()]);

    assert_eq!(published, Ok(()));
    let frame = tokio::time::timeout(std::time::Duration::from_secs(1), received.recv())
        .await
        .ok()
        .flatten();
    assert_eq!(frame, Some(Message::text("frame-1")));
}

#[test]
fn activation_plan_excludes_surfaces() {
    let home = Path::new("/nonexistent/gobby-home");
    let families = selectable(None, home);

    let defaults = activation_plan(&families, &BTreeMap::new());
    let resolved: Vec<(&str, RouteBackend)> = defaults
        .iter()
        .map(|entry| (entry.family.name(), entry.backend))
        .collect();
    let expected: Vec<(&str, RouteBackend)> = families
        .iter()
        .map(|family| (family.name(), family.default_backend()))
        .collect();
    assert_eq!(
        resolved, expected,
        "each family once, at its default backend"
    );
    let names: Vec<&str> = resolved.iter().map(|(name, _)| *name).collect();
    assert_eq!(
        names,
        [
            "agents",
            "ai",
            "ai-embedding-switch",
            "attention",
            "auth",
            "admin_lifecycle",
            "chat",
            "checkouts",
            "communications",
            "cron",
            "code_index",
            "health",
            "hooks",
            "memory",
            "nodehub",
            "obs",
            "feedback",
            "pipelines",
            "projects",
            "providers",
            "rules",
            "runtime_signed",
            "sessions",
            "skills",
            "source_control",
            "startup_progress",
            "tasks",
            "templates",
            "terminal_ws",
            "voice",
            "webhooks",
            "mcp-bridge",
            "mcp-operations",
            "mcp-registry",
            "ui",
        ],
        "no surface is activated"
    );

    let routes = BTreeMap::from([("health".to_owned(), RouteBackend::Native)]);
    let routed = activation_plan(&families, &routes);
    let health = routed
        .iter()
        .find(|entry| entry.family.name() == "health")
        .map(|entry| entry.backend);
    assert_eq!(
        health,
        Some(RouteBackend::Native),
        "a route entry decides the backend"
    );
}

/// Paths under the Projects prefixes whose GET no row claims. A row claims every GET at and
/// below `/api/projects`, so that prefix has none.
const PROJECT_PATHS: [&str; 2] = ["/api/files/x", "/api/chat/attachments"];

fn family_names(families: &[&'static dyn RouteFamily<FrontDoorState>]) -> Vec<&'static str> {
    families.iter().map(|family| family.name()).collect()
}

#[tokio::test]
async fn composition_preserves_startup() {
    let home = Path::new("/nonexistent/gobby-home");
    let families = selectable(None, home);
    assert_eq!(
        family_names(&families),
        [
            "agents",
            "ai",
            "ai-embedding-switch",
            "attention",
            "auth",
            "admin_lifecycle",
            "chat",
            "checkouts",
            "communications",
            "cron",
            "code_index",
            "health",
            "hooks",
            "memory",
            "nodehub",
            "obs",
            "feedback",
            "pipelines",
            "projects",
            "providers",
            "rules",
            "runtime_signed",
            "sessions",
            "skills",
            "source_control",
            "startup_progress",
            "tasks",
            "templates",
            "terminal_ws",
            "voice",
            "webhooks",
            "mcp-bridge",
            "mcp-operations",
            "mcp-registry",
            "ui",
        ],
        "projects sits at its sorted place without a pool"
    );
    #[cfg(unix)]
    {
        // A pool that is never dialed: selection only carries it.
        let pool = Arc::new(
            Pool::build(
                "postgresql://gobby@127.0.0.1:1/unused",
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-family-seam".into(),
                    acquire_timeout: std::time::Duration::from_secs(1),
                },
            )
            .expect("lazy pool"),
        );
        assert_eq!(
            family_names(&selectable(Some(&pool), home)),
            [
                "agents",
                "ai",
                "ai-embedding-switch",
                "attention",
                "auth",
                "admin_lifecycle",
                "chat",
                "checkouts",
                "communications",
                "cron",
                "code_index",
                "health",
                "hooks",
                "memory",
                "nodehub",
                "obs",
                "feedback",
                "pipelines",
                "projects",
                "providers",
                "rules",
                "runtime_signed",
                "sessions",
                "skills",
                "source_control",
                "startup_progress",
                "tasks",
                "templates",
                "terminal_ws",
                "voice",
                "webhooks",
                "mcp-bridge",
                "mcp-operations",
                "mcp-registry",
                "runtime",
                // G3 gives UiFamily the maximum start_rank.
                "ui",
            ],
            "projects sits at its sorted place with a pool"
        );
    }

    let existing: Vec<(&str, RouteBackend)> = families
        .iter()
        .filter(|family| family.name() != "projects")
        .map(|family| (family.name(), family.default_backend()))
        .collect();
    let state = FrontDoorState::new(common::refused_addr().await, BackendState::Down, auth(None));
    for (routes, expected) in [
        (BTreeMap::new(), RouteBackend::Proxy),
        (
            BTreeMap::from([("projects".to_owned(), RouteBackend::Native)]),
            RouteBackend::Native,
        ),
        (
            BTreeMap::from([("projects".to_owned(), RouteBackend::Compare)]),
            RouteBackend::Compare,
        ),
    ] {
        let resolved: Vec<(&str, RouteBackend)> = activation_plan(&families, &routes)
            .iter()
            .map(|entry| (entry.family.name(), entry.backend))
            .collect();
        let projects: Vec<RouteBackend> = resolved
            .iter()
            .filter(|(name, _)| *name == "projects")
            .map(|(_, backend)| *backend)
            .collect();
        assert_eq!(projects, [expected], "projects resolves to {expected:?}");
        let others: Vec<(&str, RouteBackend)> = resolved
            .iter()
            .filter(|(name, _)| *name != "projects")
            .copied()
            .collect();
        assert_eq!(
            others, existing,
            "the existing families keep their backends and order"
        );
        assert_eq!(
            unimplemented_families(&families, &routes),
            Vec::<String>::new(),
            "a projects route names an implemented family"
        );
        let table = RouteTable::new(&families, &routes, &state);
        for path in PROJECT_PATHS {
            assert_eq!(
                table.claim_owner(&Method::GET, path, false),
                None,
                "{expected:?}: no claim row answers {path}"
            );
        }
    }

    let proxied: Vec<_> = activation_plan(&families, &BTreeMap::new())
        .into_iter()
        .filter(|entry| entry.family.name() == "projects")
        .collect();
    assert_eq!(
        proxied
            .iter()
            .map(|entry| entry.backend)
            .collect::<Vec<_>>(),
        [RouteBackend::Proxy],
        "the default plan holds one Proxy projects entry"
    );
    assert_eq!(
        start_families(
            &proxied,
            &FamilyContext::unconfigured(),
            std::time::Duration::from_secs(1)
        )
        .await,
        Ok(StartReport::default()),
        "a Proxy projects entry runs no start hook"
    );
    assert!(
        gobby_projects::PROJECTS.services().is_none(),
        "the projects start hook did not run, so its services stay unset"
    );
}

#[tokio::test]
async fn projects_paths_forward_unchanged() {
    let json_body = br#"{"name":"proj1","settings":{"x":" "}}"#;
    for backend in [
        RouteBackend::Proxy,
        RouteBackend::Native,
        RouteBackend::Compare,
    ] {
        let (upstream, mut seen) = capturing_backend().await;
        let routes = BTreeMap::from([("projects".to_owned(), backend)]);
        let state = FrontDoorState::new(upstream, BackendState::Down, auth(None));
        let door = door(state, FAMILIES, &routes);

        for path in PROJECT_PATHS {
            let uri = format!("{path}?expand=1&x=%20");
            let label = format!("{backend:?} GET {uri}");
            let request = Request::get(uri.as_str())
                .header("x-proj1-probe", "a")
                .body(Body::empty())
                .expect("probe request");
            let response = send(&door, request, loopback_peer()).await;
            assert_eq!(response.status(), StatusCode::OK, "{label}");
            assert_eq!(body_text(response).await, "backend", "{label}");
            let got = only_forwarded(&mut seen, &label);
            assert_eq!(got.method, Method::GET, "{label}");
            assert_eq!(got.uri, uri, "{label}: path and query");
            assert_eq!(
                header_text(&got.headers, "x-proj1-probe"),
                Some("a"),
                "{label}"
            );
            assert!(got.body.is_empty(), "{label}: no body");
        }

        for path in ["/api/projects", "/api/files/x", "/api/chat/attachments/y"] {
            let label = format!("{backend:?} POST {path}");
            let request = Request::post(path)
                .header("x-proj1-probe", "a")
                .header("content-type", "application/json")
                .body(Body::from(json_body.as_slice()))
                .expect("json request");
            let response = send(&door, request, loopback_peer()).await;
            assert_eq!(response.status(), StatusCode::OK, "{label}");
            assert_eq!(body_text(response).await, "backend", "{label}");
            let got = only_forwarded(&mut seen, &label);
            assert_eq!(got.method, Method::POST, "{label}");
            assert_eq!(got.uri, path, "{label}: path");
            assert_eq!(
                header_text(&got.headers, "x-proj1-probe"),
                Some("a"),
                "{label}"
            );
            assert_eq!(
                header_text(&got.headers, "content-type"),
                Some("application/json"),
                "{label}"
            );
            assert_eq!(
                got.body.as_ref(),
                json_body.as_slice(),
                "{label}: body bytes"
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn node_door_relays_project_paths() {
    let (hub, mut seen) = capturing_backend().await;
    let home = tempfile::tempdir().expect("node home");
    let path = common::channel::write_bootstrap(home.path(), &format!("http://{hub}"), None, None);
    let bootstrap =
        parse_hub_database_bootstrap(&std::fs::read_to_string(&path).expect("read node"))
            .expect("parse node")
            .expect("node config");
    let (services, _claim) = NodeServices::prepare(&bootstrap, &path, home.path())
        .expect("prepare node")
        .expect("node claim");
    let node = FrontDoor::node(services, false);

    let response = send(&node, get("/api/projects"), loopback_peer()).await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_text(response).await, "backend", "the hub answered");
    let got = only_forwarded(&mut seen, "node GET /api/projects");
    assert_eq!(got.method, Method::GET);
    assert_eq!(
        got.uri, "/api/projects",
        "the relay forwards the project path"
    );
}

/// The source text before a file's inline test module.
fn production_text(source: &str) -> &str {
    source
        .split_once("\n#[cfg(test)]\nmod tests {")
        .map_or(source, |(production, _)| production)
}

#[test]
fn serve_builds_families_through_the_registry_and_shares_the_pool() {
    // serve.rs builds the shared pool and runs the families' before_bind; serve/ai.rs builds
    // the registry's selectable families from that pool.
    let serve = [
        production_text(include_str!("../src/serve.rs")),
        production_text(include_str!("../src/serve/start.rs")),
        production_text(include_str!("../src/serve/ai.rs")),
    ]
    .concat();

    for call in ["build_serve_pool(", "before_bind(", "selectable("] {
        assert!(
            serve.contains(call),
            "serve.rs and serve/ai.rs do not call {call}"
        );
    }
    let diagnostics = production_text(include_str!("../src/startup/diagnostics.rs"));
    assert!(
        diagnostics.contains("native_pools::build_serve("),
        "startup diagnostics does not build the shared serve pool"
    );
    let sequence = production_text(include_str!("../src/startup/sequence.rs"));
    assert!(
        sequence.contains("family_start::prepare("),
        "the start sequence does not run the family start hooks"
    );
    assert_eq!(
        serve.matches("selectable(").count(),
        1,
        "serve.rs builds its family list once"
    );
    for gone in ["families.push", "RuntimeFamily::new"] {
        assert!(
            !serve.contains(gone),
            "serve.rs still composes families with {gone}"
        );
    }
}

/// A source check: no test can read the context a running serve builds. Serve binds the
/// observations once, through the hook door's one composition.
#[test]
fn serve_binds_the_production_codex_observations_once() {
    let serve = [
        production_text(include_str!("../src/serve.rs")),
        production_text(include_str!("../src/serve/start.rs")),
        production_text(include_str!("../src/serve/mcp_runtime.rs")),
    ]
    .concat();
    let door = production_text(include_str!("../src/serve/hook_door.rs"));
    let composition = production_text(include_str!(
        "../src/front_door/hook_runtime/hook_extensions.rs"
    ));

    assert_eq!(serve.matches("session_codex_observations(").count(), 0);
    assert_eq!(serve.matches("hook_door::install(").count(), 1);
    assert_eq!(door.matches("hook_extensions_with_backend(").count(), 1);
    assert_eq!(
        composition.matches("session_codex_observations(").count(),
        1
    );
    // The once-only bind lives where the door composes: one insert of the observations port.
    assert_eq!(
        composition
            .matches("extensions.insert(session_codex_observations(")
            .count(),
        1
    );
}

/// The door's rule pass lends the hub's path facts, so path-helper conditions evaluate
/// instead of failing closed as an unavailable reader. The composition is the only
/// production construction of the policy seams.
#[test]
fn the_door_composition_lends_the_hub_path_facts() {
    let composition = production_text(include_str!(
        "../src/front_door/hook_runtime/hook_extensions.rs"
    ));
    assert_eq!(composition.matches("PolicySeams {").count(), 1);
    assert_eq!(
        composition.matches("hub_paths: None").count(),
        0,
        "the production seams lend no path host"
    );
    assert_eq!(
        composition.matches("HubPathFacts::from_process()").count(),
        1,
        "the production seams read the hub's path facts once"
    );
}

/// A normal host resolves its path facts. Absent facts keep the seams without a host, which
/// fails path helpers closed.
#[cfg(unix)]
#[test]
fn a_normal_host_resolves_its_path_facts() {
    use gobby_daemon::front_door::hook_runtime::path_host::HubPathFacts;
    assert!(HubPathFacts::from_process().is_some());
}

#[test]
fn worker_form_binds_before_the_supervisor_runs_the_phases() {
    let serve = production_text(include_str!("../src/serve/start.rs"));
    let first = |needle: &str| {
        serve
            .find(needle)
            .unwrap_or_else(|| panic!("serve.rs has no {needle}"))
    };

    let start = first("startup::sequence::before_bind(");
    let publish = first("publish_start_outcome(&supervisor");
    let listeners = first("let mut listeners = bind(");
    let spawn = first("serve_owned(");

    assert!(
        start < listeners && listeners < spawn,
        "the start hooks and readiness run before bind, and bind before the supervisor's spawn: \
         start {start}, bind {listeners}, spawn {spawn}"
    );
    assert!(
        start < publish && publish < listeners,
        "a decided refusal is published after the start and before bind: start {start}, \
         publish {publish}, bind {listeners}"
    );
}

#[test]
fn terminal_host_failure_calls_the_marker() {
    let services = production_text(include_str!("../src/state_services.rs"));

    let mentions = services.matches("report_terminal_host_failure(").count();
    let definitions = services.matches("fn report_terminal_host_failure(").count();
    assert!(
        mentions > definitions,
        "the terminal host's start failure does not call report_terminal_host_failure"
    );
    assert!(
        !services.contains("eprintln!(\"gdaemon terminal host"),
        "the terminal host failure is still printed directly"
    );
}

#[test]
fn state_services_builds_pools_through_build_set() {
    let services = production_text(include_str!("../src/state_services.rs"));

    assert!(
        services.contains("build_set("),
        "state_services.rs does not build its pools through build_set"
    );
    assert!(
        !services.contains("max_size: 8"),
        "state_services.rs still sizes a pool at 8"
    );
}

#[test]
fn no_lease_scoped_job_can_be_registered() {
    let surfaces = [
        (
            "family lifecycle",
            production_text(include_str!("../../gcore/src/family/lifecycle.rs")),
            [
                "trait JobSink",
                "fn register_job",
                "StagedJob",
                "JobRun",
                "JobStatus",
                "JobRefused",
            ]
            .as_slice(),
        ),
        (
            "heartbeat host",
            production_text(include_str!("../src/heartbeat.rs")),
            [
                "impl JobSink for HeartbeatHost",
                "start_fenced",
                "cancel_for_lost_lease",
            ]
            .as_slice(),
        ),
        (
            "active services",
            production_text(include_str!("../src/state_services.rs")),
            ["HeartbeatHost", "jobs_ended", "end_jobs"].as_slice(),
        ),
        (
            "backend supervisor",
            production_text(include_str!("../src/lifecycle/backend.rs")),
            ["LeaseScoped", "run_ending"].as_slice(),
        ),
        (
            "backend supervisor",
            production_text(include_str!("../src/lifecycle/backend/worker_unix.rs")),
            ["LeaseScoped", "run_ending"].as_slice(),
        ),
        (
            "backend monitor",
            production_text(include_str!("../src/lifecycle/backend/monitor.rs")),
            ["LeaseScoped"].as_slice(),
        ),
    ];
    let present: Vec<_> = surfaces
        .iter()
        .flat_map(|(surface, source, names)| {
            names
                .iter()
                .filter(|name| source.contains(*name))
                .map(move |name| format!("{surface}: {name}"))
        })
        .collect();
    assert!(
        present.is_empty(),
        "lease-scoped job registration surfaces remain: {present:?}"
    );
}

/// COMMS-1 A1.3: the registered communications family is dormant. With no `front_door.routes`
/// entry the message list reaches Python unchanged, whether a worker answers (forwarded) or
/// none does (the front door's backend-down 503). Under a Native override the family answers
/// it itself in both worker modes, nothing reaching the backend: a keyed caller meets the hub
/// outage answer of a pool-less family, and a request with no credential meets 401
/// `missing_auth`.
#[cfg(unix)]
#[tokio::test]
async fn communications_family_is_dormant_by_default() {
    const MESSAGES: &str = "/api/comms/messages";
    let family = FAMILIES
        .iter()
        .find(|family| family.name() == "communications")
        .expect("the communications family is registered");
    assert_eq!(family.default_backend(), RouteBackend::Proxy);
    assert_eq!(
        family.prefixes(),
        [
            "/api/comms/attachment",
            "/api/comms/channels",
            "/api/comms/messages",
            "/api/comms/send",
            "/api/comms/webhooks"
        ]
    );
    let key = format!("Bearer {}", gobby_core::api_key_format::encode(&[0x2c; 32]));
    let keyed = || {
        Request::get(MESSAGES)
            .header("authorization", &key)
            .body(Body::empty())
            .expect("keyed request")
    };
    let (hub_status, hub_body) = gobby_core::domain_error::http::python::hub_unavailable();

    let (worker, mut seen) = capturing_backend().await;
    let no_worker = common::refused_addr().await;
    for (mode, upstream) in [("worker", worker), ("no worker", no_worker)] {
        let state =
            FrontDoorState::new(upstream, BackendState::Down, auth(Some(Arc::new(FixedKey))));

        let label = format!("{mode}, compiled default");
        let dormant = door(state.clone(), FAMILIES, &BTreeMap::new());
        let response = send(&dormant, keyed(), loopback_peer()).await;
        if upstream == worker {
            assert_eq!(response.status(), StatusCode::OK, "{label}");
            assert_eq!(body_text(response).await, "backend", "{label}");
            let got = only_forwarded(&mut seen, &label);
            assert_eq!(got.uri, MESSAGES, "{label}");
        } else {
            assert_eq!(
                response.status(),
                StatusCode::SERVICE_UNAVAILABLE,
                "{label}"
            );
            let body: serde_json::Value =
                serde_json::from_str(&body_text(response).await).expect("a JSON body");
            assert_eq!(
                body["status"], "unavailable",
                "{label}: the backend-down answer"
            );
        }

        let label = format!("{mode}, Native override");
        let routes = BTreeMap::from([("communications".to_owned(), RouteBackend::Native)]);
        let native = door(state, FAMILIES, &routes);
        let response = send(&native, keyed(), loopback_peer()).await;
        assert_eq!(response.status(), hub_status, "{label}");
        let body: serde_json::Value =
            serde_json::from_str(&body_text(response).await).expect("a JSON body");
        assert_eq!(body, hub_body, "{label}: the pool-less family's answer");
        let response = send(&native, get(MESSAGES), loopback_peer()).await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{label}: no credential"
        );
        assert!(
            seen.try_recv().is_err(),
            "{label}: no request reached the backend"
        );
    }
}

/// The agents family is registered and dormant: on compiled defaults Python answers its
/// paths. A Native override gives the family its own claim rows alone, and the agent
/// definitions under its prefix stay with the templates route.
#[cfg(unix)]
#[tokio::test]
async fn agents_family_is_dormant_by_default() {
    const RUNS: &str = "/api/agents/runs";
    const DEFINITIONS: &str = "/api/agents/definitions";
    let family = FAMILIES
        .iter()
        .find(|family| family.name() == "agents")
        .expect("the agents family is registered");
    assert_eq!(family.default_backend(), RouteBackend::Proxy);
    let key = format!("Bearer {}", gobby_core::api_key_format::encode(&[0x2c; 32]));
    let keyed = |path: &str| {
        Request::get(path)
            .header("authorization", &key)
            .body(Body::empty())
            .expect("keyed request")
    };
    let (worker, mut seen) = capturing_backend().await;
    let state = FrontDoorState::new(worker, BackendState::Down, auth(Some(Arc::new(FixedKey))));

    let dormant = door(state.clone(), FAMILIES, &BTreeMap::new());
    for path in [RUNS, DEFINITIONS] {
        let response = send(&dormant, keyed(path), loopback_peer()).await;
        assert_eq!(body_text(response).await, "backend", "{path}");
        assert_eq!(only_forwarded(&mut seen, path).uri, path);
    }

    let routes = BTreeMap::from([("agents".to_owned(), RouteBackend::Native)]);
    let table = RouteTable::new(FAMILIES, &routes, &state);
    assert_eq!(table.claim_owner(&Method::GET, RUNS, false), Some("agents"));
    assert_eq!(table.claim_owner(&Method::GET, DEFINITIONS, false), None);
    let native = door(state, FAMILIES, &routes);
    let response = send(&native, keyed(DEFINITIONS), loopback_peer()).await;
    assert_eq!(body_text(response).await, "backend", "{DEFINITIONS}");
    assert_eq!(only_forwarded(&mut seen, DEFINITIONS).uri, DEFINITIONS);
}
