//! Native admission at the front door's serving points.
//!
//! Every request a native family claims carries the verified [`Admission`] before the
//! family decides: a Native or Compare route-table entry reads it in `claims()`, and an
//! after-authenticate claim reads it in `serve_claim`. A claimed request whose admission is
//! `Rejected` is answered with the refusal, wrapped by CORS, and the native handler never
//! runs. An unclaimed request reaches Python unchanged, and proxied entries never see an
//! admission at all.
//!
//! The admission follows Python's order (auth_service.py `authenticate` and
//! `_legacy_rejection`): a class B cookie first, then a resolved API key, then the class A
//! `gobby_session` cookie. With no credential, Python's protected prefixes (`/api/`, `/mcp`,
//! `/memory`, matched with a raw `startswith`) outside its public paths and prefixes are
//! refused with 401 and the login guidance (middleware/auth.py:34-56, 183-194). Everywhere
//! else, a missing or refused credential reads as `Unauthenticated`.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, Request, Response};
use axum::routing::get;
use bytes::Bytes;
use gobby_core::admission::{
    self, Admission, AgentClaims, BrowserScope, Caller, LOGIN_GUIDANCE, ObjectScope,
};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use gobby_daemon::front_door::admission::agent::AuthorityUnavailable;
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::admission::cookie::SessionCookieVerifier;
use gobby_daemon::front_door::auth::{
    AuthState, KeyIdentity, KeyResolver, ResolveFuture, authenticated_headers,
};
use gobby_daemon::front_door::compare::{CompareLog, log_path};
use gobby_daemon::front_door::health::{BackendState, HealthFamily};
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_runtime::RuntimeFamily;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::Value;
use tokio::net::TcpListener;

/// An origin Python's default CORS configuration allows.
const ORIGIN: &str = "http://localhost:5173";

/// A loopback Host, which a native class B decision requires.
const HOST: &str = "127.0.0.1:60887";

const PEER: &str = "127.0.0.1:4000";

/// A well-formed agent bearer the front door does not verify, as an expired seat token
/// renewing on the handshake route presents one.
const AGENT_BEARER: &str = "Bearer gobby-agent-v1.eyJraW5kIjoic2Vzc2lvbiJ9.c2ln";

/// An empty `gobby_session` value: a presented class A cookie that is refused without a
/// lookup.
const EMPTY_COOKIE: &str = "gobby_session=";

/// A class A cookie whose lookup needs the hub.
const CLASS_A_COOKIE: &str = "gobby_session=5f1c2a7e9b3d4c6f8a0b1c2d3e4f5a6b";

/// The admission an API key `AnyKey` resolves reads as.
const API_KEY: &str = "api_key user-1 machine-1 key-1";

/// What an absent admission reads as.
const UNAVAILABLE: &str = "rejected 503 admission_unavailable";

const NATIVE: &str = "native";
const BACKEND: &str = "backend";

/// Which requests a route-table family claims.
#[derive(Clone, Copy)]
enum ClaimRule {
    /// Every request the entry receives.
    Every,
    /// Only a request whose admission is `Admitted`, the way a family proxies every other
    /// caller.
    AdmittedOnly,
}

/// A route-table family that records the admission its `claims()` and its handler read.
struct TableFamily {
    name: &'static str,
    prefixes: &'static [&'static str],
    paths: &'static [&'static str],
    backend: RouteBackend,
    rule: ClaimRule,
    claimed: &'static Mutex<Vec<String>>,
    served: &'static Mutex<Vec<String>>,
}

impl TableFamily {
    fn leak(
        name: &'static str,
        prefixes: &'static [&'static str],
        paths: &'static [&'static str],
        backend: RouteBackend,
        rule: ClaimRule,
    ) -> &'static TableFamily {
        Box::leak(Box::new(TableFamily {
            name,
            prefixes,
            paths,
            backend,
            rule,
            claimed: Box::leak(Box::default()),
            served: Box::leak(Box::default()),
        }))
    }

    /// The admissions `claims()` and the handler read since the last call, in order.
    fn take(&self) -> (Vec<String>, Vec<String>) {
        (drain(self.claimed), drain(self.served))
    }
}

fn drain(seen: &Mutex<Vec<String>>) -> Vec<String> {
    std::mem::take(&mut *seen.lock().expect("admission record"))
}

/// Serves every route to a confined caller under the selector checks, so these cases
/// observe the admission wiring rather than a route scope.
struct EveryRoute;

