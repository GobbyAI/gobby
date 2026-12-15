//! Native claims, the route table and admission read the request path as Python reads it.
//!
//! uvicorn percent-decodes the request target once (`urllib.parse.unquote`) before
//! Starlette routes it, and Python's `request_path` and `AuthMiddleware` read that decoded
//! path. So `/%6Dcp` is Python's `/mcp`, in either hex case, while `/MCP` and `/%256Dcp`
//! are other paths. The front door decides every native claim, every route-table lookup and
//! router match, every preflight ownership check and the protected and public path classes
//! on that same decoded form, so no encoded spelling of a native path reaches Python
//! unclaimed. An encoding that does not round-trip (an encoded `/`, NUL, or bytes that are
//! not UTF-8) under a native claim or a native route-table prefix is refused with 400. A
//! request no native family claims reaches Python with its raw path untouched.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use axum::routing::get;
use bytes::Bytes;
use gobby_core::admission::{self, Admission, Caller};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::registry::{FAMILIES, surfaces};
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::Value;
use tokio::net::TcpListener;

/// An origin Python's default CORS configuration allows.
const ORIGIN: &str = "http://localhost:5173";

const HOST: &str = "127.0.0.1:60887";

const PEER: &str = "127.0.0.1:4000";

const BACKEND: &str = "backend";
const TABLE: &str = "table";

/// What a claim handler reports for an API key `AnyKey` resolves.
const API_KEY: &str = "native api_key user-1";

/// What a claim handler reports for an unchecked claim, which carries no admission.
const UNCHECKED: &str = "native rejected 503 admission_unavailable";

const MISSING_AUTH: &str = "401 missing_auth";

/// Every refusal of a path that does not round-trip reads as its status alone.
const NOT_ROUND_TRIP: &str = "400";

/// Claim rows of every path shape, under protected, public and unprotected paths.
static CLAIMS: &[RouteClaim] = &[
    RouteClaim {
        method: None,
        path: PathMatch::Exact("/mcp"),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: Some(Method::POST),
        path: PathMatch::Exact("/api/mcp/tools/cancel"),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: None,
        path: PathMatch::Segment("/decoded/segment"),
        gate: Gate::BeforeRefusal,
        credential: Credential::Unchecked,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: None,
        path: PathMatch::RawPrefix("/decoded/raw-"),
        gate: Gate::AfterRefusal,
        credential: Credential::Unchecked,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: None,
        path: PathMatch::Exact("/api/auth/decoded"),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
];

/// One after-authenticate row that claims every path, so only admission varies.
static ANY_PATH: &[RouteClaim] = &[RouteClaim {
    method: None,
    path: PathMatch::Any,
    gate: Gate::AfterRefusal,
    credential: Credential::AfterAuthenticate,
    peer: PeerRule::Any,
    kind: Kind::Any,
}];

/// A claim-phase family that answers `native` and the admission its handler read.
struct ClaimFamily {
    name: &'static str,
    claims: &'static [RouteClaim],
    runs: AtomicUsize,
}

impl ClaimFamily {
    fn leak(name: &'static str, claims: &'static [RouteClaim]) -> &'static ClaimFamily {
        Box::leak(Box::new(ClaimFamily {
            name,
            claims,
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

    fn serve_claim<'a>(
        &'a self,
        _state: &'a FrontDoorState,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            self.runs.fetch_add(1, Ordering::SeqCst);
            let (parts, _) = request.into_parts();
            let body = format!("native {}", summary(admission::of(&parts)));
            Err(Response::new(Body::from(body)))
        })
    }
}

/// A route-table family answering `table` on one item route, counting its runs. It owns
/// the preflight of that item route.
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
            TABLE
        };
        Router::new().route(self.item, get(handler).post(handler))
    }

    fn default_backend(&self) -> RouteBackend {
        self.backend
    }

    fn preflight_owned(&self, _method: &Method, path: &str) -> bool {
        path == self.item
    }
}

