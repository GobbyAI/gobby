//! CORS at the front door against Starlette's `CORSMiddleware` (starlette/middleware/cors.py),
//! which Python installs outermost with every method, every header and credentials allowed
//! (src/gobby/servers/app_factory.py).
//!
//! A preflight (OPTIONS with `Origin` and `Access-Control-Request-Method`) is answered by the
//! front door only where real dispatch would serve the requested method natively: the claim
//! that would win in one of the four claim phases, or a Native route-table entry whose family
//! declares `preflight_owned`. It is answered before the claim phases, the refusal gate and
//! authentication, with Starlette's bytes. Every other preflight reaches Python unchanged
//! and unauthenticated.
//!
//! The responses the front door makes itself carry Starlette's simple-response headers:
//! native handler responses, admission refusals, `authenticate`'s 401 and 503, the refusal
//! gate's 503 and the proxy's own 503. Every one of them gets `Origin` appended to `Vary`;
//! a request carrying `Origin` also gets credentials and, when allowed, the echoed origin.
//! Responses the backend produced are passed through untouched, because Python already
//! decorated them.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, Request, Response};
use axum::routing::get;
use bytes::Bytes;
use gobby_core::admission::AgentClaims;
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
use gobby_daemon::front_door::admission::browser::{
    BROWSER_COOKIE_PREFIX, BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::auth::AuthState;
use gobby_daemon::front_door::cors::{CorsPolicy, DEFAULT_ORIGINS};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::Value;
use tokio::net::TcpListener;

/// An origin the default `cors_origins` allows.
const ORIGIN: &str = "http://localhost:5173";
/// An origin the default `cors_origins` refuses.
const FOREIGN: &str = "https://evil.example";
/// Starlette's `ALL_METHODS`, joined as its preflight answer joins them.
const ALL_METHODS: &str = "DELETE, GET, HEAD, OPTIONS, PATCH, POST, PUT, QUERY";
/// Starlette's fixed preflight `Vary`.
const PREFLIGHT_VARY: &str = "Origin, Access-Control-Request-Method, Access-Control-Request-Headers, Access-Control-Request-Private-Network";
/// The `Access-Control-Allow-Origin` the stub backend answers with, distinct from every
/// request origin, so a second decoration of a proxied response shows.
const BACKEND_ORIGIN: &str = "http://backend.example";
/// A bare Authorization word that names no bearer, which authentication refuses with 401.
const MALFORMED: &str = "Token";
/// A class B cookie no registry minted.
fn forged_class_b() -> String {
    format!("gobby_session={BROWSER_COOKIE_PREFIX}forged.signature")
}
const PEER: &str = "127.0.0.1:4000";

/// One POST row per claim phase, plus a row that answers every method.
static CLAIMS: &[RouteClaim] = &[
    RouteClaim {
        method: Some(Method::POST),
        path: PathMatch::Exact("/cors/before-unchecked"),
        gate: Gate::BeforeRefusal,
        credential: Credential::Unchecked,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: Some(Method::POST),
        path: PathMatch::Exact("/cors/before-authenticated"),
        gate: Gate::BeforeRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: Some(Method::POST),
        path: PathMatch::Exact("/cors/after-unchecked"),
        gate: Gate::AfterRefusal,
        credential: Credential::Unchecked,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: Some(Method::POST),
        path: PathMatch::Exact("/api/cors/after-authenticated"),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: None,
        path: PathMatch::Exact("/cors/any-method"),
        gate: Gate::AfterRefusal,
        credential: Credential::Unchecked,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
];

/// The paths of the four claim phases' rows.
const PHASE_PATHS: [&str; 4] = [
    "/cors/before-unchecked",
    "/cors/before-authenticated",
    "/cors/after-unchecked",
    "/api/cors/after-authenticated",
];

static DISABLED_CLAIMS: &[RouteClaim] = &[RouteClaim {
    method: Some(Method::POST),
    path: PathMatch::Exact("/cors/disabled"),
    gate: Gate::AfterRefusal,
    credential: Credential::Unchecked,
    peer: PeerRule::Any,
    kind: Kind::Any,
}];

/// A claim-phase family answering `native` on each of its rows, counting its runs.
struct ClaimFamily {
    name: &'static str,
    claims: &'static [RouteClaim],
    enabled: bool,
    runs: AtomicUsize,
}

impl ClaimFamily {
    fn leak(
        name: &'static str,
        claims: &'static [RouteClaim],
        enabled: bool,
    ) -> &'static ClaimFamily {
        Box::leak(Box::new(ClaimFamily {
            name,
            claims,
            enabled,
            runs: AtomicUsize::new(0),
        }))
    }

    fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }
}

impl RouteFamily<FrontDoorState> for ClaimFamily {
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