impl BrowserScope for EveryRoute {
    fn object_scope(&self, _method: &Method, _path: &str) -> Option<ObjectScope> {
        Some(ObjectScope::ProjectSelector)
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
        let served = self.served;
        let handler = move |request: Request<Body>| async move {
            let (parts, _) = request.into_parts();
            record(served, &parts);
            NATIVE
        };
        self.paths.iter().fold(Router::new(), |router, path| {
            router.route(path, get(handler).post(handler))
        })
    }

    fn default_backend(&self) -> RouteBackend {
        self.backend
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&EveryRoute)
    }

    fn claims(&self, parts: &Parts) -> bool {
        record(self.claimed, parts);
        match self.rule {
            ClaimRule::Every => true,
            ClaimRule::AdmittedOnly => {
                matches!(admission::of(parts), Admission::Admitted(_))
            }
        }
    }
}

fn record(seen: &Mutex<Vec<String>>, parts: &Parts) {
    seen.lock()
        .expect("admission record")
        .push(summary(admission::of(parts)));
}

/// One admission in a word or a few: the caller class and its identity, `unauthenticated`,
/// or a refusal's status and code.
fn summary(admission: &Admission) -> String {
    match admission {
        Admission::Admitted(Caller::ApiKey {
            user_id,
            machine_id,
            key_id,
        }) => format!("api_key {user_id} {machine_id} {key_id}"),
        Admission::Admitted(Caller::Browser { user_id }) => format!("browser {user_id}"),
        Admission::Admitted(Caller::BrowserConfined(confinement)) => format!(
            "browser_confined {} {} {}",
            confinement.user_id,
            confinement.project_id,
            confinement.session_id.as_deref().unwrap_or("-")
        ),
        Admission::Admitted(other) => format!("{:?}", other.class()),
        Admission::Unauthenticated => "unauthenticated".to_owned(),
        Admission::Rejected(refusal) => format!(
            "rejected {} {}",
            refusal.status.as_u16(),
            refusal.code.unwrap_or("-")
        ),
    }
}

/// One claim per claim phase, plus an after-authenticate claim off the protected prefixes.
static PHASE_CLAIMS: &[RouteClaim] = &[
    RouteClaim {
        method: None,
        path: PathMatch::Exact("/wiring/before-unchecked"),
        gate: Gate::BeforeRefusal,
        credential: Credential::Unchecked,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: None,
        path: PathMatch::Exact("/api/wiring/before-authenticated"),
        gate: Gate::BeforeRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: None,
        path: PathMatch::Exact("/api/wiring/after-unchecked"),
        gate: Gate::AfterRefusal,
        credential: Credential::Unchecked,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: None,
        path: PathMatch::Exact("/api/wiring/after-authenticated"),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: None,
        path: PathMatch::Exact("/wiring/after-authenticated"),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    // Python's two signed routes (signed_request.py `_SIGNED_ROUTES`), claimed for every
    // method so a signed request on another method is observed too.
    RouteClaim {
        method: None,
        path: PathMatch::Exact("/api/admin/restart"),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
    RouteClaim {
        method: None,
        path: PathMatch::Exact("/api/admin/cron/protected-runs"),
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    },
];

/// A claim-phase family that records the admission `serve_claim` reads and answers
/// `native`.
struct ClaimFamily {
    served: Mutex<Vec<String>>,
}

impl ClaimFamily {
    fn leak() -> &'static ClaimFamily {
        Box::leak(Box::new(ClaimFamily {
            served: Mutex::default(),
        }))
    }
}

impl RouteFamily<FrontDoorState> for ClaimFamily {
    fn name(&self) -> &'static str {
        "wiring_claims"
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
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            let (parts, _) = request.into_parts();
            record(&self.served, &parts);
            Err(Response::new(Body::from(NATIVE)))
        })
    }
}

/// One request the stub backend saw: its path, its `Cookie` and `Authorization` headers,
/// and which of the headers authentication stamps it carried.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Forwarded {
    path: String,
    cookie: Option<String>,
    authorization: Option<String>,
    identity: Vec<&'static str>,
}

impl Forwarded {
    /// A request that reached the backend with no stamped identity.
    fn unstamped(path: &str, cookie: Option<&str>, authorization: Option<&str>) -> Self {
        Self {
            path: path.to_owned(),
            cookie: cookie.map(str::to_owned),
            authorization: authorization.map(str::to_owned),
            identity: Vec::new(),
        }
    }

    /// A request that reached the backend with the identity of a resolved API key.
    fn stamped(path: &str, authorization: &str) -> Self {
        Self {
            path: path.to_owned(),
            cookie: None,
            authorization: Some(authorization.to_owned()),
            identity: authenticated_headers().collect(),
        }
    }
}

