//! The class B cookie at the front door's serving points.
//!
//! While Python owns class B (the compiled default), the front door declines the native
//! claim for a class B candidate at every native serving point, except claims under
//! `/api/internal/`, so Python decides the request. Python's `authenticate`
//! (auth_service.py:299-322) reads the class B cookie before it looks at Authorization,
//! so a class B candidate skips bearer resolution: the request reaches Python with its
//! Authorization unchanged and no stamped identity, even when that Authorization is
//! malformed, names no key, or cannot be resolved. Under the native owner (a test-only
//! configuration until the cutover that ends Python serving) the front door decides the
//! cookie itself: an invalid one gets 401 `session_invalid`, a valid one is served on an
//! allowed route and gets 403 `browser_authority_refused` on any other, and nothing reaches
//! the backend. Requests that are not class B candidates, including every `/api/internal/`
//! request, are authenticated exactly as today.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, Response, StatusCode, Uri};
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use gobby_core::admission::{BrowserScope, ObjectScope};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use gobby_daemon::front_door::admission::browser::{
    BROWSER_COOKIE_PREFIX, BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness, Clock,
};
use gobby_daemon::front_door::auth::{
    AuthState, KeyIdentity, KeyResolver, ResolveFuture, authenticated_headers,
};
use gobby_daemon::front_door::browser_testing::LocalAddress;
use gobby_daemon::front_door::health::{BackendState, HealthFamily, SERVED_BY_HEADER};
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::surfaces::WsNativeFamily;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::Value;
use tokio::net::TcpListener;

use super::class_b::{Liveness, NOW, USER, claims, forged};
use super::headers;

#[path = "../rules_registration.rs"]
mod rules_registration;

/// A route-table family answering `native` on one item route, counting its runs.
struct TableFamily {
    name: &'static str,
    prefixes: &'static [&'static str],
    item: &'static str,
    backend: RouteBackend,
    hits: &'static AtomicUsize,
}

impl TableFamily {
    fn leak(
        name: &'static str,
        prefixes: &'static [&'static str],
        item: &'static str,
        backend: RouteBackend,
    ) -> &'static TableFamily {
        Box::leak(Box::new(TableFamily {
            name,
            prefixes,
            item,
            backend,
            hits: Box::leak(Box::new(AtomicUsize::new(0))),
        }))
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

impl RouteFamily<FrontDoorState> for TableFamily {
    fn name(&self) -> &'static str {
        self.name
    }

    fn prefixes(&self) -> &'static [&'static str] {
        self.prefixes
    }

    fn router(&self) -> Router<FrontDoorState> {
        let hits = self.hits;
        let handler = move || async move {
            hits.fetch_add(1, Ordering::SeqCst);
            "native"
        };
        Router::new().route(self.item, get(handler).post(handler))
    }

    fn default_backend(&self) -> RouteBackend {
        self.backend
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&EveryRoute)
    }
}

/// Serves every route to a confined caller under the selector checks, so these cases
/// observe the class B decision rather than a route scope.
struct EveryRoute;

impl BrowserScope for EveryRoute {
    fn object_scope(&self, _method: &Method, _path: &str) -> Option<ObjectScope> {
        Some(ObjectScope::ProjectSelector)
    }
}

/// The native route-table entry every table case uses.
fn table_family() -> &'static TableFamily {
    TableFamily::leak(
        "class_b_table",
        &["/class-b-table"],
        "/class-b-table/item",
        RouteBackend::Native,
    )
}

/// The native route-table entry under Python's protected `/api/` prefix, where a refused
/// class B decision is answered rather than passed through.
fn api_table_family() -> &'static TableFamily {
    TableFamily::leak(
        "class_b_api_table",
        &["/api/class-b-table"],
        "/api/class-b-table/item",
        RouteBackend::Native,
    )
}

/// The route table's backends with `/api/health` served natively.
fn health_native() -> BTreeMap<String, RouteBackend> {
    BTreeMap::from([("health".to_owned(), RouteBackend::Native)])
}

/// One row per claim phase, one under the protected `/api/` prefix, plus two native-only
/// internal rows.
static PHASE_CLAIMS: &[RouteClaim] = &[
    RouteClaim {
        method: None,
        path: PathMatch::Exact("/class-b/before-unchecked"),
        gate: Gate::BeforeRefusal,
        credential: Credential::Unchecked,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: None,
        path: PathMatch::Exact("/class-b/before-authenticated"),
        gate: Gate::BeforeRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: None,
        path: PathMatch::Exact("/class-b/after-unchecked"),
        gate: Gate::AfterRefusal,
        credential: Credential::Unchecked,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: None,
        path: PathMatch::Exact("/class-b/after-authenticated"),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: None,
        path: PathMatch::Exact("/api/class-b/after-authenticated"),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: None,
        path: PathMatch::Exact("/api/internal/class-b"),
        gate: Gate::AfterRefusal,
        credential: Credential::Unchecked,
        peer: PeerRule::LoopbackOnly,
        kind: Kind::Any,
    },
    RouteClaim {
        method: None,
        path: PathMatch::Exact("/api/internal/class-b-authenticated"),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::LoopbackOnly,
        kind: Kind::Any,
    },
];

/// A claim-phase family answering `native` on every row, counting its runs.
struct ClaimFamily {
    runs: AtomicUsize,
}

impl ClaimFamily {
    fn leak() -> &'static ClaimFamily {
        Box::leak(Box::new(ClaimFamily {
            runs: AtomicUsize::new(0),
        }))
    }

    fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }
}