/// The Native route-table entry every table row uses, under Python's protected `/api/`.
fn native_table() -> &'static TableFamily {
    TableFamily::leak(
        "decoded_table",
        &["/api/decoded-table"],
        "/api/decoded-table/item",
        RouteBackend::Native,
    )
}

/// A route-table entry whose backend is Proxy, so none of its requests is native.
fn proxy_table() -> &'static TableFamily {
    TableFamily::leak(
        "decoded_proxy",
        &["/api/decoded-proxy"],
        "/api/decoded-proxy/item",
        RouteBackend::Proxy,
    )
}

/// One admission in a few words: the caller class and its user, `unauthenticated`, or a
/// refusal's status and code.
fn summary(admission: &Admission) -> String {
    match admission {
        Admission::Admitted(Caller::ApiKey { user_id, .. }) => format!("api_key {user_id}"),
        Admission::Admitted(other) => format!("{:?}", other.class()),
        Admission::Unauthenticated => "unauthenticated".to_owned(),
        Admission::Rejected(refusal) => format!(
            "rejected {} {}",
            refusal.status.as_u16(),
            refusal.code.unwrap_or("-")
        ),
    }
}

/// The raw path and query of every request the stub backend saw, in order.
type Seen = Arc<Mutex<Vec<String>>>;