type Seen = Arc<Mutex<Vec<Forwarded>>>;

/// A backend that answers every request with 200 `backend` and records it.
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
                    record.lock().expect("backend record").push(forwarded);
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

fn take_forwarded(seen: &Seen) -> Vec<Forwarded> {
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

/// A capability that is always live.
struct Live;

impl CapabilityLiveness for Live {
    fn try_is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async { Ok(true) })
    }
}

/// A pool whose hub is never reachable, built without connecting.
fn unreachable_pool() -> Arc<Pool> {
    Arc::new(
        Pool::build(
            "postgresql://test@127.0.0.1:1/test",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-admission-wiring-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("lazy pool"),
    )
}

/// A front door over `families`, every key resolving through [`AnyKey`].
fn door(
    backend: SocketAddr,
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    routes: &BTreeMap<String, RouteBackend>,
    configure: impl FnOnce(FrontDoorState) -> FrontDoorState,
) -> FrontDoor {
    let resolver: Arc<dyn KeyResolver> = Arc::new(AnyKey);
    let auth = Arc::new(
        AuthState::new("boot-secret".into(), Some(resolver), Default::default())
            .expect("auth state"),
    );
    let state = configure(FrontDoorState::new(backend, BackendState::Down, auth));
    let table = RouteTable::new(families, routes, &state);
    FrontDoor::new(state, table)
}

/// A request from an allowed origin to a loopback Host, carrying `pairs`.
fn request(method: Method, path: &str, pairs: &[(&'static str, &str)]) -> Request<Body> {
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
        .uri(path)
        .body(Body::empty())
        .expect("a request");
    *request.headers_mut() = headers;
    request
}

/// The answer a client saw: its status, its body, and the CORS origin it was allowed.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Answer {
    status: u16,
    body: String,
    allow_origin: Option<String>,
}

impl Answer {
    fn new(status: u16, body: &str, allow_origin: Option<&str>) -> Self {
        Self {
            status,
            body: body.to_owned(),
            allow_origin: allow_origin.map(str::to_owned),
        }
    }

    /// A 200 the front door made, decorated for the allowed origin.
    fn native() -> Self {
        Self::new(200, NATIVE, Some(ORIGIN))
    }

    /// Python's 200, passed through undecorated.
    fn backend() -> Self {
        Self::new(200, BACKEND, None)
    }

    /// The refusal the front door renders, decorated for the allowed origin.
    fn refused(status: u16, body: &str) -> Self {
        Self::new(status, body, Some(ORIGIN))
    }
}

async fn send(door: &FrontDoor, request: Request<Body>) -> Answer {
    let peer: SocketAddr = PEER.parse().expect("loopback peer");
    let response = door.handle(request, peer, false).await;
    let status = response.status().as_u16();
    let allow_origin = response
        .headers()
        .get("access-control-allow-origin")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    Answer {
        status,
        body: String::from_utf8_lossy(&bytes).into_owned(),
        allow_origin,
    }
}

/// Python's 401 body for a refusal whose code carries the login guidance.
fn login_refusal(code: &str) -> String {
    serde_json::json!({"error": LOGIN_GUIDANCE, "code": code}).to_string()
}

/// The status and `code` of a refusal body.
fn code_of(answer: &Answer) -> (u16, String) {
    let code = serde_json::from_str::<Value>(&answer.body)
        .ok()
        .and_then(|body| body.get("code").and_then(Value::as_str).map(str::to_owned))
        .unwrap_or_else(|| answer.body.clone());
    (answer.status, code)
}

fn bearer_key() -> String {
    format!("Bearer {}", api_key_format::generate())
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

/// What one disposition row observed: the admission `claims()` read, the admission the
/// handler read, the answer, and what reached the backend.
type Disposition = (Vec<String>, Vec<String>, Answer, Vec<Forwarded>);

#[tokio::test]
async fn a_claimed_request_is_served_or_refused_by_its_admission_and_an_unclaimed_one_reaches_python()
 {
    let (backend, seen) = recording_backend().await;
    let every = TableFamily::leak(
        "wiring_every",
        &["/api/wiring-every"],
        &["/api/wiring-every/item"],
        RouteBackend::Native,
        ClaimRule::Every,
    );
    let admitted = TableFamily::leak(
        "wiring_admitted",
        &["/api/wiring-admitted"],
        &["/api/wiring-admitted/item"],
        RouteBackend::Native,
        ClaimRule::AdmittedOnly,
    );
    let home = tempfile::tempdir().expect("runtime home");
    let runtime: &'static RuntimeFamily = Box::leak(Box::new(RuntimeFamily::new(
        unreachable_pool(),
        home.path().to_owned(),
    )));
    let routes = BTreeMap::from([
        ("health".to_owned(), RouteBackend::Native),
        ("runtime".to_owned(), RouteBackend::Native),
    ]);
    let door = door(
        backend,
        &[every, admitted, &HealthFamily, runtime],
        &routes,
        |state| state,
    );
    let key = bearer_key();
    let every_item = "/api/wiring-every/item";
    let admitted_item = "/api/wiring-admitted/item";
    let handshake = "/api/runtime/handshake";
    let rows: Vec<(&str, Request<Body>, &TableFamily)> = vec![
        (
            "claimed, api key",
            request(Method::GET, every_item, &[("authorization", &key)]),
            every,
        ),
        (
            "claimed, no credential",
            request(Method::GET, every_item, &[]),
            every,
        ),
        (
            "claimed, refused cookie",
            request(Method::POST, every_item, &[("cookie", EMPTY_COOKIE)]),
            every,
        ),
        (
            "admitted only, api key",
            request(Method::GET, admitted_item, &[("authorization", &key)]),
            admitted,
        ),
        (
            "admitted only, no credential",
            request(Method::GET, admitted_item, &[]),
            admitted,
        ),
        (
            "admitted only, refused cookie",
            request(Method::GET, admitted_item, &[("cookie", EMPTY_COOKIE)]),
            admitted,
        ),
        (
            "native health, no credential",
            request(Method::GET, "/api/health", &[]),
            every,
        ),
        (
            "runtime handshake, expired agent bearer",
            request(Method::POST, handshake, &[("authorization", AGENT_BEARER)]),
            every,
        ),
    ];
    let mut observed: Vec<(&str, Disposition)> = Vec::new();
    for (label, request, family) in rows {
        let answer = send(&door, request).await;
        let (claimed, served) = family.take();
        observed.push((label, (claimed, served, answer, take_forwarded(&seen))));
    }
    let expected: Vec<(&str, Disposition)> = vec![
        (
            "claimed, api key",
            (
                strings(&[API_KEY]),
                strings(&[API_KEY]),
                Answer::native(),
                vec![],
            ),
        ),
        (
            "claimed, no credential",
            (
                strings(&["rejected 401 missing_auth"]),
                vec![],
                Answer::refused(401, &login_refusal("missing_auth")),
                vec![],
            ),
        ),
        (
            "claimed, refused cookie",
            (
                strings(&["rejected 401 session_invalid"]),
                vec![],
                Answer::refused(401, &login_refusal("session_invalid")),
                vec![],
            ),
        ),
        (
            "admitted only, api key",
            (
                strings(&[API_KEY]),
                strings(&[API_KEY]),
                Answer::native(),
                vec![],
            ),
        ),
        (
            "admitted only, no credential",
            (
                strings(&["rejected 401 missing_auth"]),
                vec![],
                Answer::backend(),
                vec![Forwarded::unstamped(admitted_item, None, None)],
            ),
        ),
        (
            "admitted only, refused cookie",
            (
                strings(&["rejected 401 session_invalid"]),
                vec![],
                Answer::backend(),
                vec![Forwarded::unstamped(
                    admitted_item,
                    Some(EMPTY_COOKIE),
                    None,
                )],
            ),
        ),
        (
            "native health, no credential",
            (
                vec![],
                vec![],
                Answer::backend(),
                vec![Forwarded::unstamped("/api/health", None, None)],
            ),
        ),
        (
            "runtime handshake, expired agent bearer",
            (
                vec![],
                vec![],
                // The runtime family claims the refusal on its handshake (R25), as Python's
                // middleware refuses the bearer with 401.
                Answer::refused(401, &login_refusal("invalid_token")),
                vec![],
            ),
        ),
    ];
    assert_eq!(observed, expected);
}