impl RouteFamily<FrontDoorState> for ClaimFamily {
    fn name(&self) -> &'static str {
        "class_b_claims"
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
        PHASE_CLAIMS
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&EveryRoute)
    }

    fn serve_claim<'a>(
        &'a self,
        _state: &'a FrontDoorState,
        _peer: SocketAddr,
        _request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            self.runs.fetch_add(1, Ordering::SeqCst);
            Err(Response::new(Body::from("native")))
        })
    }
}

/// One request the stub backend saw: its path, its `Cookie` and `Authorization` headers,
/// and which of the identity headers authentication stamps it carried.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Forwarded {
    path: String,
    cookie: Option<String>,
    authorization: Option<String>,
    identity: Vec<&'static str>,
}

impl Forwarded {
    /// What the backend should see for a request proxied untouched.
    fn untouched(path: &str, cookie: &str, authorization: &str) -> Self {
        Self {
            path: path.to_owned(),
            cookie: Some(cookie.to_owned()),
            authorization: Some(authorization.to_owned()),
            identity: Vec::new(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Relayed {
    forwarded: Forwarded,
    method: Method,
    uri: Uri,
    body: Bytes,
}

type Seen = Arc<Mutex<Vec<Relayed>>>;

/// A backend that answers every request with the body `backend` and records it.
async fn recording_backend() -> (SocketAddr, Seen) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("stub backend");
    let addr = listener.local_addr().expect("stub backend address");
    let seen: Seen = Arc::default();
    let record = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let record = Arc::clone(&record);
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let record = Arc::clone(&record);
                    let header = |name: &str| {
                        request
                            .headers()
                            .get(name)
                            .and_then(|value| value.to_str().ok())
                            .map(str::to_owned)
                    };
                    let forwarded = Forwarded {
                        path: request.uri().path().to_owned(),
                        cookie: header("cookie"),
                        authorization: header("authorization"),
                        identity: authenticated_headers()
                            .filter(|name| request.headers().contains_key(*name))
                            .collect(),
                    };
                    async move {
                        let (parts, body) = request.into_parts();
                        let body = body.collect().await.expect("relayed body").to_bytes();
                        record.lock().expect("backend record").push(Relayed {
                            forwarded,
                            method: parts.method,
                            uri: parts.uri,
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
    (addr, seen)
}

fn forwarded(seen: &Seen) -> Vec<Forwarded> {
    seen.lock()
        .expect("backend record")
        .iter()
        .map(|record| record.forwarded.clone())
        .collect()
}

/// Accepts any well-formed key and names one fixed identity.
struct AnyKey;

impl KeyResolver for AnyKey {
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

/// Resolves every key to no identity.
struct NoKey;

impl KeyResolver for NoKey {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async { Ok(None) })
    }
}

/// A front door under the compiled default owner.
fn door(
    backend: SocketAddr,
    resolver: Option<Arc<dyn KeyResolver>>,
    families: &[&'static dyn RouteFamily<FrontDoorState>],
) -> FrontDoor {
    door_with(backend, resolver, families, &BTreeMap::new(), |state| state)
}

/// A front door whose class B cookies the native registry decides.
fn native_door(
    backend: SocketAddr,
    resolver: Option<Arc<dyn KeyResolver>>,
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    registry: &Arc<BrowserTestingRegistry>,
    liveness: &Arc<Liveness>,
) -> FrontDoor {
    let liveness: Arc<dyn CapabilityLiveness> = liveness.clone();
    door_with(backend, resolver, families, &BTreeMap::new(), |state| {
        state.with_browser_testing(BrowserTestingOwner::Native, Arc::clone(registry), liveness)
    })
}

/// A native registry minting at the fixture capability's issue time.
fn native_registry() -> Arc<BrowserTestingRegistry> {
    Arc::new(BrowserTestingRegistry::with_clock(Arc::new(|| NOW)))
}

fn door_with(
    backend: SocketAddr,
    resolver: Option<Arc<dyn KeyResolver>>,
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    routes: &BTreeMap<String, RouteBackend>,
    configure: impl FnOnce(FrontDoorState) -> FrontDoorState,
) -> FrontDoor {
    let auth = Arc::new(
        AuthState::new("boot-secret".into(), resolver, Default::default()).expect("auth state"),
    );
    let state = configure(FrontDoorState::new(backend, BackendState::Down, auth));
    let table = RouteTable::new(families, routes, &state);
    FrontDoor::new(state, table)
}

fn request(method: Method, path: &str, pairs: &[(&'static str, &str)]) -> Request<Body> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .expect("a request");
    *request.headers_mut() = headers(pairs);
    request
}

const PEER: &str = "127.0.0.1:4000";

async fn body_of(door: &FrontDoor, request: Request<Body>) -> String {
    let peer: SocketAddr = PEER.parse().expect("loopback peer");
    let response = door.handle(request, peer, false).await;
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The answer in one word: a success's body (marked when gdaemon served it), `101` for an
/// upgrade, or a refusal's status and `code`.
async fn outcome(door: &FrontDoor, request: Request<Body>) -> String {
    let peer: SocketAddr = PEER.parse().expect("loopback peer");
    let response = door.handle(request, peer, false).await;
    let status = response.status();
    let served_natively = response.headers().contains_key(SERVED_BY_HEADER);
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    if status == StatusCode::SWITCHING_PROTOCOLS {
        return "101".to_owned();
    }
    if status.is_success() {
        let body = String::from_utf8_lossy(&bytes).into_owned();
        return if served_natively {
            format!("{body} [served by gdaemon]")
        } else {
            body
        };
    }
    let code = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|body| body.get("code").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    format!("{} {code}", status.as_u16())
}

/// A class B cookie header value that no registry minted.
fn class_b_cookie() -> String {
    format!("gobby_session={BROWSER_COOKIE_PREFIX}payload.signature")
}

/// The bearer scheme with no credential, which Python, and native admission, refuse with
/// `missing_auth`.
const MALFORMED: &str = "Bearer";

/// A loopback Host, which a native class B decision requires.
const HOST: (&str, &str) = ("host", "127.0.0.1:60887");

const MISSING_AUTH: &str = "401 missing_auth";
const SESSION_INVALID: &str = "401 session_invalid";
const AUTHORITY_REFUSED: &str = "403 browser_authority_refused";

async fn memory_post_outcomes(path: &'static str, tool_names: &[&str]) -> Vec<String> {
    let (backend, seen) = recording_backend().await;
    let prefixes: &'static [&'static str] = if tool_names.is_empty() {
        &["/api/memories"]
    } else {
        &["/api/mcp"]
    };
    let mutation = TableFamily::leak(
        "confined-mutation-fixture",
        prefixes,
        path,
        RouteBackend::Native,
    );
    let registry = native_registry();
    let liveness = Arc::new(Liveness::new(true));
    let cookie = format!("gobby_session={}", registry.mint(USER, &claims()));
    let door = native_door(backend, None, &[mutation], &registry, &liveness);
    let pairs = [
        HOST,
        ("cookie", cookie.as_str()),
        ("content-type", "application/json"),
    ];
    let mut outcomes = Vec::new();
    if tool_names.is_empty() {
        outcomes.push(outcome(&door, request(Method::POST, path, &pairs)).await);
    }
    for name in tool_names {
        let (parts, _) = request(Method::POST, path, &pairs).into_parts();
        let body = Body::from(
            serde_json::json!({"server_name": "gobby-memory", "tool_name": name, "arguments": {}})
                .to_string(),
        );
        outcomes.push(outcome(&door, Request::from_parts(parts, body)).await);
    }
    assert_eq!(mutation.hits(), 0);
    assert!(forwarded(&seen).is_empty());
    outcomes
}

macro_rules! confined_memory_post {
    ($name:ident, $path:literal) => {
        #[tokio::test]
        async fn $name() {
            assert_eq!(
                memory_post_outcomes(concat!("/api/memories", $path), &[]).await,
                [AUTHORITY_REFUSED]
            );
        }
    };
}

confined_memory_post!(
    confined_crossref_rebuild_is_refused_at_door,
    "/crossrefs/rebuild"
);
confined_memory_post!(confined_reindex_is_refused_at_door, "/embeddings/reindex");
confined_memory_post!(confined_graph_clear_is_refused_at_door, "/graph/clear");
confined_memory_post!(confined_graph_rebuild_is_refused_at_door, "/graph/rebuild");
confined_memory_post!(confined_invalidate_is_refused_at_door, "/invalidate");
confined_memory_post!(confined_reconcile_is_refused_at_door, "/reconcile");

#[tokio::test]
async fn confined_tool_post_is_refused_before_dispatch() {
    let tools = [
        "get_related_memories",
        "search_knowledge_graph",
        "recluster_knowledge_graph_entities",
        "densify_knowledge_graph_cooccurrence",
        "rebuild_crossrefs",
        "rebuild_knowledge_graph",
        "reindex_embeddings",
    ];
    let outcomes = memory_post_outcomes("/api/mcp/tools/call", &tools).await;
    assert_eq!(outcomes, [AUTHORITY_REFUSED; 7], "tool order: {tools:?}");
}

#[tokio::test]
async fn a_class_b_cookie_on_a_route_table_entry_reaches_python() {
    let (backend, seen) = recording_backend().await;
    let table = table_family();
    let compare = TableFamily::leak(
        "class_b_compare",
        &["/class-b-compare"],
        "/class-b-compare/item",
        RouteBackend::Compare,
    );
    let door = door(backend, None, &[table, compare]);
    let class_b_cookie = class_b_cookie();
    let a_then_b = format!("gobby_session=class-a; {class_b_cookie}");
    let b_then_a = format!("{class_b_cookie}; gobby_session=class-a");
    let cases: [(Method, &str, &str, &str); 7] = [
        (
            Method::GET,
            "/class-b-table/item",
            class_b_cookie.as_str(),
            "backend",
        ),
        (
            Method::POST,
            "/class-b-table/item",
            class_b_cookie.as_str(),
            "backend",
        ),
        (
            Method::GET,
            "/class-b-compare/item",
            class_b_cookie.as_str(),
            "backend",
        ),
        // A Python-owned GET the allowlist admits stays Python's.
        (
            Method::GET,
            "/python-owned/page",
            class_b_cookie.as_str(),
            "backend",
        ),
        (
            Method::GET,
            "/class-b-table/item",
            a_then_b.as_str(),
            "backend",
        ),
        (
            Method::GET,
            "/class-b-table/item",
            b_then_a.as_str(),
            "native",
        ),
        (Method::GET, "/class-b-table/item", "theme=dark", "native"),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (method, path, cookie, answer) in &cases {
        let body = body_of(&door, request(method.clone(), path, &[("cookie", cookie)])).await;
        actual.push((format!("{method} {path} [{cookie}]"), body));
        expected.push((format!("{method} {path} [{cookie}]"), (*answer).to_owned()));
    }
    assert_eq!(actual, expected);
    assert_eq!((table.hits(), compare.hits()), (2, 0));
    assert_eq!(forwarded(&seen).len(), 5);
}

#[tokio::test]
async fn a_class_b_cookie_is_declined_in_every_claim_phase_but_internal_claims() {
    let (backend, seen) = recording_backend().await;
    let family = ClaimFamily::leak();
    let door = door(backend, None, &[family]);
    let class_b_cookie = class_b_cookie();
    let paths = [
        ("/class-b/before-unchecked", "backend"),
        ("/class-b/before-authenticated", "backend"),
        ("/class-b/after-unchecked", "backend"),
        ("/class-b/after-authenticated", "backend"),
        ("/api/internal/class-b", "native"),
    ];
    let mut actual = Vec::new();
    for (path, _) in &paths {
        let body = body_of(
            &door,
            request(Method::GET, path, &[("cookie", class_b_cookie.as_str())]),
        )
        .await;
        actual.push((*path, body));
    }
    let expected: Vec<(&str, String)> = paths
        .iter()
        .map(|(path, answer)| (*path, (*answer).to_owned()))
        .collect();
    assert_eq!(actual, expected);
    assert_eq!(family.runs(), 1);
    let paths: Vec<String> = forwarded(&seen)
        .into_iter()
        .map(|request| request.path)
        .collect();
    assert_eq!(
        paths,
        [
            "/class-b/before-unchecked",
            "/class-b/before-authenticated",
            "/class-b/after-unchecked",
            "/class-b/after-authenticated",
        ]
    );
}

#[tokio::test]
async fn a_forged_class_b_cookie_with_a_valid_api_key_reaches_python_on_a_native_post() {
    let (backend, seen) = recording_backend().await;
    let table = table_family();
    let claims_family = ClaimFamily::leak();
    let door = door(backend, Some(Arc::new(AnyKey)), &[table, claims_family]);
    let bearer = format!("Bearer {}", api_key_format::generate());
    let forged_cookie = format!("gobby_session={}", forged());
    let mut bodies = Vec::new();
    for path in ["/class-b-table/item", "/class-b/after-authenticated"] {
        let pairs = [
            ("authorization", bearer.as_str()),
            ("cookie", forged_cookie.as_str()),
        ];
        bodies.push(body_of(&door, request(Method::POST, path, &pairs)).await);
    }
    assert_eq!(bodies, ["backend", "backend"]);
    assert_eq!((table.hits(), claims_family.runs()), (0, 0));
    assert_eq!(
        forwarded(&seen),
        [
            Forwarded::untouched("/class-b-table/item", &forged_cookie, &bearer),
            Forwarded::untouched("/class-b/after-authenticated", &forged_cookie, &bearer),
        ]
    );
}

/// Three refused Authorization values, each with its resolver: the bearer scheme alone,
/// which native admission refuses, and a key that resolves to no identity or meets no
/// resolver at all, which bearer resolution refuses.
fn rejected_authorizations(
    backend: SocketAddr,
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    build: impl Fn(
        SocketAddr,
        Option<Arc<dyn KeyResolver>>,
        &[&'static dyn RouteFamily<FrontDoorState>],
    ) -> FrontDoor,
) -> Vec<(&'static str, String, FrontDoor)> {
    let key = format!("Bearer {}", api_key_format::generate());
    let no_key: Arc<dyn KeyResolver> = Arc::new(NoKey);
    vec![
        (
            "no space",
            MALFORMED.to_owned(),
            build(backend, Some(Arc::clone(&no_key)), families),
        ),
        (
            "unresolved key",
            key.clone(),
            build(backend, Some(no_key), families),
        ),
        ("resolver unavailable", key, build(backend, None, families)),
    ]
}

/// Python reads a class B cookie before Authorization, so a rejected Authorization must not
/// earn the front door's bearer refusal first.
#[tokio::test]
async fn a_class_b_candidate_reaches_python_with_its_rejected_authorization_intact() {
    let (backend, seen) = recording_backend().await;
    let table = api_table_family();
    let claims_family = ClaimFamily::leak();
    let families: [&'static dyn RouteFamily<FrontDoorState>; 3] =
        [table, claims_family, &HealthFamily];
    let build = |backend, resolver, families: &[&'static dyn RouteFamily<FrontDoorState>]| {
        door_with(backend, resolver, families, &health_native(), |state| state)
    };
    let forged_cookie = format!("gobby_session={}", forged());
    let class_b_cookie = class_b_cookie();
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    let mut expected_forwarded = Vec::new();
    // `/api/health` is native here. With no Authorization, the class B cookie alone moves
    // it from gdaemon's health handler to Python. gdaemon's health handler answers by
    // forwarding to the backend too, so the backend records both requests and only the
    // served-by marker tells them apart.
    let health = build(backend, None, &families);
    for (cookie, answer) in [
        (class_b_cookie.as_str(), "backend"),
        ("theme=dark", "backend [served by gdaemon]"),
    ] {
        let label = format!("no Authorization: GET /api/health [{cookie}]");
        actual.push((
            label.clone(),
            outcome(
                &health,
                request(Method::GET, "/api/health", &[("cookie", cookie)]),
            )
            .await,
        ));
        expected.push((label, answer.to_owned()));
        expected_forwarded.push(Forwarded {
            path: "/api/health".to_owned(),
            cookie: Some(cookie.to_owned()),
            authorization: None,
            identity: Vec::new(),
        });
    }
    for (shape, authorization, door) in rejected_authorizations(backend, &families, build) {
        for cookie in [class_b_cookie.as_str(), forged_cookie.as_str()] {
            // Route-table entry, claim-phase family, and a public path whose bypass
            // Python drops when a class B cookie is present.
            for path in [
                "/api/class-b-table/item",
                "/api/class-b/after-authenticated",
                "/api/health",
            ] {
                let pairs = [
                    ("authorization", authorization.as_str()),
                    ("cookie", cookie),
                ];
                let label = format!("{shape}: GET {path} [{cookie}]");
                actual.push((
                    label.clone(),
                    outcome(&door, request(Method::GET, path, &pairs)).await,
                ));
                expected.push((label, "backend".to_owned()));
                expected_forwarded.push(Forwarded::untouched(path, cookie, &authorization));
            }
        }
        // Not class B candidates: authenticated exactly as today.
        let internal = "/api/internal/class-b-authenticated";
        let pairs = [
            ("authorization", authorization.as_str()),
            ("cookie", class_b_cookie.as_str()),
        ];
        actual.push((
            format!("{shape}: GET {internal} [class B]"),
            outcome(&door, request(Method::GET, internal, &pairs)).await,
        ));
        let pairs = [
            ("authorization", authorization.as_str()),
            ("cookie", "theme=dark"),
        ];
        actual.push((
            format!("{shape}: GET /api/class-b-table/item [no class B]"),
            outcome(
                &door,
                request(Method::GET, "/api/class-b-table/item", &pairs),
            )
            .await,
        ));
        let today = if shape == "resolver unavailable" {
            "503 key_resolver_unavailable"
        } else {
            MISSING_AUTH
        };
        expected.push((
            format!("{shape}: GET {internal} [class B]"),
            today.to_owned(),
        ));
        expected.push((
            format!("{shape}: GET /api/class-b-table/item [no class B]"),
            today.to_owned(),
        ));
    }
    assert_eq!(actual, expected);
    assert_eq!((table.hits(), claims_family.runs()), (0, 0));
    assert_eq!(forwarded(&seen), expected_forwarded);
}

/// Under the native owner a class B candidate is decided before any bearer check. On a path
/// under Python's protected `/api/` prefix a valid cookie is served on an allowed route and
/// refused on any other, an invalid one is refused, and nothing reaches the backend.
#[tokio::test]
async fn a_class_b_candidate_is_decided_natively_under_the_native_owner() {
    let (backend, seen) = recording_backend().await;
    let table = api_table_family();
    let claims_family = ClaimFamily::leak();
    let families: [&'static dyn RouteFamily<FrontDoorState>; 2] = [table, claims_family];
    let registry = native_registry();
    let liveness = Arc::new(Liveness::new(true));
    let valid_cookie = format!("gobby_session={}", registry.mint(USER, &claims()));
    let forged_cookie = format!("gobby_session={}", forged());
    let build = |backend, resolver, families: &[&'static dyn RouteFamily<FrontDoorState>]| {
        native_door(backend, resolver, families, &registry, &liveness)
    };
    let cases = [
        (Method::GET, valid_cookie.as_str(), "native"),
        (Method::POST, valid_cookie.as_str(), AUTHORITY_REFUSED),
        (Method::GET, forged_cookie.as_str(), SESSION_INVALID),
        (Method::POST, forged_cookie.as_str(), SESSION_INVALID),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (shape, authorization, door) in rejected_authorizations(backend, &families, build) {
        for path in [
            "/api/class-b-table/item",
            "/api/class-b/after-authenticated",
        ] {
            for (method, cookie, answer) in &cases {
                let valid = if *cookie == valid_cookie {
                    "valid"
                } else {
                    "forged"
                };
                let pairs = [
                    HOST,
                    ("authorization", authorization.as_str()),
                    ("cookie", cookie),
                ];
                let label = format!("{shape}: {method} {path} [{valid}]");
                actual.push((
                    label.clone(),
                    outcome(&door, request(method.clone(), path, &pairs)).await,
                ));
                expected.push((label, (*answer).to_owned()));
            }
        }
        // Not class B candidates: authenticated exactly as today.
        let internal = "/api/internal/class-b-authenticated";
        let pairs = [
            HOST,
            ("authorization", authorization.as_str()),
            ("cookie", valid_cookie.as_str()),
        ];
        actual.push((
            format!("{shape}: GET {internal} [valid]"),
            outcome(&door, request(Method::GET, internal, &pairs)).await,
        ));
        let today = if shape == "resolver unavailable" {
            "503 key_resolver_unavailable"
        } else {
            MISSING_AUTH
        };
        expected.push((format!("{shape}: GET {internal} [valid]"), today.to_owned()));
    }
    assert_eq!(actual, expected);
    // One served GET per path for each of the three Authorization values.
    assert_eq!((table.hits(), claims_family.runs()), (3, 3));
    // Liveness is read for each valid cookie, before the route is checked.
    assert_eq!(liveness.calls.load(Ordering::SeqCst), 12);
    assert_eq!(forwarded(&seen), []);
}

/// Without a Host header, the native class B decision reads the host from the request's
/// `LocalAddress` extension, the accepted connection's local address that the accept loop
/// records. A loopback local address is admitted; with no local address the host is
/// unknown and the request is refused.
#[tokio::test]
async fn a_class_b_request_without_host_reads_the_connection_local_address() {
    let (backend, seen) = recording_backend().await;
    let table = api_table_family();
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [table];
    let registry = native_registry();
    let liveness = Arc::new(Liveness::new(true));
    let cookie = format!("gobby_session={}", registry.mint(USER, &claims()));
    let door = native_door(backend, None, &families, &registry, &liveness);
    let path = "/api/class-b-table/item";
    let mut loopback_listener = request(Method::GET, path, &[("cookie", cookie.as_str())]);
    loopback_listener
        .extensions_mut()
        .insert(LocalAddress(SocketAddr::from(([127, 0, 0, 1], 60887))));
    let no_listener = request(Method::GET, path, &[("cookie", cookie.as_str())]);
    let actual = [
        outcome(&door, loopback_listener).await,
        outcome(&door, no_listener).await,
    ];
    assert_eq!(actual, ["native".to_owned(), AUTHORITY_REFUSED.to_owned()]);
    assert_eq!(table.hits(), 1);
    assert_eq!(forwarded(&seen), []);
}

/// A `Host` with a scoped IPv6 address or with whitespace in it is not usable, so the class B
/// decision reads the listener's address instead and never asks whether that host is loopback.
/// A `%` in a name is usable, and the name is no loopback host.
///
/// The answers are those of `AuthService.authenticate`
/// (`src/gobby/servers/auth_service.py:298-320`) for the same header bytes and listener, with
/// `request.url` built by Starlette 1.10.0, whose `_HOST_RE` refuses a `%` inside brackets and
/// any whitespace.
///
/// This test pins behaviour that already holds. It fails when `hostname` trims the header
/// before parsing it, and when `ipv6_literal` lets a scope through.
#[tokio::test]
async fn a_class_b_host_with_a_scope_or_whitespace_reads_the_listener_address() {
    let (backend, seen) = recording_backend().await;
    let table = api_table_family();
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [table];
    let registry = native_registry();
    let liveness = Arc::new(Liveness::new(true));
    let cookie = format!("gobby_session={}", registry.mint(USER, &claims()));
    let door = native_door(backend, None, &families, &registry, &liveness);
    let loopback = SocketAddr::from(([127, 0, 0, 1], 60887));
    let remote = SocketAddr::from(([10, 0, 0, 5], 60887));

    // The header, then Python's answer on a loopback listener and on a remote one.
    let cases: [(&[u8], bool, bool); 20] = [
        // Unusable: the listener decides.
        (b"[::1%x]:60887", true, false),
        (b"[::1%25x]:60887", true, false),
        (b"[::1%x]", true, false),
        (b"[::1%25lo0]", true, false),
        (b"::1%x", true, false),
        (b"::1%25x:60887", true, false),
        (b"[::2%x]:60887", true, false),
        (b" [::1]:60887", true, false),
        (b"[::1]:60887 ", true, false),
        (b"\t127.0.0.1:60887\t", true, false),
        (b" localhost ", true, false),
        (b"localhost :60887", true, false),
        (b"\xa0localhost\xa0", true, false),
        (b" gobby.example ", true, false),
        // Usable: the header decides.
        (b"127.0.0.1%x", false, false),
        (b"127.0.0.1%25x:60887", false, false),
        (b"localhost%20", false, false),
        (b"gobby.example", false, false),
        (b"[::1]:60887", true, true),
        (b"[::ffff:127.0.0.1]:60887", true, true),
    ];
    let answer = |admitted: bool| {
        if admitted {
            "native"
        } else {
            AUTHORITY_REFUSED
        }
    };
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (host, on_loopback, on_remote) in cases {
        for (listener, admitted) in [(loopback, on_loopback), (remote, on_remote)] {
            let mut sent = request(
                Method::GET,
                "/api/class-b-table/item",
                &[("cookie", cookie.as_str())],
            );
            sent.headers_mut().insert(
                HOST.0,
                HeaderValue::from_bytes(host).expect("a host header value"),
            );
            sent.extensions_mut().insert(LocalAddress(listener));
            let label = host.escape_ascii().to_string();
            actual.push((label.clone(), listener, outcome(&door, sent).await));
            expected.push((label, listener, answer(admitted).to_owned()));
        }
    }
    assert_eq!(actual, expected);
    assert_eq!(forwarded(&seen), []);
}

/// Under the native owner the class B decision, its route gate and the confinement project
/// segment read the decoded path, as Python's do: an encoded spelling of a path is answered
/// as its plain spelling is, and one that is admitted reaches Python with its raw path.
#[tokio::test]
async fn a_class_b_decision_reads_the_decoded_path_under_the_native_owner() {
    let (backend, seen) = recording_backend().await;
    let registry = native_registry();
    let liveness = Arc::new(Liveness::new(true));
    let valid = format!("gobby_session={}", registry.mint(USER, &claims()));
    let forged = format!("gobby_session={}", forged());
    let door = native_door(backend, None, &[], &registry, &liveness);
    let mismatch = "403 ".to_owned();
    let status_refused = r#"{"authenticated":false}"#.to_owned();
    // Each plain path, its encoded spellings, and the answer every spelling gets.
    let rows: [(&str, &[&str], &str, String); 5] = [
        (
            "/api/users",
            &["/api/%75sers", "/api/user%73"],
            valid.as_str(),
            AUTHORITY_REFUSED.to_owned(),
        ),
        (
            "/api/users/user-1",
            &["/api/%75sers/user-1"],
            valid.as_str(),
            AUTHORITY_REFUSED.to_owned(),
        ),
        (
            "/api/projects/other-project/tasks",
            &[
                "/api/%70rojects/other-project/tasks",
                "/api/projects/%6Fther-project/tasks",
            ],
            valid.as_str(),
            mismatch,
        ),
        (
            "/api/projects/proj-a/tasks",
            &[
                "/api/projects/proj%2Da/tasks",
                "/api/%70rojects/proj-a/tasks",
            ],
            valid.as_str(),
            "backend".to_owned(),
        ),
        (
            "/api/auth/status",
            &["/api/auth/%73tatus", "/api/%61uth/status"],
            forged.as_str(),
            status_refused,
        ),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    let mut expected_paths = Vec::new();
    for (plain, spellings, cookie, answer) in &rows {
        for path in std::iter::once(plain).chain(spellings.iter()) {
            let pairs = [HOST, ("cookie", *cookie)];
            actual.push((
                (*path).to_owned(),
                outcome(&door, request(Method::GET, path, &pairs)).await,
            ));
            expected.push(((*path).to_owned(), answer.clone()));
            if answer == "backend" {
                expected_paths.push((*path).to_owned());
            }
        }
    }
    assert_eq!(actual, expected);
    let paths: Vec<String> = forwarded(&seen)
        .into_iter()
        .map(|request| request.path)
        .collect();
    assert_eq!(paths, expected_paths);
}

/// A forged cookie, and an expired one minted by `registry` an hour and more before `NOW`
/// on its movable clock, which is left at `NOW`.
fn refused_cookies(clock: &Mutex<f64>, registry: &BrowserTestingRegistry) -> [String; 2] {
    *clock.lock().expect("test clock") = NOW - 4_000.0;
    let expired = registry.mint(USER, &claims());
    *clock.lock().expect("test clock") = NOW;
    [
        format!("gobby_session={}", forged()),
        format!("gobby_session={expired}"),
    ]
}

/// A native registry on a clock the test moves.
fn movable_registry() -> (Arc<Mutex<f64>>, Arc<BrowserTestingRegistry>) {
    let cell = Arc::new(Mutex::new(NOW));
    let read = Arc::clone(&cell);
    let clock: Clock = Arc::new(move || *read.lock().expect("test clock"));
    (cell, Arc::new(BrowserTestingRegistry::with_clock(clock)))
}

/// Under the native owner a failing class B candidate is refused natively even where its
/// family, or the absence of one, would proxy the request: on a protected path no route
/// table entry matches, and on a Proxy entry. Under the Python owner both reach Python
/// unchanged.
#[tokio::test]
async fn a_failing_class_b_candidate_on_a_proxied_path_is_refused_only_under_the_native_owner() {
    let proxy_entry = TableFamily::leak(
        "class_b_proxy_table",
        &["/api/class-b-proxy"],
        "/api/class-b-proxy/item",
        RouteBackend::Proxy,
    );
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [proxy_entry];
    let (clock, registry) = movable_registry();
    let liveness = Arc::new(Liveness::new(true));
    let cookies = refused_cookies(&clock, &registry);
    let paths = ["/api/class-b-unmatched/item", "/api/class-b-proxy/item"];

    let (python_backend, python_seen) = recording_backend().await;
    let python = door(python_backend, None, &families);
    let (native_backend, native_seen) = recording_backend().await;
    let native = native_door(native_backend, None, &families, &registry, &liveness);

    let mut actual = Vec::new();
    let mut expected = Vec::new();
    let mut expected_python = Vec::new();
    for (label, cookie) in ["forged", "expired"].into_iter().zip(&cookies) {
        for path in paths {
            let pairs = [HOST, ("cookie", cookie.as_str())];
            let python_label = format!("python: GET {path} [{label}]");
            actual.push((
                python_label.clone(),
                outcome(&python, request(Method::GET, path, &pairs)).await,
            ));
            expected.push((python_label, "backend".to_owned()));
            expected_python.push(Forwarded {
                path: path.to_owned(),
                cookie: Some(cookie.clone()),
                authorization: None,
                identity: Vec::new(),
            });
            let native_label = format!("native: GET {path} [{label}]");
            actual.push((
                native_label.clone(),
                outcome(&native, request(Method::GET, path, &pairs)).await,
            ));
            expected.push((native_label, SESSION_INVALID.to_owned()));
        }
    }
    assert_eq!(actual, expected);
    assert_eq!(proxy_entry.hits(), 0);
    assert_eq!(forwarded(&python_seen), expected_python);
    assert_eq!(forwarded(&native_seen), []);
}

/// Bearer resolution itself skips a class B candidate, so every caller of
/// `AuthState::authenticate` gets Python's cookie-first order: only the identity and proof
/// headers are stripped, and an API key that resolves to no identity is left for the class B
/// decision. A request that is not a candidate, including one under `/api/internal/` in any
/// spelling Python decodes to it, is refused.
#[tokio::test]
async fn authenticate_leaves_a_class_b_candidates_authorization_to_the_class_b_decision() {
    let auth = AuthState::new(
        "boot-secret".into(),
        Some(Arc::new(NoKey)),
        Default::default(),
    )
    .expect("auth state");
    let spoofed: Vec<(&'static str, &str)> = authenticated_headers()
        .map(|name| (name, "spoofed"))
        .collect();
    let class_b_cookie = class_b_cookie();
    let key = format!("Bearer {}", api_key_format::generate());
    let mut actual = Vec::new();
    for (path, cookie) in [
        ("/api/class-b-table/item", class_b_cookie.as_str()),
        ("/api/internal/class-b", class_b_cookie.as_str()),
        ("/api/%69nternal/class-b", class_b_cookie.as_str()),
        ("/api/class-b-table/item", "theme=dark"),
    ] {
        let mut pairs = vec![("authorization", key.as_str()), ("cookie", cookie)];
        pairs.extend(spoofed.iter().copied());
        let mut candidate = request(Method::GET, path, &pairs);
        let answer = match auth.authenticate(&mut candidate).await {
            Ok(()) => "ok".to_owned(),
            Err(response) => response.status().as_u16().to_string(),
        };
        let identity: Vec<&str> = authenticated_headers()
            .filter(|name| candidate.headers().contains_key(*name))
            .collect();
        let authorization = candidate
            .headers()
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        actual.push((
            format!("{path} [{cookie}]"),
            answer,
            identity,
            authorization,
        ));
    }
    let unresolved = Some(key.clone());
    assert_eq!(
        actual,
        [
            (
                format!("/api/class-b-table/item [{class_b_cookie}]"),
                "ok".to_owned(),
                Vec::<&str>::new(),
                unresolved.clone(),
            ),
            (
                format!("/api/internal/class-b [{class_b_cookie}]"),
                "401".to_owned(),
                Vec::new(),
                unresolved.clone(),
            ),
            (
                format!("/api/%69nternal/class-b [{class_b_cookie}]"),
                "401".to_owned(),
                Vec::new(),
                unresolved.clone(),
            ),
            (
                "/api/class-b-table/item [theme=dark]".to_owned(),
                "401".to_owned(),
                Vec::new(),
                unresolved,
            ),
        ]
    );
}

/// A browser WebSocket upgrade from a loopback peer and Host, keyed with RFC 6455's
/// sample nonce.
fn ws_upgrade(cookie: &str) -> Request<Body> {
    let ws_key = STANDARD.encode(b"the sample nonce");
    request(
        Method::GET,
        "/ws",
        &[
            HOST,
            ("upgrade", "websocket"),
            ("connection", "upgrade"),
            ("sec-websocket-version", "13"),
            ("sec-websocket-key", ws_key.as_str()),
            ("cookie", cookie),
        ],
    )
}

/// Python's public webhook prefix is not public to a class B cookie: a live one may read the
/// challenge echo and posts nothing, and a stale one is refused. The family's operator routes
/// stay closed to it.
#[tokio::test]
async fn a_class_b_cookie_posts_no_webhook_to_the_bound_communications_routes() {
    use gobby_comms::family::{CommsFamily, CommsRoutes};

    let (backend, seen) = recording_backend().await;
    let runs: &'static AtomicUsize = Box::leak(Box::new(AtomicUsize::new(0)));
    let echo = move || async move {
        runs.fetch_add(1, Ordering::SeqCst);
        "native"
    };
    let routes = Router::new()
        .route("/api/comms/channels", get(echo))
        .route("/api/comms/webhooks/{name}", get(echo).post(echo));
    let family: &'static CommsFamily =
        Box::leak(Box::new(CommsFamily::with_routes(CommsRoutes(routes))));
    let registry = native_registry();
    let liveness: Arc<dyn CapabilityLiveness> = Arc::new(Liveness::new(true));
    let live = format!("gobby_session={}", registry.mint(USER, &claims()));
    let stale = format!("gobby_session={}", forged());
    let native = BTreeMap::from([("communications".to_owned(), RouteBackend::Native)]);
    let door = door_with(backend, None, &[family], &native, |state| {
        state.with_browser_testing(BrowserTestingOwner::Native, registry, liveness)
    });

    let webhook = "/api/comms/webhooks/team-chat";
    let mut actual = Vec::new();
    for (method, path, cookie) in [
        (Method::POST, webhook, &live),
        (Method::POST, webhook, &stale),
        (Method::GET, webhook, &stale),
        (Method::GET, "/api/comms/channels", &live),
        (Method::GET, webhook, &live),
    ] {
        let pairs = [HOST, ("cookie", cookie.as_str())];
        actual.push(outcome(&door, request(method, path, &pairs)).await);
    }
    assert_eq!(
        actual,
        [
            AUTHORITY_REFUSED,
            SESSION_INVALID,
            SESSION_INVALID,
            "403 browser_route_forbidden",
            "native",
        ]
    );
    assert_eq!(runs.load(Ordering::SeqCst), 1);

    // A CORS preflight is answered before any cookie is read, as Python's outermost layer does.
    for cookie in [&live, &stale] {
        let pairs = [
            HOST,
            ("cookie", cookie.as_str()),
            ("origin", "http://localhost:60889"),
            ("access-control-request-method", "POST"),
        ];
        let preflight = request(Method::OPTIONS, webhook, &pairs);
        assert_eq!(outcome(&door, preflight).await, "OK");
    }
    // A plain OPTIONS is outside the family's scope. Python lets it pass to its router's 405.
    let pairs = [HOST, ("cookie", live.as_str())];
    let plain = request(Method::OPTIONS, webhook, &pairs);
    assert_eq!(outcome(&door, plain).await, "403 browser_route_forbidden");
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    assert_eq!(forwarded(&seen), []);
}

/// Until the cutover that ends Python serving switches the owner, Python decides a class B
/// upgrade on `/ws`; under the native owner, the final native `/ws` path decides it. `/ws`
/// is outside Python's protected prefixes, so a refused decision passes through to the
/// WebSocket handler unauthenticated, as it does in Python.
#[tokio::test]
async fn the_ws_upgrade_is_proxied_under_python_and_decided_natively_under_native() {
    let (backend, seen) = recording_backend().await;
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [&WsNativeFamily];
    let registry = native_registry();
    let liveness = Arc::new(Liveness::new(true));
    let valid_cookie = format!("gobby_session={}", registry.mint(USER, &claims()));
    let forged_cookie = format!("gobby_session={}", forged());
    let python = door(backend, None, &families);
    let native = native_door(backend, None, &families, &registry, &liveness);
    let actual = vec![
        (
            "python, class B",
            outcome(&python, ws_upgrade(&class_b_cookie())).await,
        ),
        (
            "native, valid",
            outcome(&native, ws_upgrade(&valid_cookie)).await,
        ),
        (
            "native, forged",
            outcome(&native, ws_upgrade(&forged_cookie)).await,
        ),
    ];
    assert_eq!(
        actual,
        [
            ("python, class B", "backend".to_owned()),
            ("native, valid", "101".to_owned()),
            ("native, forged", "101".to_owned()),
        ]
    );
    // The native decision read the valid session's liveness once; the forged cookie fails
    // at the registry, before liveness.
    assert_eq!(liveness.calls.load(Ordering::SeqCst), 1);
    let paths: Vec<String> = forwarded(&seen)
        .into_iter()
        .map(|request| request.path)
        .collect();
    assert_eq!(paths, ["/ws"]);
}