    fn claim_enabled(&self, _state: &FrontDoorState) -> bool {
        self.enabled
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

/// A Native route-table family with a GET and POST item route and a GET route whose
/// handler sets its own `Vary`, counting its handler runs.
struct TableFamily {
    name: &'static str,
    prefixes: &'static [&'static str],
    item: &'static str,
    vary: &'static str,
    owned: bool,
    hits: &'static AtomicUsize,
}

impl TableFamily {
    fn leak(
        name: &'static str,
        prefixes: &'static [&'static str],
        item: &'static str,
        vary: &'static str,
        owned: bool,
    ) -> &'static TableFamily {
        Box::leak(Box::new(TableFamily {
            name,
            prefixes,
            item,
            vary,
            owned,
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
        let vary = move || async move {
            hits.fetch_add(1, Ordering::SeqCst);
            ([("vary", "Accept-Encoding")], "native")
        };
        Router::new()
            .route(self.item, get(handler).post(handler))
            .route(self.vary, get(vary))
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn preflight_owned(&self, _method: &Method, _path: &str) -> bool {
        self.owned
    }
}

/// The route-table family with the default `preflight_owned`. Its prefix is outside the
/// protected prefixes, so a simple request with no credential reaches its handler.
fn table_family() -> &'static TableFamily {
    TableFamily::leak(
        "cors_table",
        &["/cors-table"],
        "/cors-table/item",
        "/cors-table/vary",
        false,
    )
}

/// The route-table family that declares preflight ownership.
fn owned_table_family() -> &'static TableFamily {
    TableFamily::leak(
        "cors_owned_table",
        &["/api/cors-owned"],
        "/api/cors-owned/item",
        "/api/cors-owned/vary",
        true,
    )
}

/// A backend that answers every request with the body `backend` and Python's simple CORS
/// headers for a fixed origin, counting the requests it saw.
async fn counting_backend() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("stub backend");
    let addr = listener.local_addr().expect("stub backend address");
    let seen = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let count = Arc::clone(&count);
            tokio::spawn(async move {
                let service = service_fn(move |_request: Request<Incoming>| {
                    count.fetch_add(1, Ordering::SeqCst);
                    async {
                        let mut response = Response::new(Full::new(Bytes::from_static(b"backend")));
                        let headers = response.headers_mut();
                        headers.insert(
                            "access-control-allow-origin",
                            HeaderValue::from_static(BACKEND_ORIGIN),
                        );
                        headers.insert("vary", HeaderValue::from_static("Origin"));
                        Ok::<_, Infallible>(response)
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

/// A backend that answers every request with the body `backend` and records the headers
/// of each request it saw.
async fn recording_backend() -> (SocketAddr, Arc<Mutex<Vec<HeaderMap>>>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("stub backend");
    let addr = listener.local_addr().expect("stub backend address");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let record = Arc::clone(&record);
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    record
                        .lock()
                        .expect("recorded requests")
                        .push(request.headers().clone());
                    async {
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

/// An address nothing listens on, so forwarding to it fails with the proxy's own 503.
async fn unreachable_backend() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    listener.local_addr().expect("the free port's address")
}

/// Lets every capability count as live; a forged cookie never reaches it.
struct AlwaysLive;

impl CapabilityLiveness for AlwaysLive {
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }
}

/// A front door on the code defaults, with no key resolver.
fn door(backend: SocketAddr, families: &[&'static dyn RouteFamily<FrontDoorState>]) -> FrontDoor {
    door_with(backend, families, |state| state)
}

fn door_with(
    backend: SocketAddr,
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    configure: impl FnOnce(FrontDoorState) -> FrontDoorState,
) -> FrontDoor {
    let auth = Arc::new(
        AuthState::new("boot-secret".into(), None, Default::default()).expect("auth state"),
    );
    let state = configure(FrontDoorState::new(backend, BackendState::Down, auth));
    let table = RouteTable::new(families, &BTreeMap::new(), &state);
    FrontDoor::new(state, table)
}

fn request(method: &str, path: &str, pairs: &[(&'static str, &str)]) -> Request<Body> {
    let mut request = Request::builder()
        .method(Method::from_bytes(method.as_bytes()).expect("a method"))
        .uri(path)
        .body(Body::empty())
        .expect("a request");
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        headers.append(
            *name,
            HeaderValue::from_str(value).expect("a fixture header value"),
        );
    }
    *request.headers_mut() = headers;
    request
}

/// A preflight for `requested` on `path` from `origin`, with any further headers.
fn preflight(
    path: &str,
    requested: &str,
    origin: &str,
    extra: &[(&'static str, &str)],
) -> Request<Body> {
    let mut pairs = vec![
        ("origin", origin),
        ("access-control-request-method", requested),
    ];
    pairs.extend_from_slice(extra);
    request("OPTIONS", path, &pairs)
}

/// One response as the tests compare it: status, body text, and every header except the
/// framing `content-length`, sorted by name.
#[derive(Debug, PartialEq, Eq)]
struct Answer {
    status: u16,
    body: String,
    headers: Vec<(String, String)>,
}

impl Answer {
    /// Only the CORS headers: every `access-control-*` header and `vary`.
    fn cors(&self) -> Vec<(String, String)> {
        self.headers
            .iter()
            .filter(|(name, _)| name.starts_with("access-control-") || name == "vary")
            .cloned()
            .collect()
    }

    /// The refusal's JSON `code`, when the body is a JSON refusal.
    fn code(&self) -> Option<String> {
        serde_json::from_str::<Value>(&self.body)
            .ok()
            .and_then(|body| body.get("code").and_then(Value::as_str).map(str::to_owned))
    }
}

async fn answer(door: &FrontDoor, request: Request<Body>) -> Answer {
    let peer: SocketAddr = PEER.parse().expect("loopback peer");
    let response = door.handle(request, peer, false).await;
    let status = response.status().as_u16();
    let mut headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .filter(|(name, _)| *name != "content-length" && *name != "date")
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
        })
        .collect();
    headers.sort();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    Answer {
        status,
        body: String::from_utf8_lossy(&bytes).into_owned(),
        headers,
    }
}

/// Header pairs as the tests compare them.
type Pairs = Vec<(String, String)>;
/// A preflight row: its label, its further request headers, and the mirrored headers.
type PreflightRow<'a> = (&'static str, Vec<(&'static str, &'a str)>, Option<&'a str>);
/// An ownership row: label, path, requested method, and (status, body, backend requests).
type OwnershipRow = (
    &'static str,
    &'static str,
    &'static str,
    (u16, String, usize),
);
/// A refusal row: label, door, request, and (status, code, CORS headers).
type RefusalRow<'a> = (
    &'static str,
    &'a FrontDoor,
    Request<Body>,
    (u16, Option<&'static str>, Pairs),
);
/// A native-response row: label, door, request, and (status, body, CORS headers).
type NativeRow<'a> = (
    &'static str,
    &'a FrontDoor,
    Request<Body>,
    (u16, &'static str, Pairs),
);

fn pairs(values: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = values
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    pairs.sort();
    pairs
}

/// Starlette's preflight headers: the fixed set, the origin when it is allowed, and the
/// requested headers mirrored when the request names any.
fn preflight_headers(
    origin: Option<&str>,
    requested_headers: Option<&str>,
) -> Vec<(String, String)> {
    let mut headers = vec![
        ("access-control-allow-credentials", "true"),
        ("access-control-allow-methods", ALL_METHODS),
        ("access-control-max-age", "600"),
        ("content-type", "text/plain; charset=utf-8"),
        ("vary", PREFLIGHT_VARY),
    ];
    if let Some(origin) = origin {
        headers.push(("access-control-allow-origin", origin));
    }
    if let Some(requested) = requested_headers {
        headers.push(("access-control-allow-headers", requested));
    }
    pairs(&headers)
}

/// Starlette's answer to an allowed preflight.
fn allowed_preflight(origin: &str, requested_headers: Option<&str>) -> Answer {
    Answer {
        status: 200,
        body: "OK".to_owned(),
        headers: preflight_headers(Some(origin), requested_headers),
    }
}

/// Starlette's simple-response headers: credentials always, the origin echoed when it is
/// allowed, and `Origin` appended to `vary`.
fn simple_cors(allowed_origin: Option<&str>, vary: &str) -> Vec<(String, String)> {
    let mut headers = vec![("access-control-allow-credentials", "true"), ("vary", vary)];
    if let Some(origin) = allowed_origin {
        headers.push(("access-control-allow-origin", origin));
    }
    pairs(&headers)
}

/// What a proxied response carries: the backend's own CORS headers and nothing added.
fn backend_cors() -> Vec<(String, String)> {
    pairs(&[
        ("access-control-allow-origin", BACKEND_ORIGIN),
        ("vary", "Origin"),
    ])
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

#[test]
fn cors_origins_match_as_pythons_fnmatch_patterns() {
    let default = CorsPolicy::from_config(&strings(&DEFAULT_ORIGINS), false);
    let test_mode = CorsPolicy::from_config(&strings(&["https://only.example"]), true);
    let custom = CorsPolicy::from_config(
        &strings(&[
            "https://app.example.test",
            "https://myhost.tail*.ts.net",
            "http://host?.example:*",
            "http://exact?.example",
        ]),
        false,
    );
    let empty = CorsPolicy::from_config(&[], false);
    let code_default = CorsPolicy::default();
    let cases: [(&str, &CorsPolicy, &str, bool); 27] = [
        ("default", &default, "http://localhost:3000", true),
        ("default", &default, "https://localhost:443", true),
        ("default", &default, "http://localhost:", true),
        // fnmatch's `*` crosses every character, so these pass as they do in Python.
        ("default", &default, "http://localhost:evil.example", true),
        ("default", &default, "https://localhost:5173/x", true),
        (
            "default",
            &default,
            "http://localhost.evil.example:80",
            false,
        ),
        ("default", &default, "http://LOCALHOST:3000", false),
        ("default", &default, "http://127.0.0.1:3000", false),
        ("default", &default, "null", false),
        ("default", &default, "http://localhost", false),
        ("code default", &code_default, "http://localhost:3000", true),
        ("code default", &code_default, FOREIGN, false),
        // Test mode replaces the configured list with `*`.
        ("test mode", &test_mode, "https://anything.example", true),
        ("test mode", &test_mode, "null", true),
        ("test mode", &test_mode, "https://only.example", true),
        ("custom", &custom, "https://app.example.test", true),
        ("custom", &custom, "https://app.example.test/", false),
        ("custom", &custom, "http://localhost:3000", false),
        ("custom", &custom, "https://myhost.tail1234.ts.net", true),
        ("custom", &custom, "https://myhost.tailXts.net", false),
        ("custom", &custom, "https://myhostXtail1.ts.net", false),
        // `?` is a pattern only inside an entry that also has `*`.
        ("custom", &custom, "http://host1.example:80", true),
        ("custom", &custom, "http://host12.example:80", false),
        ("custom", &custom, "http://exact?.example", true),
        ("custom", &custom, "http://exact1.example", false),
        ("empty", &empty, "http://localhost:3000", false),
        ("empty", &empty, "", false),
    ];
    let observed: Vec<(&str, &str, bool)> = cases
        .iter()
        .map(|(name, policy, origin, _)| (*name, *origin, policy.is_allowed_origin(origin)))
        .collect();
    let expected: Vec<(&str, &str, bool)> = cases
        .iter()
        .map(|(name, _, origin, allowed)| (*name, *origin, *allowed))
        .collect();
    assert_eq!(observed, expected);
}

#[tokio::test]
async fn an_owned_preflight_is_answered_natively_before_authentication() {
    let (backend, seen) = counting_backend().await;
    let claims = ClaimFamily::leak("cors_claims", CLAIMS, true);
    let door = door(backend, &[claims]);
    let key = format!("Bearer {}", api_key_format::generate());
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for path in PHASE_PATHS {
        let rows: [PreflightRow<'_>; 4] = [
            (
                "requested headers",
                vec![("access-control-request-headers", "content-type, X-Custom")],
                Some("content-type, X-Custom"),
            ),
            ("no requested headers", Vec::new(), None),
            // Python never authenticates a preflight, so a rejected credential does not
            // change the answer.
            (
                "malformed authorization",
                vec![("authorization", MALFORMED)],
                None,
            ),
            (
                "unresolvable key",
                vec![("authorization", key.as_str())],
                None,
            ),
        ];
        for (label, extra, mirrored) in rows {
            let before = seen.load(Ordering::SeqCst);
            let got = answer(&door, preflight(path, "POST", ORIGIN, &extra)).await;
            observed.push((path, label, got, seen.load(Ordering::SeqCst) - before));
            expected.push((path, label, allowed_preflight(ORIGIN, mirrored), 0));
        }
    }
    assert_eq!(observed, expected);
    assert_eq!(
        claims.runs(),
        0,
        "a preflight never runs the claim's handler"
    );
}

#[tokio::test]
async fn preflight_ownership_is_the_decision_dispatch_makes() {
    let (backend, seen) = counting_backend().await;
    let claims = ClaimFamily::leak("cors_claims", CLAIMS, true);
    let disabled = ClaimFamily::leak("cors_disabled", DISABLED_CLAIMS, false);
    let table = table_family();
    let owned = owned_table_family();
    let door = door(backend, &[claims, disabled, table, owned]);
    let native = || (200, "OK".to_owned(), 0);
    let proxied = || (200, "backend".to_owned(), 1);
    let cases: [OwnershipRow; 9] = [
        ("claimed method", "/cors/after-unchecked", "POST", native()),
        (
            "python sibling method",
            "/cors/after-unchecked",
            "GET",
            proxied(),
        ),
        ("disabled claim", "/cors/disabled", "POST", proxied()),
        ("route-table default", "/cors-table/item", "GET", proxied()),
        (
            "route-table owned",
            "/api/cors-owned/item",
            "POST",
            native(),
        ),
        (
            "route-table owned, unrouted",
            "/api/cors-owned/other",
            "GET",
            native(),
        ),
        ("python path", "/api/tasks", "GET", proxied()),
        // No method-specific row and no route-table family can be asked about a requested
        // method that is no HTTP method, so Python answers it.
        (
            "unparsable method, method-specific claim",
            "/cors/after-unchecked",
            "GE T",
            proxied(),
        ),
        (
            "unparsable method, route-table owned",
            "/api/cors-owned/item",
            "GE T",
            proxied(),
        ),
    ];
    let mut observed = Vec::new();
    for (label, path, requested, _) in &cases {
        let before = seen.load(Ordering::SeqCst);
        let got = answer(&door, preflight(path, requested, ORIGIN, &[])).await;
        observed.push((
            *label,
            (got.status, got.body, seen.load(Ordering::SeqCst) - before),
        ));
    }
    let expected: Vec<(&str, (u16, String, usize))> = cases
        .into_iter()
        .map(|(label, _, _, outcome)| (label, outcome))
        .collect();
    assert_eq!(observed, expected);
    assert_eq!(
        (claims.runs(), disabled.runs(), table.hits(), owned.hits()),
        (0, 0, 0, 0),
        "no native handler runs for a preflight"
    );
}

#[tokio::test]
async fn a_disallowed_preflight_gets_starlettes_400_on_an_owned_path() {
    let (backend, seen) = counting_backend().await;
    let claims = ClaimFamily::leak("cors_claims", CLAIMS, true);
    let door = door(backend, &[claims]);
    let pna = ("access-control-request-private-network", "true");
    let failure = |body: &str, origin: Option<&str>, mirrored: Option<&str>| Answer {
        status: 400,
        body: body.to_owned(),
        headers: preflight_headers(origin, mirrored),
    };
    let cases: [(&str, Request<Body>, Answer); 8] = [
        (
            "foreign origin",
            preflight(
                "/cors/after-unchecked",
                "POST",
                FOREIGN,
                &[("access-control-request-headers", "x-custom")],
            ),
            failure("Disallowed CORS origin", None, Some("x-custom")),
        ),
        (
            "private network",
            preflight("/cors/after-unchecked", "POST", ORIGIN, &[pna]),
            failure("Disallowed CORS private-network", Some(ORIGIN), None),
        ),
        (
            "unknown method",
            preflight("/cors/any-method", "FOO", ORIGIN, &[]),
            failure("Disallowed CORS method", Some(ORIGIN), None),
        ),
        (
            "lower-case method",
            preflight("/cors/any-method", "post", ORIGIN, &[]),
            failure("Disallowed CORS method", Some(ORIGIN), None),
        ),
        (
            "every failure",
            preflight("/cors/any-method", "FOO", FOREIGN, &[pna]),
            failure(
                "Disallowed CORS origin, method, private-network",
                None,
                None,
            ),
        ),
        (
            "query is allowed",
            preflight("/cors/any-method", "QUERY", ORIGIN, &[]),
            allowed_preflight(ORIGIN, None),
        ),
        // A requested method that is no HTTP method can only be served by a row that
        // answers every method, so that row's path owns the preflight.
        (
            "unparsable method",
            preflight("/cors/any-method", "GE T", ORIGIN, &[]),
            failure("Disallowed CORS method", Some(ORIGIN), None),
        ),
        (
            "empty method",
            preflight(
                "/cors/any-method",
                "",
                ORIGIN,
                &[("authorization", MALFORMED)],
            ),
            failure("Disallowed CORS method", Some(ORIGIN), None),
        ),
    ];
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (label, request, want) in cases {
        let before = seen.load(Ordering::SeqCst);
        let got = answer(&door, request).await;
        observed.push((label, got, seen.load(Ordering::SeqCst) - before));
        expected.push((label, want, 0));
    }
    assert_eq!(observed, expected);
    assert_eq!(
        claims.runs(),
        0,
        "a preflight never runs the claim's handler"
    );
}

#[tokio::test]
async fn front_door_refusals_carry_cors_headers() {
    let (backend, seen) = counting_backend().await;
    let table = table_family();
    let door = door(backend, &[table]);
    let liveness: Arc<dyn CapabilityLiveness> = Arc::new(AlwaysLive);
    let native_owner = door_with(backend, &[table], |state| {
        state.with_browser_testing(
            BrowserTestingOwner::Native,
            Arc::new(BrowserTestingRegistry::new()),
            liveness,
        )
    });
    let key = format!("Bearer {}", api_key_format::generate());
    let forged_class_b = forged_class_b();
    let allowed = simple_cors(Some(ORIGIN), "Origin");
    let cases: [RefusalRow<'_>; 5] = [
        (
            "authenticate 401",
            &door,
            request(
                "GET",
                "/api/tasks",
                &[("origin", ORIGIN), ("authorization", MALFORMED)],
            ),
            (401, Some("missing_auth"), allowed.clone()),
        ),
        (
            "authenticate 503",
            &door,
            request(
                "GET",
                "/api/tasks",
                &[("origin", ORIGIN), ("authorization", key.as_str())],
            ),
            (503, Some("key_resolver_unavailable"), allowed.clone()),
        ),
        (
            "authenticate 401, foreign origin",
            &door,
            request(
                "GET",
                "/api/tasks",
                &[("origin", FOREIGN), ("authorization", MALFORMED)],
            ),
            (401, Some("missing_auth"), simple_cors(None, "Origin")),
        ),
        (
            "admission refusal",
            &native_owner,
            // A refused class B cookie is refused only under a protected prefix.
            request(
                "GET",
                "/api/tasks",
                &[
                    ("origin", ORIGIN),
                    ("host", "127.0.0.1:60887"),
                    ("cookie", forged_class_b.as_str()),
                ],
            ),
            (401, Some("session_invalid"), allowed.clone()),
        ),
        // Python produced this response, so it passes through as the backend sent it.
        (
            "proxied response",
            &door,
            request("GET", "/api/tasks", &[("origin", ORIGIN)]),
            (200, None, backend_cors()),
        ),
    ];
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (label, door, request, (status, code, cors)) in cases {
        let got = answer(door, request).await;
        observed.push((label, (got.status, got.code(), got.cors())));
        expected.push((label, (status, code.map(str::to_owned), cors)));
    }
    assert_eq!(observed, expected);
    assert_eq!(
        seen.load(Ordering::SeqCst),
        1,
        "only the proxied row reaches Python"
    );
    assert_eq!(
        table.hits(),
        0,
        "the refused class B request never reaches the handler"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn the_refusal_gate_503_carries_cors_headers_and_an_owned_preflight_passes_it() {
    use gobby_core::bootstrap::RunMode;
    use gobby_core::family::{BackendStatus, LeaseState};
    use gobby_daemon::state::RuntimeState;
    use tokio::sync::watch;

    let (backend, seen) = counting_backend().await;
    let claims = ClaimFamily::leak("cors_claims", CLAIMS, true);
    let (_backend_status, backend_rx) = watch::channel(BackendStatus::Refused {
        reason: "fixture refusal".to_owned(),
    });
    let (_lease, lease_rx) = watch::channel(LeaseState::Active);
    let door = door_with(backend, &[claims], |mut state| {
        state.runtime = Some(Arc::new(RuntimeState {
            mode: RunMode::Hub,
            lease: None,
            lease_state: Some(lease_rx),
            backend: backend_rx,
            backend_wait: watch::channel(None).1,
            write_token: Default::default(),
            terminal_route: Default::default(),
        }));
        state
    });
    let refused = answer(&door, request("GET", "/api/tasks", &[("origin", ORIGIN)])).await;
    // A preflight the front door does not own skips authentication, not the refusal gate:
    // a refused backend has no Python to answer it.
    let unowned = answer(
        &door,
        preflight("/api/tasks", "GET", ORIGIN, &[("authorization", MALFORMED)]),
    )
    .await;
    let owned = answer(
        &door,
        preflight("/cors/after-unchecked", "POST", ORIGIN, &[]),
    )
    .await;
    assert_eq!(
        [
            (
                "refusal gate",
                refused.status,
                serde_json::from_str::<Value>(&refused.body)
                    .ok()
                    .and_then(|body| body.get("error").and_then(Value::as_str).map(str::to_owned)),
                refused.cors(),
            ),
            (
                "unowned preflight",
                unowned.status,
                serde_json::from_str::<Value>(&unowned.body)
                    .ok()
                    .and_then(|body| body.get("error").and_then(Value::as_str).map(str::to_owned)),
                unowned.cors(),
            ),
            (
                "owned preflight",
                owned.status,
                Some(owned.body.clone()),
                owned.cors()
            ),
        ],
        [
            (
                "refusal gate",
                503,
                Some("backend_refused".to_owned()),
                simple_cors(Some(ORIGIN), "Origin"),
            ),
            (
                "unowned preflight",
                503,
                Some("backend_refused".to_owned()),
                simple_cors(Some(ORIGIN), "Origin"),
            ),
            (
                "owned preflight",
                200,
                Some("OK".to_owned()),
                preflight_headers(Some(ORIGIN), None)
                    .into_iter()
                    .filter(|(name, _)| name != "content-type")
                    .collect(),
            ),
        ]
    );
    assert_eq!(
        seen.load(Ordering::SeqCst),
        0,
        "nothing reaches the refused backend"
    );
    assert_eq!(claims.runs(), 0);
}

#[tokio::test]
async fn native_responses_carry_starlettes_simple_headers() {
    let (backend, seen) = counting_backend().await;
    let claims = ClaimFamily::leak("cors_claims", CLAIMS, true);
    let table = table_family();
    let door = door(backend, &[claims, table]);
    let exact = door_with(backend, &[claims, table], |state| {
        state.with_cors(CorsPolicy::from_config(
            &strings(&["https://app.example.test"]),
            false,
        ))
    });
    let cases: [NativeRow<'_>; 7] = [
        (
            "route-table handler",
            &door,
            request("GET", "/cors-table/item", &[("origin", ORIGIN)]),
            (200, "native", simple_cors(Some(ORIGIN), "Origin")),
        ),
        (
            "foreign origin",
            &door,
            request("GET", "/cors-table/item", &[("origin", FOREIGN)]),
            (200, "native", simple_cors(None, "Origin")),
        ),
        (
            "handler vary",
            &door,
            request("GET", "/cors-table/vary", &[("origin", ORIGIN)]),
            (
                200,
                "native",
                simple_cors(Some(ORIGIN), "Accept-Encoding, Origin"),
            ),
        ),
        (
            "claim handler",
            &door,
            request("POST", "/cors/after-unchecked", &[("origin", ORIGIN)]),
            (200, "native", simple_cors(Some(ORIGIN), "Origin")),
        ),
        (
            "configured origin",
            &exact,
            request(
                "GET",
                "/cors-table/item",
                &[("origin", "https://app.example.test")],
            ),
            (
                200,
                "native",
                simple_cors(Some("https://app.example.test"), "Origin"),
            ),
        ),
        (
            "default origin outside the configured list",
            &exact,
            request("GET", "/cors-table/item", &[("origin", ORIGIN)]),
            (200, "native", simple_cors(None, "Origin")),
        ),
        // Python produced this response, so it passes through as the backend sent it.
        (
            "proxied response",
            &door,
            request("GET", "/api/elsewhere", &[("origin", ORIGIN)]),
            (200, "backend", backend_cors()),
        ),
    ];
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (label, door, request, (status, body, cors)) in cases {
        let got = answer(door, request).await;
        let cors_got = got.cors();
        observed.push((label, (got.status, got.body, cors_got)));
        expected.push((label, (status, body.to_owned(), cors)));
    }
    assert_eq!(observed, expected);
    assert_eq!(
        seen.load(Ordering::SeqCst),
        1,
        "only the proxied row reaches Python"
    );
}

#[tokio::test]
async fn test_mode_echoes_every_origin_with_credentials() {
    let (backend, seen) = counting_backend().await;
    let claims = ClaimFamily::leak("cors_claims", CLAIMS, true);
    let table = table_family();
    let door = door_with(backend, &[claims, table], |state| {
        state.with_cors(CorsPolicy::from_config(&[], true))
    });
    let preflight_answer = answer(
        &door,
        preflight("/cors/after-unchecked", "POST", "null", &[]),
    )
    .await;
    let simple = answer(
        &door,
        request(
            "GET",
            "/cors-table/item",
            &[("origin", "https://anything.example")],
        ),
    )
    .await;
    assert_eq!(
        (preflight_answer, simple.status, simple.cors()),
        (
            allowed_preflight("null", None),
            200,
            simple_cors(Some("https://anything.example"), "Origin"),
        ),
        "test mode echoes the origin and never answers `*`"
    );
    assert_eq!(seen.load(Ordering::SeqCst), 0);
}

/// What the backend saw of one forwarded request: its Authorization, and whether it
/// carried the front-door proof.
type Forwarded = (Option<String>, bool);
/// A `Vary` row: label, door, request, and (status, CORS headers).
type VaryRow<'a> = (&'static str, &'a FrontDoor, Request<Body>, (u16, Pairs));

#[tokio::test]
async fn a_preflight_the_front_door_does_not_own_reaches_python_unauthenticated() {
    let (backend, seen) = recording_backend().await;
    let claims = ClaimFamily::leak("cors_claims", CLAIMS, true);
    let table = table_family();
    let door = door(backend, &[claims, table]);
    let key = format!("Bearer {}", api_key_format::generate());
    let forged_proof = ("x-gobby-front-door", "forged-proof");
    // Python's CORS layer answers every preflight before authentication, so a credential
    // the front door would refuse reaches Python as it was sent.
    let cases: [(&str, Request<Body>, &str); 6] = [
        (
            "malformed authorization, python path",
            preflight("/api/tasks", "GET", ORIGIN, &[("authorization", MALFORMED)]),
            MALFORMED,
        ),
        (
            "unresolvable key, python path",
            preflight(
                "/api/tasks",
                "GET",
                ORIGIN,
                &[("authorization", key.as_str())],
            ),
            key.as_str(),
        ),
        (
            "malformed authorization, sibling of a claimed method",
            preflight(
                "/cors/after-unchecked",
                "GET",
                ORIGIN,
                &[("authorization", MALFORMED)],
            ),
            MALFORMED,
        ),
        (
            "malformed authorization, route-table default",
            preflight(
                "/cors-table/item",
                "GET",
                ORIGIN,
                &[("authorization", MALFORMED)],
            ),
            MALFORMED,
        ),
        (
            "malformed authorization, unparsable method",
            preflight(
                "/api/tasks",
                "GE T",
                ORIGIN,
                &[("authorization", MALFORMED)],
            ),
            MALFORMED,
        ),
        (
            "forged front-door proof",
            preflight(
                "/api/tasks",
                "GET",
                ORIGIN,
                &[("authorization", MALFORMED), forged_proof],
            ),
            MALFORMED,
        ),
    ];
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (label, request, authorization) in cases {
        let before = seen.lock().expect("recorded requests").len();
        let got = answer(&door, request).await;
        let forwarded: Vec<Forwarded> = seen.lock().expect("recorded requests")[before..]
            .iter()
            .map(|headers| {
                (
                    headers
                        .get("authorization")
                        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned()),
                    headers.contains_key("x-gobby-front-door"),
                )
            })
            .collect();
        observed.push((label, got.status, got.body, forwarded));
        expected.push((
            label,
            200,
            "backend".to_owned(),
            vec![(Some(authorization.to_owned()), false)],
        ));
    }
    assert_eq!(observed, expected);
    assert_eq!(
        (claims.runs(), table.hits()),
        (0, 0),
        "no native handler runs for a preflight"
    );
}

/// The no-worker form has no Python to forward a preflight to, so the front door answers it as
/// Python would. Python's answer comes from Starlette's `CORSMiddleware`, the app's outermost
/// layer (`src/gobby/servers/app_factory.py:203-212`, "preflight requests do not require
/// authentication"). It answers every preflight before routing, so a path no route claims
/// gets the same 200, or 400 for a disallowed origin, as a claimed one, never the 404 of its
/// plain requests.
#[tokio::test]
async fn the_no_worker_form_answers_every_preflight_as_pythons_cors_layer_does() {
    let (backend, seen) = counting_backend().await;
    let table = table_family();
    let door = door_with(backend, &[table], |mut state| {
        state.client =
            gobby_daemon::front_door::proxy::client_for(gobby_daemon::startup::StartForm::NoWorker);
        state
    });
    let cases: [(&str, Request<Body>, Answer); 3] = [
        (
            "python-only path",
            preflight(
                "/api/tasks",
                "GET",
                ORIGIN,
                &[("access-control-request-headers", "x-custom")],
            ),
            allowed_preflight(ORIGIN, Some("x-custom")),
        ),
        (
            "route-table default",
            preflight("/cors-table/item", "GET", ORIGIN, &[]),
            allowed_preflight(ORIGIN, None),
        ),
        (
            "foreign origin",
            preflight("/api/tasks", "GET", FOREIGN, &[]),
            Answer {
                status: 400,
                body: "Disallowed CORS origin".to_owned(),
                headers: preflight_headers(None, None),
            },
        ),
    ];
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (label, request, want) in cases {
        observed.push((label, answer(&door, request).await));
        expected.push((label, want));
    }
    assert_eq!(observed, expected);
    assert_eq!(
        (seen.load(Ordering::SeqCst), table.hits()),
        (0, 0),
        "nothing is forwarded and no native handler runs"
    );
}

#[tokio::test]
async fn front_door_responses_vary_on_origin_as_starlettes_do() {
    let (backend, seen) = counting_backend().await;
    let table = table_family();
    let door = door(backend, &[table]);
    let unreachable = door_with(unreachable_backend().await, &[table], |state| state);
    let vary_only = |vary: &str| pairs(&[("vary", vary)]);
    // Starlette appends `Origin` to `Vary` on every response, with or without an
    // `Origin`; credentials and the echoed origin come only with an `Origin`.
    let cases: [VaryRow<'_>; 8] = [
        (
            "authenticate 401, no origin",
            &door,
            request("GET", "/api/tasks", &[("authorization", MALFORMED)]),
            (401, vary_only("Origin")),
        ),
        (
            "native handler, no origin",
            &door,
            request("GET", "/cors-table/item", &[]),
            (200, vary_only("Origin")),
        ),
        (
            "handler vary, no origin",
            &door,
            request("GET", "/cors-table/vary", &[]),
            (200, vary_only("Accept-Encoding, Origin")),
        ),
        (
            "native handler, foreign origin",
            &door,
            request("GET", "/cors-table/item", &[("origin", FOREIGN)]),
            (200, simple_cors(None, "Origin")),
        ),
        // Python produced this response, so it passes through as the backend sent it.
        (
            "proxied response, no origin",
            &door,
            request("GET", "/api/tasks", &[]),
            (200, backend_cors()),
        ),
        // With no backend to answer, the front door makes the response itself.
        (
            "unreachable backend, no origin",
            &unreachable,
            request("GET", "/api/tasks", &[]),
            (503, vary_only("Origin")),
        ),
        (
            "unreachable backend, allowed origin",
            &unreachable,
            request("GET", "/api/tasks", &[("origin", ORIGIN)]),
            (503, simple_cors(Some(ORIGIN), "Origin")),
        ),
        (
            "unreachable backend, foreign origin",
            &unreachable,
            request("GET", "/api/tasks", &[("origin", FOREIGN)]),
            (503, simple_cors(None, "Origin")),
        ),
    ];
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (label, door, request, (status, cors)) in cases {
        let got = answer(door, request).await;
        observed.push((label, (got.status, got.cors())));
        expected.push((label, (status, cors)));
    }
    assert_eq!(observed, expected);
    assert_eq!(
        seen.load(Ordering::SeqCst),
        1,
        "only the proxied row reaches Python"
    );
}