/// The last compare record: its outcome, the native status and the proxied status.
fn last_record(home: &Path) -> (String, Option<u64>, Option<u64>) {
    let text = std::fs::read_to_string(log_path(home)).unwrap_or_default();
    let Some(line) = text.lines().last() else {
        return ("no record".to_owned(), None, None);
    };
    let record: Value = serde_json::from_str(line).expect("record line");
    (
        record["outcome"].as_str().unwrap_or_default().to_owned(),
        record["native_status"].as_u64(),
        record["proxied_status"].as_u64(),
    )
}

#[tokio::test]
async fn a_compare_entry_attaches_the_admission_to_its_native_leg_only() {
    let (backend, seen) = recording_backend().await;
    let compare = TableFamily::leak(
        "wiring_compare",
        &["/api/wiring-compare"],
        &["/api/wiring-compare/item"],
        RouteBackend::Compare,
        ClaimRule::Every,
    );
    let home = tempfile::tempdir().expect("compare home");
    let log = Arc::new(CompareLog::open(home.path()).expect("compare log"));
    let door = door(backend, &[compare], &BTreeMap::new(), |mut state| {
        state.compare_log = Some(log);
        state
    });
    let key = bearer_key();
    let item = "/api/wiring-compare/item";
    let rows = [
        (
            "GET, api key",
            request(Method::GET, item, &[("authorization", &key)]),
        ),
        ("GET, no credential", request(Method::GET, item, &[])),
        (
            "POST, api key",
            request(Method::POST, item, &[("authorization", &key)]),
        ),
    ];
    let mut observed = Vec::new();
    for (label, request) in rows {
        let answer = send(&door, request).await;
        let (claimed, served) = compare.take();
        observed.push((
            label,
            claimed,
            served,
            answer.body,
            take_forwarded(&seen),
            last_record(home.path()),
        ));
    }
    let expected = vec![
        (
            "GET, api key",
            strings(&[API_KEY]),
            strings(&[API_KEY]),
            BACKEND.to_owned(),
            vec![Forwarded::stamped(item, &key)],
            ("diff".to_owned(), Some(200), Some(200)),
        ),
        (
            "GET, no credential",
            strings(&["rejected 401 missing_auth"]),
            vec![],
            BACKEND.to_owned(),
            vec![Forwarded::unstamped(item, None, None)],
            ("diff".to_owned(), Some(401), Some(200)),
        ),
        (
            "POST, api key",
            strings(&[API_KEY]),
            vec![],
            BACKEND.to_owned(),
            vec![Forwarded::stamped(item, &key)],
            ("skipped".to_owned(), None, Some(200)),
        ),
    ];
    assert_eq!(observed, expected);
}