/// A backend that answers every request with 200 `backend` and records its raw target.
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
                    let target = request
                        .uri()
                        .path_and_query()
                        .map_or_else(|| request.uri().path().to_owned(), ToString::to_string);
                    record.lock().expect("backend record").push(target);
                    async {
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(
                            BACKEND.as_bytes(),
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

fn take_forwarded(seen: &Seen) -> Vec<String> {
    std::mem::take(&mut *seen.lock().expect("backend record"))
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

/// A front door over `families`, every key resolving through [`AnyKey`].
fn door(backend: SocketAddr, families: &[&'static dyn RouteFamily<FrontDoorState>]) -> FrontDoor {
    let resolver: Arc<dyn KeyResolver> = Arc::new(AnyKey);
    let auth = Arc::new(
        AuthState::new("boot-secret".into(), Some(resolver), Default::default())
            .expect("auth state"),
    );
    let state = FrontDoorState::new(backend, BackendState::Down, auth);
    let table = RouteTable::new(families, &BTreeMap::new(), &state);
    FrontDoor::new(state, table)
}

/// A request from an allowed origin to a loopback Host, carrying `pairs`.
fn request(method: Method, target: &str, pairs: &[(&'static str, &str)]) -> Request<Body> {
    let mut headers = HeaderMap::new();
    headers.insert("host", HeaderValue::from_static(HOST));
    headers.insert("origin", HeaderValue::from_static(ORIGIN));
    for (name, value) in pairs {
        headers.append(
            *name,
            HeaderValue::from_str(value).expect("a fixture header value"),
        );
    }
    let mut request = Request::builder()
        .method(method)
        .uri(target)
        .body(Body::empty())
        .expect("a request");
    *request.headers_mut() = headers;
    request
}

/// A CORS preflight from the allowed origin asking for `requested`.
fn preflight(target: &str, requested: &str) -> Request<Body> {
    request(
        Method::OPTIONS,
        target,
        &[("access-control-request-method", requested)],
    )
}

/// The answer in a few words: a success's body, `400` for a refused path, or a refusal's
/// status and `code`.
async fn outcome(door: &FrontDoor, request: Request<Body>) -> String {
    let peer: SocketAddr = PEER.parse().expect("loopback peer");
    let response = door.handle(request, peer, false).await;
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    if status.is_success() {
        return String::from_utf8_lossy(&bytes).into_owned();
    }
    if status == StatusCode::BAD_REQUEST {
        return NOT_ROUND_TRIP.to_owned();
    }
    let code = serde_json::from_slice::<Value>(&bytes)
        .ok()
        .and_then(|body| body.get("code").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_default();
    format!("{} {code}", status.as_u16())
}

fn bearer_key() -> String {
    format!("Bearer {}", api_key_format::generate())
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

/// Runs every row with an API key and returns each label with its outcome.
async fn run_rows(door: &FrontDoor, rows: &[(Method, &str)]) -> Vec<(String, String)> {
    let key = bearer_key();
    let mut actual = Vec::new();
    for (method, target) in rows {
        let answer = outcome(
            door,
            request(method.clone(), target, &[("authorization", &key)]),
        )
        .await;
        actual.push((format!("{method} {target}"), answer));
    }
    actual
}

fn labelled(rows: &[(Method, &str, &str)]) -> Vec<(String, String)> {
    rows.iter()
        .map(|(method, target, answer)| (format!("{method} {target}"), (*answer).to_owned()))
        .collect()
}

/// Every claim shape matches the decoded path in either hex case, with the query left out,
/// and nothing that decodes to another path is claimed. A Native route-table entry is found
/// and routed on the decoded path, whether the escape sits in its prefix or past it; a Proxy
/// entry and an unclaimed path reach Python with their raw targets.
#[tokio::test]
async fn encoded_spellings_of_a_native_path_are_served_natively_and_its_neighbours_reach_python() {
    let (backend, seen) = recording_backend().await;
    let claims = ClaimFamily::leak("decoded_claims", CLAIMS);
    let table = native_table();
    let proxied = proxy_table();
    let door = door(backend, &[claims, table, proxied]);
    let expected_rows: Vec<(Method, &str, &str)> = vec![
        // An exact row on any method.
        (Method::GET, "/mcp", API_KEY),
        (Method::GET, "/%6Dcp", API_KEY),
        (Method::GET, "/%6dcp", API_KEY),
        (Method::GET, "/m%63%70", API_KEY),
        (Method::GET, "/mcp?x=1", API_KEY),
        (Method::GET, "/%6Dcp?x=1", API_KEY),
        (Method::POST, "/%6Dcp", API_KEY),
        (Method::GET, "/mcp/", BACKEND),
        (Method::GET, "/mcp/x", BACKEND),
        (Method::GET, "/%6Dcp/", BACKEND),
        (Method::GET, "/%6Dcp/x", BACKEND),
        (Method::GET, "/MCP", BACKEND),
        (Method::GET, "/%256Dcp", BACKEND),
        // An exact row on one method.
        (Method::POST, "/api/mcp/tools/cancel", API_KEY),
        (Method::POST, "/api/mcp/tools/%63ancel", API_KEY),
        (Method::POST, "/%61pi/mcp/tools/cancel", API_KEY),
        (Method::POST, "/api/mcp/tools/cancel?x=1", API_KEY),
        (Method::GET, "/api/mcp/tools/cancel", BACKEND),
        (Method::GET, "/api/mcp/tools/%63ancel", BACKEND),
        // A segment row.
        (Method::GET, "/decoded/segment", UNCHECKED),
        (Method::GET, "/decoded/%73egment", UNCHECKED),
        (Method::GET, "/%64ecoded/segment/x", UNCHECKED),
        (Method::GET, "/decoded/segment/%78", UNCHECKED),
        (Method::GET, "/decoded/segmentx", BACKEND),
        (Method::GET, "/decoded/%73egmentx", BACKEND),
        // A raw prefix row.
        (Method::GET, "/decoded/raw-x", UNCHECKED),
        (Method::GET, "/decoded/raw%2Dx", UNCHECKED),
        (Method::GET, "/decoded/raw%2dx", UNCHECKED),
        (Method::GET, "/decoded/rawx", BACKEND),
        // A Native route-table entry: the prefix lookup and the router match.
        (Method::GET, "/api/decoded-table/item", TABLE),
        (Method::GET, "/api/decoded-table/%69tem", TABLE),
        (Method::GET, "/api/decoded-table/ite%6d", TABLE),
        (Method::GET, "/%61pi/decoded-table/item", TABLE),
        (Method::POST, "/api/decoded%2Dtable/item", TABLE),
        (Method::GET, "/api/decoded-table/%6Fther", BACKEND),
        // A Proxy entry and a path no family claims.
        (Method::GET, "/api/decoded-proxy/%69tem", BACKEND),
        (Method::GET, "/api/elsewhere/%69tem?x=%41", BACKEND),
    ];
    let rows: Vec<(Method, &str)> = expected_rows
        .iter()
        .map(|(method, target, _)| (method.clone(), *target))
        .collect();
    let actual = run_rows(&door, &rows).await;
    assert_eq!(actual, labelled(&expected_rows));
    // Seven claimed `/mcp` rows, four claimed `/api/mcp` POSTs and seven unchecked rows.
    assert_eq!(claims.runs(), 7 + 4 + 7);
    assert_eq!((table.hits(), proxied.hits()), (5, 0));
    assert_eq!(
        take_forwarded(&seen),
        strings(&[
            "/mcp/",
            "/mcp/x",
            "/%6Dcp/",
            "/%6Dcp/x",
            "/MCP",
            "/%256Dcp",
            "/api/mcp/tools/cancel",
            "/api/mcp/tools/%63ancel",
            "/decoded/segmentx",
            "/decoded/%73egmentx",
            "/decoded/rawx",
            "/api/decoded-table/%6Fther",
            "/api/decoded-proxy/%69tem",
            "/api/elsewhere/%69tem?x=%41",
        ])
    );
}

/// An encoded `/`, NUL or bytes that are not UTF-8 under a native claim or a Native
/// route-table prefix are refused with 400 before any handler runs. The same encodings on a
/// Proxy entry or on a path no family claims reach Python untouched.
#[tokio::test]
async fn a_path_that_does_not_round_trip_under_a_native_claim_is_refused() {
    let (backend, seen) = recording_backend().await;
    let claims = ClaimFamily::leak("decoded_claims", CLAIMS);
    let table = native_table();
    let proxied = proxy_table();
    let door = door(backend, &[claims, table, proxied]);
    let expected_rows: Vec<(Method, &str, &str)> = vec![
        (Method::POST, "/api/mcp/tools%2Fcancel", NOT_ROUND_TRIP),
        (Method::POST, "/api/mcp/tools%2fcancel", NOT_ROUND_TRIP),
        (Method::GET, "/decoded/segment/a%2Fb", NOT_ROUND_TRIP),
        (Method::GET, "/decoded/segment/%00", NOT_ROUND_TRIP),
        (Method::GET, "/decoded/segment/%FF", NOT_ROUND_TRIP),
        (Method::GET, "/decoded/segment/%C3", NOT_ROUND_TRIP),
        (Method::GET, "/decoded/raw-%2F", NOT_ROUND_TRIP),
        (Method::GET, "/decoded/raw-%00", NOT_ROUND_TRIP),
        (Method::GET, "/decoded/raw-%fe", NOT_ROUND_TRIP),
        (Method::GET, "/api/decoded-table/a%2Fb", NOT_ROUND_TRIP),
        (Method::GET, "/api/decoded-table/%00", NOT_ROUND_TRIP),
        (Method::GET, "/api/decoded-table/%FF", NOT_ROUND_TRIP),
        (Method::GET, "/%61pi/decoded-table/%C3%28", NOT_ROUND_TRIP),
        (Method::GET, "/api/decoded-proxy/a%2Fb", BACKEND),
        (Method::GET, "/api/decoded-proxy/%FF", BACKEND),
        (Method::GET, "/api/elsewhere/a%2Fb", BACKEND),
        (Method::GET, "/api/elsewhere/%00", BACKEND),
        (Method::GET, "/api/elsewhere/%FF", BACKEND),
    ];
    let rows: Vec<(Method, &str)> = expected_rows
        .iter()
        .map(|(method, target, _)| (method.clone(), *target))
        .collect();
    let actual = run_rows(&door, &rows).await;
    assert_eq!(actual, labelled(&expected_rows));
    assert_eq!((claims.runs(), table.hits(), proxied.hits()), (0, 0, 0));
    assert_eq!(
        take_forwarded(&seen),
        strings(&[
            "/api/decoded-proxy/a%2Fb",
            "/api/decoded-proxy/%FF",
            "/api/elsewhere/a%2Fb",
            "/api/elsewhere/%00",
            "/api/elsewhere/%FF",
        ])
    );
}

/// With a claim that matches every path, only admission varies: Python's protected prefixes
/// and its public paths and prefixes are read on the decoded path. A path that only decodes
/// to an escape is another path, so it keeps its own class.
#[tokio::test]
async fn admission_reads_the_protected_and_public_classes_of_the_decoded_path() {
    let (backend, seen) = recording_backend().await;
    let any = ClaimFamily::leak("decoded_any_path", ANY_PATH);
    let door = door(backend, &[any]);
    let unauthenticated = "native unauthenticated";
    let expected: Vec<(&str, &str)> = vec![
        ("/api/decoded", MISSING_AUTH),
        ("/%61pi/decoded", MISSING_AUTH),
        ("/%41pi/decoded", unauthenticated),
        ("/%6Dcp", MISSING_AUTH),
        ("/%6dcpx", MISSING_AUTH),
        ("/%6Demory", MISSING_AUTH),
        ("/memor%79/x", MISSING_AUTH),
        ("/%2561pi/decoded", unauthenticated),
        ("/api/health", unauthenticated),
        ("/api/%68ealth", unauthenticated),
        ("/api/auth/decoded", unauthenticated),
        ("/api/%61uth/decoded", unauthenticated),
        ("/api/auth%2Ddecoded", MISSING_AUTH),
        ("/api/runtime/handshake/%63hallenge", unauthenticated),
        ("/%61ssets/x", unauthenticated),
        ("/f%61vicon.ico", unauthenticated),
    ];
    let mut actual = Vec::new();
    for (target, _) in &expected {
        let answer = outcome(&door, request(Method::GET, target, &[])).await;
        actual.push((*target, answer));
    }
    let expected: Vec<(&str, String)> = expected
        .into_iter()
        .map(|(target, answer)| (target, answer.to_owned()))
        .collect();
    assert_eq!(actual, expected);
    assert_eq!(take_forwarded(&seen), Vec::<String>::new());
}

/// A preflight on an encoded spelling of a claimed path, or of a route-table path whose
/// family owns its preflight, is answered by the front door as its plain spelling is. A
/// preflight no claim would serve is forwarded with its raw target.
#[tokio::test]
async fn a_preflight_on_an_encoded_native_path_is_answered_by_the_front_door() {
    let (backend, seen) = recording_backend().await;
    let claims = ClaimFamily::leak("decoded_claims", CLAIMS);
    let table = native_table();
    let door = door(backend, &[claims, table]);
    let rows: [(&str, &str); 12] = [
        ("/mcp", "GET"),
        ("/%6Dcp", "GET"),
        ("/%6dcp", "GET"),
        ("/api/mcp/tools/cancel", "POST"),
        ("/api/mcp/tools/%63ancel", "POST"),
        ("/%61pi/mcp/tools/cancel", "POST"),
        ("/api/decoded-table/item", "GET"),
        ("/api/decoded-table/%69tem", "GET"),
        ("/%61pi/decoded-table/item", "GET"),
        ("/%6Dcp/", "GET"),
        ("/api/mcp/tools/%63ancel", "GET"),
        ("/api/decoded-table/%6Fther", "GET"),
    ];
    let mut actual = Vec::new();
    for (target, requested) in rows {
        let peer: SocketAddr = PEER.parse().expect("loopback peer");
        let response = door.handle(preflight(target, requested), peer, false).await;
        let allowed = response
            .headers()
            .get("access-control-allow-origin")
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let status = response.status().as_u16();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("response body")
            .to_bytes();
        let answer = if body.as_ref() == BACKEND.as_bytes() {
            BACKEND.to_owned()
        } else {
            format!("front door {status} {}", allowed.unwrap_or_default())
        };
        actual.push((format!("{requested} {target}"), answer));
    }
    let front_door = format!("front door 200 {ORIGIN}");
    let expected: Vec<(String, String)> = rows
        .iter()
        .enumerate()
        .map(|(index, (target, requested))| {
            let answer = if index < 9 {
                front_door.clone()
            } else {
                BACKEND.to_owned()
            };
            (format!("{requested} {target}"), answer)
        })
        .collect();
    assert_eq!(actual, expected);
    assert_eq!((claims.runs(), table.hits()), (0, 0));
    assert_eq!(
        take_forwarded(&seen),
        strings(&[
            "/%6Dcp/",
            "/api/mcp/tools/%63ancel",
            "/api/decoded-table/%6Fther"
        ])
    );
}

/// Every spelling of `path` that escapes one character: the first letter or digit of each
/// segment in upper-case hex, and the last character other than `/` whose hex has a letter
/// in lower case. An escaped `/` does not round-trip, so no spelling escapes one.
fn encoded_spellings(path: &str) -> Vec<String> {
    let mut spellings = Vec::new();
    let mut segment_start = true;
    for (index, character) in path.char_indices() {
        if character == '/' {
            segment_start = true;
            continue;
        }
        if segment_start && character.is_ascii_alphanumeric() {
            spellings.push(escape_at(path, index, true));
        }
        segment_start = false;
    }
    if let Some((index, _)) = path.char_indices().rev().find(|(_, character)| {
        character.is_ascii()
            && *character != '/'
            && format!("{:02x}", u32::from(*character)).contains(char::is_alphabetic)
    }) {
        spellings.push(escape_at(path, index, false));
    }
    spellings
}

fn escape_at(path: &str, index: usize, upper: bool) -> String {
    let byte = path.as_bytes()[index];
    let escape = if upper {
        format!("%{byte:02X}")
    } else {
        format!("%{byte:02x}")
    };
    format!("{}{escape}{}", &path[..index], &path[index + 1..])
}

/// A plain path a claim row matches.
fn plain_path(claim: &RouteClaim) -> Option<String> {
    match claim.path {
        PathMatch::Exact(path) | PathMatch::Segment(path) | PathMatch::Template(path) => {
            Some(path.to_owned())
        }
        PathMatch::RawPrefix(prefix) => Some(format!("{prefix}decoded")),
        PathMatch::Any | PathMatch::AnyExcept(_) => None,
    }
}

/// Every registered family's plain-request claim row answers each encoded spelling of its
/// path as it answers the plain path: with the same status, and with the backend seeing the
/// same number of requests. `POST /api/runtime/%68andshake/challenge` is one of them.
#[tokio::test]
async fn every_registered_claim_answers_its_encoded_spellings_as_its_plain_path() {
    let (backend, seen) = recording_backend().await;
    let door = door(backend, FAMILIES);
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    let mut challenge_spelled = false;
    for family in FAMILIES.iter().copied().chain(surfaces()) {
        for claim in family.route_claims() {
            let Some(path) = plain_path(claim) else {
                continue;
            };
            if claim.kind == Kind::UpgradeOnly {
                continue;
            }
            let method = claim.method.clone().unwrap_or(Method::GET);
            let answer = |target: String| {
                let door = &door;
                let seen = &seen;
                let method = method.clone();
                async move {
                    let status = door
                        .handle(
                            request(method, &target, &[]),
                            PEER.parse().expect("loopback peer"),
                            false,
                        )
                        .await
                        .status()
                        .as_u16();
                    (status, take_forwarded(seen).len())
                }
            };
            let plain = answer(path.clone()).await;
            for spelling in encoded_spellings(&path) {
                challenge_spelled |= spelling == "/api/runtime/%68andshake/challenge";
                let label = format!("{} {method} {spelling}", family.name());
                actual.push((label.clone(), answer(spelling).await));
                expected.push((label, plain));
            }
        }
    }
    assert!(challenge_spelled, "the runtime challenge row is swept");
    assert_eq!(actual, expected);
}

/// A node door's status and the hub paths the request sent.
#[cfg(unix)]
type NodeAnswer = (u16, Vec<String>);

/// A node's own door reads the decoded path too: an encoded spelling of its loopback-only
/// internal prefix is refused locally, and encoded spellings of the hook ingress and the
/// runtime challenge are served as their plain spellings are. A neighbour path reaches the
/// hub with its raw target.
#[cfg(unix)]
#[tokio::test]
async fn a_node_door_reads_the_decoded_path() {
    use super::node_support::{NODE_KEY, NodeHome, fake_hub::FakeHub};
    use gobby_daemon::nodes::hooks::ledger::Ledger;
    use serde_json::json;

    let hub = FakeHub::start().await.expect("fake hub");
    let accepted = json!({"decision": "allow", "reason": "node hook accepted"});
    hub.script(
        "/api/hooks/execute",
        vec![
            (StatusCode::OK, accepted.clone()),
            (StatusCode::OK, accepted.clone()),
        ],
    );
    let node = NodeHome::new(&hub).expect("node home");
    let door = FrontDoor::node(node.node.clone(), false);
    let hook = json!({"hook_type": "pre_tool_use", "response_capability": "hook-response.v1"});
    let challenge = json!({"nonce": "aGVsbG8", "kind": "interactive"});
    let internal = json!({"command": "x", "payload": {}});
    // Each target, its body, and what the node answers with the hub paths it sent.
    let rows: [(&str, &Value, NodeAnswer); 9] = [
        ("/api/internal/nodes/x/commands", &internal, (404, vec![])),
        ("/api/internal/%6Eodes/x/commands", &internal, (404, vec![])),
        ("/%61pi/internal/nodes/x/commands", &internal, (404, vec![])),
        (
            "/api/hooks/execute",
            &hook,
            (200, strings(&["/api/hooks/execute"])),
        ),
        (
            "/api/hooks/%65xecute",
            &hook,
            (200, strings(&["/api/hooks/execute"])),
        ),
        (
            "/api/runtime/handshake/challenge",
            &challenge,
            (200, vec![]),
        ),
        (
            "/api/runtime/handshake/%63hallenge",
            &challenge,
            (200, vec![]),
        ),
        (
            "/api/runtime/%68andshake/challenge",
            &challenge,
            (200, vec![]),
        ),
        (
            "/api/runtime/handshake/%63hallengex",
            &challenge,
            (404, strings(&["/api/runtime/handshake/%63hallengex"])),
        ),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (index, (target, body, answer)) in rows.iter().enumerate() {
        let before = hub.requests().len();
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(*target)
            .header("content-type", "application/json");
        // The challenge refuses any credential sent before its proof, so only the hook and
        // internal rows carry the node key.
        if !std::ptr::eq(*body, &challenge) {
            request = request
                .header("authorization", format!("Bearer {NODE_KEY}"))
                .header("x-gobby-envelope-id", format!("decoded-envelope-{index}"));
        }
        let request = request
            .body(Body::from(serde_json::to_vec(body).expect("a JSON body")))
            .expect("a node request");
        let status = door
            .handle(request, PEER.parse().expect("loopback peer"), false)
            .await
            .status()
            .as_u16();
        let paths: Vec<String> = hub.requests()[before..]
            .iter()
            .map(|request| request.path.clone())
            .collect();
        actual.push(((*target).to_owned(), (status, paths)));
        expected.push(((*target).to_owned(), answer.clone()));
    }
    assert_eq!(actual, expected);
    let ledger = Ledger::new(node.home.path().join("hooks/inbox"));
    let marker = ledger
        .marker("decoded-envelope-4")
        .await
        .expect("the encoded hook marker");
    assert_eq!(
        marker.as_ref().map(|marker| marker["status"].clone()),
        Some(json!("processed"))
    );
    hub.shutdown().await;
}