#[tokio::test]
async fn after_authenticate_claims_read_the_admission_and_unchecked_claims_read_none() {
    let (backend, seen) = recording_backend().await;
    let family = ClaimFamily::leak();
    let door = door(backend, &[family], &BTreeMap::new(), |state| state);
    let key = bearer_key();
    let rows = [
        (
            "before refusal, after authenticate, api key",
            request(
                Method::GET,
                "/api/wiring/before-authenticated",
                &[("authorization", &key)],
            ),
        ),
        (
            "after refusal, after authenticate, api key",
            request(
                Method::GET,
                "/api/wiring/after-authenticated",
                &[("authorization", &key)],
            ),
        ),
        (
            "after authenticate, protected, no credential",
            request(Method::GET, "/api/wiring/after-authenticated", &[]),
        ),
        (
            "after authenticate, unprotected, no credential",
            request(Method::GET, "/wiring/after-authenticated", &[]),
        ),
        (
            "unchecked before refusal, api key",
            request(
                Method::GET,
                "/wiring/before-unchecked",
                &[("authorization", &key)],
            ),
        ),
        (
            "unchecked after refusal, protected, no credential",
            request(Method::GET, "/api/wiring/after-unchecked", &[]),
        ),
    ];
    let mut observed = Vec::new();
    for (label, request) in rows {
        let answer = send(&door, request).await;
        observed.push((label, drain(&family.served), answer, take_forwarded(&seen)));
    }
    let expected = vec![
        (
            "before refusal, after authenticate, api key",
            strings(&[API_KEY]),
            Answer::native(),
            vec![],
        ),
        (
            "after refusal, after authenticate, api key",
            strings(&[API_KEY]),
            Answer::native(),
            vec![],
        ),
        (
            "after authenticate, protected, no credential",
            vec![],
            Answer::refused(401, &login_refusal("missing_auth")),
            vec![],
        ),
        (
            "after authenticate, unprotected, no credential",
            strings(&["unauthenticated"]),
            Answer::native(),
            vec![],
        ),
        (
            "unchecked before refusal, api key",
            strings(&[UNAVAILABLE]),
            Answer::native(),
            vec![],
        ),
        (
            "unchecked after refusal, protected, no credential",
            strings(&[UNAVAILABLE]),
            Answer::native(),
            vec![],
        ),
    ];
    assert_eq!(observed, expected);
}

/// Paths on each side of Python's public and protected lists, all routed to one family.
static PATH_CLASS_PATHS: &[&str] = &[
    "/",
    "/api/health",
    "/api/health/x",
    "/api/admin/startup-progress",
    "/api/runtime/signed-request/nonce",
    "/favicon.ico",
    "/logo.png",
    "/api/auth/wiring",
    "/api/authx",
    "/api/comms/webhooks/wiring",
    "/assets/wiring",
    "/assetsx",
    "/api/wiring",
    "/mcp",
    "/mcpx",
    "/memory-wiring",
    "/wiring",
];

#[tokio::test]
async fn a_missing_or_refused_credential_is_refused_only_on_a_protected_path() {
    let (backend, seen) = recording_backend().await;
    let family = TableFamily::leak(
        "wiring_paths",
        PATH_CLASS_PATHS,
        PATH_CLASS_PATHS,
        RouteBackend::Native,
        ClaimRule::Every,
    );
    let door = door(backend, &[family], &BTreeMap::new(), |state| state);
    let mut observed = Vec::new();
    for path in PATH_CLASS_PATHS {
        for (credential, pairs) in [
            ("none", &[][..]),
            ("refused cookie", &[("cookie", EMPTY_COOKIE)][..]),
        ] {
            let answer = send(&door, request(Method::GET, path, pairs)).await;
            let (_, served) = family.take();
            observed.push((*path, credential, code_of(&answer), served));
        }
    }
    assert!(take_forwarded(&seen).is_empty(), "every path is claimed");
    let protected = [
        "/api/health/x",
        "/api/authx",
        "/api/wiring",
        "/mcp",
        "/mcpx",
        "/memory-wiring",
    ];
    let expected: Vec<_> = PATH_CLASS_PATHS
        .iter()
        .flat_map(|path| {
            [
                ("none", "missing_auth"),
                ("refused cookie", "session_invalid"),
            ]
            .map(|(credential, code)| {
                if protected.contains(path) {
                    (*path, credential, (401, code.to_owned()), vec![])
                } else {
                    (
                        *path,
                        credential,
                        (200, NATIVE.to_owned()),
                        strings(&["unauthenticated"]),
                    )
                }
            })
        })
        .collect();
    assert_eq!(observed, expected);
}

/// One precedence row: its label, the door and family it reaches, and its headers.
type OrderRow<'a> = (
    &'static str,
    &'a FrontDoor,
    &'static TableFamily,
    Vec<(&'static str, &'a str)>,
);

#[tokio::test]
async fn admission_follows_pythons_order_of_credentials() {
    let (backend, seen) = recording_backend().await;
    let python_owned = TableFamily::leak(
        "wiring_order",
        &["/api/wiring-order"],
        &["/api/wiring-order/item"],
        RouteBackend::Native,
        ClaimRule::Every,
    );
    let verifier = Arc::new(SessionCookieVerifier::new(unreachable_pool()));
    let python_door = door(backend, &[python_owned], &BTreeMap::new(), |state| {
        state.with_session_cookies(Arc::clone(&verifier))
    });
    let native_owned = TableFamily::leak(
        "wiring_order_native",
        &["/api/wiring-order"],
        &["/api/wiring-order/item"],
        RouteBackend::Native,
        ClaimRule::Every,
    );
    let registry = Arc::new(BrowserTestingRegistry::new());
    let liveness: Arc<dyn CapabilityLiveness> = Arc::new(Live);
    let native_door = door(backend, &[native_owned], &BTreeMap::new(), |state| {
        state
            .with_session_cookies(Arc::clone(&verifier))
            .with_browser_testing(BrowserTestingOwner::Native, Arc::clone(&registry), liveness)
    });
    let class_b = format!(
        "gobby_session={}",
        registry.mint(
            "user-1",
            &AgentClaims {
                kind: "agent_run".into(),
                session_id: "sess-1".into(),
                project_id: "proj-a".into(),
                machine_id: "machine-1".into(),
                agent_run_id: Some("run-1".into()),
                managed_execution_id: None,
                iat: 0,
                exp: i64::MAX,
            },
        )
    );
    let key = bearer_key();
    let item = "/api/wiring-order/item";
    let rows: Vec<OrderRow<'_>> = vec![
        (
            "api key over a class A cookie",
            &python_door,
            python_owned,
            vec![("authorization", &key), ("cookie", CLASS_A_COOKIE)],
        ),
        (
            "a non-bearer scheme reaches the class A cookie",
            &python_door,
            python_owned,
            vec![
                ("authorization", "Basic dXNlcg=="),
                ("cookie", CLASS_A_COOKIE),
            ],
        ),
        (
            "class A cookie alone",
            &python_door,
            python_owned,
            vec![("cookie", CLASS_A_COOKIE)],
        ),
        (
            "class B cookie alone",
            &native_door,
            native_owned,
            vec![("cookie", &class_b)],
        ),
        (
            "class B cookie over an api key",
            &native_door,
            native_owned,
            vec![("authorization", &key), ("cookie", &class_b)],
        ),
    ];
    let mut observed = Vec::new();
    for (label, door, family, pairs) in rows {
        let answer = send(door, request(Method::GET, item, &pairs)).await;
        let (_, served) = family.take();
        observed.push((label, code_of(&answer), served));
    }
    assert!(take_forwarded(&seen).is_empty(), "every request is claimed");
    let confined = "browser_confined user-1 proj-a sess-1";
    let lookup_unavailable = (503, "key_resolver_unavailable".to_owned());
    let expected = vec![
        (
            "api key over a class A cookie",
            (200, NATIVE.to_owned()),
            strings(&[API_KEY]),
        ),
        (
            "a non-bearer scheme reaches the class A cookie",
            lookup_unavailable.clone(),
            vec![],
        ),
        ("class A cookie alone", lookup_unavailable, vec![]),
        (
            "class B cookie alone",
            (200, NATIVE.to_owned()),
            strings(&[confined]),
        ),
        (
            "class B cookie over an api key",
            (200, NATIVE.to_owned()),
            strings(&[confined]),
        ),
    ];
    assert_eq!(observed, expected);
}

#[tokio::test]
async fn an_upgrade_the_native_websocket_claim_passes_on_reaches_python_unrefused() {
    let (backend, seen) = recording_backend().await;
    let door = door(backend, &[], &BTreeMap::new(), |state| state);
    let path = "/api/wiring-upgrade";
    let upgrade = [("connection", "upgrade"), ("upgrade", "websocket")];
    let rows: [(&str, Vec<(&'static str, &str)>); 3] = [
        ("no credential", upgrade.to_vec()),
        (
            "agent bearer",
            [upgrade.as_slice(), &[("authorization", AGENT_BEARER)]].concat(),
        ),
        (
            "refused cookie",
            [upgrade.as_slice(), &[("cookie", EMPTY_COOKIE)]].concat(),
        ),
    ];
    let mut observed = Vec::new();
    for (label, pairs) in rows {
        let answer = send(&door, request(Method::GET, path, &pairs)).await;
        observed.push((label, answer, take_forwarded(&seen)));
    }
    let expected = vec![
        (
            "no credential",
            Answer::backend(),
            vec![Forwarded::unstamped(path, None, None)],
        ),
        (
            "agent bearer",
            Answer::backend(),
            vec![Forwarded::unstamped(path, None, Some(AGENT_BEARER))],
        ),
        (
            "refused cookie",
            Answer::backend(),
            vec![Forwarded::unstamped(path, Some(EMPTY_COOKIE), None)],
        ),
    ];
    assert_eq!(observed, expected);
}

#[tokio::test]
async fn forged_identity_headers_never_admit_and_never_reach_python() {
    let (backend, seen) = recording_backend().await;
    let every = TableFamily::leak(
        "wiring_forged_every",
        &["/api/wiring-forged-every"],
        &["/api/wiring-forged-every/item"],
        RouteBackend::Native,
        ClaimRule::Every,
    );
    let admitted = TableFamily::leak(
        "wiring_forged_admitted",
        &["/api/wiring-forged-admitted"],
        &["/api/wiring-forged-admitted/item"],
        RouteBackend::Native,
        ClaimRule::AdmittedOnly,
    );
    let door = door(backend, &[every, admitted], &BTreeMap::new(), |state| state);
    let forged: [(&'static str, &str); 4] = [
        ("x-gobby-user-id", "forged-user"),
        ("x-gobby-machine-id", "forged-machine"),
        ("x-gobby-key-id", "forged-key"),
        ("x-gobby-front-door", "boot-secret"),
    ];
    let every_item = "/api/wiring-forged-every/item";
    let admitted_item = "/api/wiring-forged-admitted/item";
    let mut observed = Vec::new();
    for (path, family) in [(every_item, every), (admitted_item, admitted)] {
        let answer = send(&door, request(Method::GET, path, &forged)).await;
        let (claimed, served) = family.take();
        observed.push((path, claimed, served, answer, take_forwarded(&seen)));
    }
    let refused = strings(&["rejected 401 missing_auth"]);
    let expected = vec![
        (
            every_item,
            refused.clone(),
            vec![],
            Answer::refused(401, &login_refusal("missing_auth")),
            vec![],
        ),
        (
            admitted_item,
            refused,
            vec![],
            Answer::backend(),
            vec![Forwarded::unstamped(admitted_item, None, None)],
        ),
    ];
    assert_eq!(observed, expected);
}

/// Python admits a signed request with `admit_signed_request` instead of `authenticate`
/// when it carries no class B cookie, its method and path are a signed route, and it
/// presents any of the three signed headers (middleware/auth.py:106-115). The one signed
/// route a native handler verifies is `POST /api/admin/restart`, so admission defers that
/// request to its claim as `Unauthenticated`. A signed header anywhere else, a class B
/// cookie beside one, or the protected-runs route, which no native handler verifies, is
/// admitted as if no signed header were present.
#[tokio::test]
async fn a_signed_restart_is_deferred_to_its_claim_and_nothing_else_is() {
    let (backend, seen) = recording_backend().await;
    let family = ClaimFamily::leak();
    let registry = Arc::new(BrowserTestingRegistry::new());
    let liveness: Arc<dyn CapabilityLiveness> = Arc::new(Live);
    let door = door(backend, &[family], &BTreeMap::new(), |state| {
        state.with_browser_testing(BrowserTestingOwner::Native, Arc::clone(&registry), liveness)
    });
    let class_b = format!(
        "gobby_session={}",
        registry.mint(
            "user-1",
            &AgentClaims {
                kind: "agent_run".into(),
                session_id: "sess-1".into(),
                project_id: "proj-a".into(),
                machine_id: "machine-1".into(),
                agent_run_id: Some("run-1".into()),
                managed_execution_id: None,
                iat: 0,
                exp: i64::MAX,
            },
        )
    );
    let restart = "/api/admin/restart";
    let protected_runs = "/api/admin/cron/protected-runs";
    let other = "/api/wiring/after-authenticated";
    type Headers<'a> = Vec<(&'static str, &'a str)>;
    let rows: Vec<(&str, Method, &str, Headers<'_>)> = vec![
        (
            "restart, payload",
            Method::POST,
            restart,
            vec![("x-gobby-signed-payload", "p")],
        ),
        (
            "restart, nonce",
            Method::POST,
            restart,
            vec![("x-gobby-signed-nonce", "n")],
        ),
        (
            "restart, mac",
            Method::POST,
            restart,
            vec![("x-gobby-signed-mac", "m")],
        ),
        (
            "restart, all three beside an agent bearer",
            Method::POST,
            restart,
            vec![
                ("x-gobby-signed-payload", "p"),
                ("x-gobby-signed-nonce", "n"),
                ("x-gobby-signed-mac", "m"),
                ("authorization", AGENT_BEARER),
            ],
        ),
        ("restart, unsigned", Method::POST, restart, vec![]),
        (
            "restart, signed, GET",
            Method::GET,
            restart,
            vec![("x-gobby-signed-nonce", "n")],
        ),
        (
            "protected runs, signed",
            Method::GET,
            protected_runs,
            vec![("x-gobby-signed-nonce", "n")],
        ),
        (
            "other route, signed",
            Method::POST,
            other,
            vec![("x-gobby-signed-nonce", "n")],
        ),
        (
            "restart, class B cookie, signed",
            Method::POST,
            restart,
            vec![("cookie", &class_b), ("x-gobby-signed-nonce", "n")],
        ),
        (
            "restart, class B cookie, unsigned",
            Method::POST,
            restart,
            vec![("cookie", &class_b)],
        ),
    ];
    let mut observed = Vec::new();
    for (label, method, path, pairs) in rows {
        let answer = send(&door, request(method, path, &pairs)).await;
        observed.push((label, code_of(&answer), drain(&family.served)));
    }
    assert!(take_forwarded(&seen).is_empty(), "every request is claimed");
    // A class B cookie beside a signed header is answered as the cookie alone is.
    let class_b_signed = observed.remove(8);
    let class_b_unsigned = observed.remove(8);
    assert_eq!(
        (class_b_signed.1, class_b_signed.2),
        (class_b_unsigned.1, class_b_unsigned.2)
    );
    let deferred = ((200, NATIVE.to_owned()), strings(&["unauthenticated"]));
    let refused = ((401, "missing_auth".to_owned()), vec![]);
    let expected = vec![
        ("restart, payload", deferred.clone()),
        ("restart, nonce", deferred.clone()),
        ("restart, mac", deferred.clone()),
        ("restart, all three beside an agent bearer", deferred),
        ("restart, unsigned", refused.clone()),
        ("restart, signed, GET", refused.clone()),
        ("protected runs, signed", refused.clone()),
        ("other route, signed", refused),
    ];
    let observed: Vec<_> = observed
        .into_iter()
        .map(|(label, answer, served)| (label, (answer, served)))
        .collect();
    assert_eq!(observed, expected);
}
