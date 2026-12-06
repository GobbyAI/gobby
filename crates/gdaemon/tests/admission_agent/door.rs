//! Agent bearers at the front door, through `FrontDoor::handle`, against Python's
//! `AuthMiddleware` (middleware/auth.py:170-194) and `AuthService._legacy_rejection`
//! (auth_service.py:463-482), which hands a bearer to `_classify_agent_token`
//! (auth_service.py:654-674). Every agent refusal is a 401 whose body is Python's
//! `{"error": "Request rejected", "code": ...}`, `route_not_permitted` included
//! (auth_service.py:354).
//!
//! Admission is answered only on a claimed native path. A path no family claims, a family
//! routed to `Proxy`, and a native family that does not claim the caller all forward the
//! request with its `Authorization` untouched. A path no family claims and a family
//! routed to `Proxy` never read the agent authority. A native family's admission is
//! computed before the family is asked whether it claims the caller, so a live token there
//! is read for liveness even when the family declines it and the request is forwarded.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, Request, Response};
use axum::routing::get;
use bytes::Bytes;
use gobby_core::admission::{self, Admission, AgentClaims, Caller};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use gobby_daemon::front_door::auth::{
    AuthState, KeyIdentity, KeyResolver, ResolveFuture, authenticated_headers,
};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_runtime::RuntimeFamily;
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, write_capability_signing_key,
};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::{
    BOUND, KEY, MACHINE, OTHER_KEY, OTHER_PROJECT, OTHER_RUN, PROJECT, RUN, SESSION, UNBOUND,
};
use crate::admission_local::{BREAK_GLASS, CredentialHome};

const HOST: &str = "127.0.0.1:60887";
const LOOPBACK_PEER: &str = "127.0.0.1:4100";
const NATIVE: &str = "native";
const BACKEND: &str = "backend";

/// A protected path the agent family claims natively and the capability matrix lacks.
const OFF_MATRIX: &str = "/api/agent-door/item";
/// A grant route: in the capability matrix, and refused natively without a grant.
const GRANT: &str = "/api/embeddings";
/// A matrix route under a family routed to `Proxy`.
const PROXIED: &str = "/api/llm/status";
/// The runtime handshake, a native entry whose family claims only API keys.
const HANDSHAKE: &str = "/api/runtime/handshake";

/// The wall clock in Unix seconds, which the front door verifies expiry against.
fn now() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after the epoch");
    i64::try_from(elapsed.as_secs()).expect("seconds fit in i64")
}

/// A token signed with `key` for a run, expiring at `exp`.
fn run_token(key: &[u8; 32], run: &str, exp: i64) -> String {
    let token = mint_agent_token(
        key,
        &AgentTokenClaims {
            session_id: SESSION,
            project_id: PROJECT,
            machine_id: MACHINE,
            iat: now() - 60,
            exp,
            agent_run_id: Some(run),
            managed_execution_id: None,
            kind: Some("agent_run"),
        },
    );
    format!("Bearer {token}")
}

/// A live run token signed with the home's key.
fn live_token() -> String {
    run_token(&KEY, RUN, now() + 3600)
}

/// An authority under which only [`RUN`] is live, counting every read.
#[derive(Default)]
struct Authority {
    reads: AtomicUsize,
}

impl Authority {
    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }
}

impl AgentAuthority for Authority {
    fn is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move {
            self.reads.fetch_add(1, Ordering::SeqCst);
            Ok(claims.agent_run_id.as_deref() == Some(RUN))
        })
    }

    fn resolve_session<'a>(
        &'a self,
        _reference: &'a str,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async move {
            self.reads.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        })
    }
}

/// A native family that claims every request it routes and records the admission its
/// handler reads.
struct Recorder {
    name: &'static str,
    prefixes: &'static [&'static str],
    paths: &'static [&'static str],
    served: Arc<Mutex<Vec<String>>>,
}

impl Recorder {
    fn leak(
        name: &'static str,
        prefixes: &'static [&'static str],
        paths: &'static [&'static str],
    ) -> &'static Recorder {
        Box::leak(Box::new(Recorder {
            name,
            prefixes,
            paths,
            served: Arc::default(),
        }))
    }

    fn take_served(&self) -> Vec<String> {
        std::mem::take(&mut *self.served.lock().expect("admission record"))
    }
}

impl RouteFamily<FrontDoorState> for Recorder {
    fn name(&self) -> &'static str {
        self.name
    }

    fn prefixes(&self) -> &'static [&'static str] {
        self.prefixes
    }

    fn router(&self) -> Router<FrontDoorState> {
        let served = Arc::clone(&self.served);
        let handler = move |request: Request<Body>| {
            let served = Arc::clone(&served);
            async move {
                let (parts, _) = request.into_parts();
                served
                    .lock()
                    .expect("admission record")
                    .push(summary(admission::of(&parts)));
                NATIVE
            }
        };
        self.paths.iter().fold(Router::new(), |router, path| {
            router.route(path, get(handler.clone()).post(handler.clone()))
        })
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn claims(&self, _parts: &Parts) -> bool {
        true
    }
}

/// One admission in a few words.
fn summary(admission: &Admission) -> String {
    match admission {
        Admission::Admitted(Caller::Agent(claims)) => format!(
            "agent {} {} {} {}",
            claims.kind,
            claims.session_id,
            claims.project_id,
            claims.agent_run_id.as_deref().unwrap_or("-")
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

/// What the backend saw: the path and the `Authorization` it was sent.
type Seen = Arc<Mutex<Vec<(String, Option<String>)>>>;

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
                    let authorization = request
                        .headers()
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned);
                    record
                        .lock()
                        .expect("backend record")
                        .push((request.uri().path().to_owned(), authorization));
                    async {
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(
                            BACKEND.as_bytes(),
                        ))))
                    }
                });
                let _ = server_http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, seen)
}

fn take_forwarded(seen: &Seen) -> Vec<(String, Option<String>)> {
    std::mem::take(&mut *seen.lock().expect("backend record"))
}

/// Resolves every well-formed key to one identity.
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

/// A pool whose every connection attempt fails, for the runtime family's state.
fn unreachable_pool() -> Arc<Pool> {
    Arc::new(
        Pool::build(
            "postgresql://test@127.0.0.1:1/test",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-agent-door-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("lazy pool"),
    )
}

/// The families every door serves: the recorder natively, a recorder routed to `Proxy`,
/// and the runtime family.
struct Families {
    native: &'static Recorder,
    proxied: &'static Recorder,
    runtime: &'static RuntimeFamily,
    _runtime_home: tempfile::TempDir,
}

impl Families {
    fn new(tag: &'static str) -> Self {
        let runtime_home = tempfile::tempdir().expect("runtime home");
        Self {
            native: Recorder::leak(
                tag,
                &["/api/mcp", "/api/embeddings", "/api/agent-door"],
                &[BOUND, GRANT, OFF_MATRIX, UNBOUND_CLAIMED],
            ),
            proxied: Recorder::leak("agent_door_proxied", &["/api/llm"], &[PROXIED]),
            runtime: Box::leak(Box::new(RuntimeFamily::new(
                unreachable_pool(),
                runtime_home.path().to_owned(),
            ))),
            _runtime_home: runtime_home,
        }
    }

    fn take_served(&self) -> Vec<String> {
        let mut served = self.native.take_served();
        served.extend(self.proxied.take_served());
        served
    }
}

/// An unbound matrix route the native family claims.
const UNBOUND_CLAIMED: &str = "/api/mcp/bridge/tool-timeouts";

fn door(
    backend: SocketAddr,
    families: &Families,
    configure: impl FnOnce(FrontDoorState) -> FrontDoorState,
) -> FrontDoor {
    let resolver: Arc<dyn KeyResolver> = Arc::new(AnyKey);
    let auth = Arc::new(
        AuthState::new("boot-secret".into(), Some(resolver), Default::default())
            .expect("auth state"),
    );
    let state = configure(FrontDoorState::new(backend, BackendState::Down, auth));
    let routes = BTreeMap::from([
        ("agent_door_proxied".to_owned(), RouteBackend::Proxy),
        ("runtime".to_owned(), RouteBackend::Native),
    ]);
    let list: [&'static dyn RouteFamily<FrontDoorState>; 3] =
        [families.native, families.proxied, families.runtime];
    let table = RouteTable::new(&list, &routes, &state);
    FrontDoor::new(state, table)
}

fn request(method: Method, path: &str, pairs: &[(&str, &str)]) -> Request<Body> {
    let mut headers = HeaderMap::new();
    headers.insert("host", HeaderValue::from_static(HOST));
    for (name, value) in pairs {
        headers.append(
            axum::http::HeaderName::from_bytes(name.as_bytes()).expect("a fixture header name"),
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

/// The status and body a loopback client saw; a non-JSON body reads as a string.
async fn send(door: &FrontDoor, request: Request<Body>) -> (u16, Value) {
    let peer: SocketAddr = LOOPBACK_PEER.parse().expect("a fixture peer");
    let response = door.handle(request, peer, false).await;
    let status = response.status().as_u16();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, body)
}

/// The project, session and run headers a bound run token presents.
fn bound(run: &'static str) -> Vec<(&'static str, &'static str)> {
    vec![
        ("x-gobby-project-id", PROJECT),
        ("x-gobby-session-id", SESSION),
        ("x-gobby-agent-run-id", run),
    ]
}

fn with_bearer<'a>(bearer: &'a str, mut pairs: Vec<(&'a str, &'a str)>) -> Vec<(&'a str, &'a str)> {
    pairs.push(("authorization", bearer));
    pairs
}

/// What one request came to: the client's answer, the admissions the native handlers
/// read, and what reached the backend.
type Outcome = ((u16, Value), Vec<String>, Vec<(String, Option<String>)>);

fn served(caller: &str) -> Outcome {
    (
        (200, Value::String(NATIVE.into())),
        vec![caller.into()],
        vec![],
    )
}

/// Python's 401 body for an agent refusal.
fn rejected(code: &str) -> Outcome {
    (
        (401, json!({"error": "Request rejected", "code": code})),
        vec![],
        vec![],
    )
}

/// Python's 401 body for a refusal carrying the login guidance.
fn login_refused(code: &str) -> Outcome {
    (
        (
            401,
            json!({"error": admission::LOGIN_GUIDANCE, "code": code}),
        ),
        vec![],
        vec![],
    )
}

/// A key home holding both the break-glass credential and the signing key.
fn key_home() -> CredentialHome {
    let home = CredentialHome::new(BREAK_GLASS);
    write_capability_signing_key(home.path(), &KEY).expect("write the signing key");
    home
}

const AGENT: &str = "agent agent_run 4a000000-0000-4000-8000-000000000001 \
                     4b000000-0000-4000-8000-000000000001 4d000000-0000-4000-8000-000000000001";

#[tokio::test]
async fn a_claimed_native_path_admits_or_refuses_an_agent_bearer_as_python_does() {
    let (backend, seen) = recording_backend().await;
    let families = Families::new("agent_door_admit");
    let home = key_home();
    let authority = Arc::new(Authority::default());
    let door = door(backend, &families, |state| {
        state
            .with_credential_home(home.path().to_owned())
            .with_agent_authority(Arc::clone(&authority) as Arc<dyn AgentAuthority>)
    });
    let live = live_token();
    let inactive = run_token(&KEY, OTHER_RUN, now() + 3600);
    let forged = run_token(&OTHER_KEY, RUN, now() + 3600);
    let expired = run_token(&KEY, RUN, now() - 1);
    let api_key = format!("Bearer {}", api_key_format::generate());
    let wrong_project = vec![
        ("x-gobby-project-id", OTHER_PROJECT),
        ("x-gobby-session-id", SESSION),
        ("x-gobby-agent-run-id", RUN),
    ];
    type Row<'a> = (&'a str, Method, &'a str, Vec<(&'a str, &'a str)>);
    let rows: Vec<Row<'_>> = vec![
        (
            "a live run token on a bound matrix route, its selectors beside it",
            Method::POST,
            BOUND,
            with_bearer(&live, bound(RUN)),
        ),
        (
            "a live run token on an unbound matrix route",
            Method::GET,
            UNBOUND_CLAIMED,
            with_bearer(&live, vec![]),
        ),
        (
            "a matrix miss",
            Method::GET,
            OFF_MATRIX,
            with_bearer(&live, bound(RUN)),
        ),
        (
            "an inactive run",
            Method::POST,
            BOUND,
            with_bearer(&inactive, bound(OTHER_RUN)),
        ),
        (
            "an identity mismatch",
            Method::POST,
            BOUND,
            with_bearer(&live, wrong_project),
        ),
        (
            "a forged token",
            Method::POST,
            BOUND,
            with_bearer(&forged, bound(RUN)),
        ),
        (
            "an expired token",
            Method::POST,
            BOUND,
            with_bearer(&expired, bound(RUN)),
        ),
        (
            "a version prefix with no signature",
            Method::POST,
            BOUND,
            with_bearer("Bearer gobby-agent-v1.only", bound(RUN)),
        ),
        (
            "a live token on a grant route is refused for its missing grant",
            Method::POST,
            GRANT,
            with_bearer(&live, bound(RUN)),
        ),
        (
            "an api key bearer is still an api key",
            Method::GET,
            OFF_MATRIX,
            with_bearer(&api_key, vec![]),
        ),
        (
            "break-glass wins over a live agent bearer",
            Method::POST,
            BOUND,
            with_bearer(&live, vec![("x-gobby-break-glass", BREAK_GLASS)]),
        ),
    ];
    let mut observed = Vec::new();
    for (label, method, path, pairs) in rows {
        let answer = send(&door, request(method, path, &pairs)).await;
        observed.push((
            label,
            (answer, families.take_served(), take_forwarded(&seen)),
        ));
    }
    let expected: Vec<(&str, Outcome)> = vec![
        (
            "a live run token on a bound matrix route, its selectors beside it",
            served(AGENT),
        ),
        ("a live run token on an unbound matrix route", served(AGENT)),
        ("a matrix miss", rejected("route_not_permitted")),
        ("an inactive run", rejected("run_inactive")),
        ("an identity mismatch", rejected("identity_mismatch")),
        ("a forged token", rejected("capability_invalid")),
        ("an expired token", rejected("capability_expired")),
        (
            "a version prefix with no signature",
            login_refused("invalid_token"),
        ),
        (
            "a live token on a grant route is refused for its missing grant",
            rejected("missing_grant"),
        ),
        ("an api key bearer is still an api key", served("ApiKey")),
        (
            "break-glass wins over a live agent bearer",
            served("BreakGlass"),
        ),
    ];
    assert_eq!(observed, expected);
}

#[tokio::test]
async fn without_an_authority_or_a_home_every_agent_bearer_is_refused_as_before() {
    let (backend, seen) = recording_backend().await;
    let no_authority_families = Families::new("agent_door_no_authority");
    let no_home_families = Families::new("agent_door_no_home");
    let home = key_home();
    let no_authority = door(backend, &no_authority_families, |state| {
        state.with_credential_home(home.path().to_owned())
    });
    let authority = Arc::new(Authority::default());
    let no_home = door(backend, &no_home_families, |state| {
        state.with_agent_authority(Arc::clone(&authority) as Arc<dyn AgentAuthority>)
    });
    let live = live_token();
    let mut observed = Vec::new();
    for (label, door, families) in [
        ("no authority", &no_authority, &no_authority_families),
        ("no credential home", &no_home, &no_home_families),
    ] {
        // The bare scheme is refused before any token check, whatever is configured.
        for (bearer, kind) in [(live.as_str(), "live token"), ("Bearer", "bare scheme")] {
            let answer = send(
                door,
                request(Method::POST, BOUND, &with_bearer(bearer, bound(RUN))),
            )
            .await;
            observed.push((
                format!("{label}, {kind}"),
                (answer, families.take_served(), take_forwarded(&seen)),
            ));
        }
    }
    assert_eq!(
        observed,
        vec![
            (
                "no authority, live token".to_owned(),
                login_refused("invalid_token")
            ),
            (
                "no authority, bare scheme".to_owned(),
                login_refused("missing_auth")
            ),
            (
                "no credential home, live token".to_owned(),
                login_refused("invalid_token")
            ),
            (
                "no credential home, bare scheme".to_owned(),
                login_refused("missing_auth")
            ),
        ]
    );
    assert_eq!(authority.reads(), 0, "no authority read without a home");
}

/// The identity headers a bound run token presents, which a forwarded request must carry
/// unchanged.
const BOUND_HEADERS: [&str; 3] = [
    "x-gobby-project-id",
    "x-gobby-session-id",
    "x-gobby-agent-run-id",
];

/// What the backend received of one request: the path, its `Authorization`, each bound
/// identity header with its value, every stamped identity or front-door proof header, and
/// the body.
type Delivered = (
    String,
    Option<String>,
    Vec<(String, String)>,
    Vec<String>,
    String,
);
type SeenDelivered = Arc<Mutex<Vec<Delivered>>>;

async fn delivery_recording_backend() -> (SocketAddr, SeenDelivered) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("stub backend");
    let addr = listener.local_addr().expect("stub backend address");
    let seen: SeenDelivered = Arc::default();
    let record = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let record = Arc::clone(&record);
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let record = Arc::clone(&record);
                    async move {
                        let (parts, body) = request.into_parts();
                        let body = body.collect().await.expect("the forwarded body").to_bytes();
                        let text = |name: &str| {
                            parts
                                .headers
                                .get(name)
                                .and_then(|value| value.to_str().ok())
                                .map(str::to_owned)
                        };
                        let bound = BOUND_HEADERS
                            .iter()
                            .filter_map(|name| text(name).map(|value| ((*name).to_owned(), value)))
                            .collect();
                        let stamped = authenticated_headers()
                            .filter(|name| parts.headers.contains_key(*name))
                            .map(str::to_owned)
                            .collect();
                        record.lock().expect("backend record").push((
                            parts.uri.path().to_owned(),
                            text("authorization"),
                            bound,
                            stamped,
                            String::from_utf8_lossy(&body).into_owned(),
                        ));
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(
                            BACKEND.as_bytes(),
                        ))))
                    }
                });
                let _ = server_http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, seen)
}

/// A handshake body, which a forwarded handshake must carry byte for byte.
const HANDSHAKE_BODY: &str = r#"{"kind":"managed","nonce":"bm9uY2UtMQ=="}"#;

#[tokio::test]
async fn an_agent_bearer_off_the_claimed_native_paths_is_forwarded_untouched() {
    let (backend, seen) = delivery_recording_backend().await;
    let families = Families::new("agent_door_forward");
    let home = key_home();
    let authority = Arc::new(Authority::default());
    let door = door(backend, &families, |state| {
        state
            .with_credential_home(home.path().to_owned())
            .with_agent_authority(Arc::clone(&authority) as Arc<dyn AgentAuthority>)
    });
    let live = live_token();
    let expired = run_token(&KEY, RUN, now() - 1);
    // The last field is how many times the request read the agent authority.
    type Row<'a> = (
        &'a str,
        Method,
        &'a str,
        &'a str,
        Vec<(&'a str, &'a str)>,
        usize,
    );
    let rows: Vec<Row<'_>> = vec![
        (
            "a path no family claims",
            Method::GET,
            UNBOUND,
            live.as_str(),
            vec![],
            0,
        ),
        (
            "a family routed to proxy",
            Method::GET,
            PROXIED,
            live.as_str(),
            bound(RUN),
            0,
        ),
        (
            "an expired token's POST on a path no family claims",
            Method::POST,
            UNBOUND,
            expired.as_str(),
            bound(RUN),
            0,
        ),
    ];
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (label, method, path, bearer, pairs, reads) in rows {
        // A POST carries a body, which must reach the backend unchanged.
        let body = if method == Method::POST {
            HANDSHAKE_BODY
        } else {
            ""
        };
        let bound: Vec<(String, String)> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        let mut request = request(method, path, &with_bearer(bearer, pairs));
        *request.body_mut() = Body::from(body);
        let before = authority.reads();
        let answer = send(&door, request).await;
        let delivered = std::mem::take(&mut *seen.lock().expect("backend record"));
        observed.push((
            label,
            answer,
            families.take_served(),
            delivered,
            authority.reads() - before,
        ));
        expected.push((
            label,
            (200, Value::String(BACKEND.into())),
            Vec::<String>::new(),
            vec![(
                path.to_owned(),
                Some(bearer.to_owned()),
                bound,
                Vec::<String>::new(),
                body.to_owned(),
            )],
            reads,
        ));
    }
    assert_eq!(observed, expected);

    // The runtime handshake is the family's for a live run (R25), whether its token is live or has
    // expired and may renew: the run is read once for liveness, the family claims the caller, and
    // the body, which is not a handshake request, answers 422 as FastAPI's validation does.
    // Nothing is forwarded.
    for (label, bearer) in [("a live token", &live), ("an expired token", &expired)] {
        let mut request = request(Method::POST, HANDSHAKE, &with_bearer(bearer, bound(RUN)));
        *request.body_mut() = Body::from(HANDSHAKE_BODY);
        let before = authority.reads();
        let answer = send(&door, request).await;
        let delivered = std::mem::take(&mut *seen.lock().expect("backend record"));
        assert_eq!(
            (
                answer,
                families.take_served(),
                delivered.len(),
                authority.reads() - before
            ),
            (
                (422, json!({"detail": "invalid handshake request"})),
                Vec::<String>::new(),
                0,
                1
            ),
            "{label} on the runtime handshake"
        );
    }
}

/// Python's answers to bearers the front door cannot parse, recorded from Python's own
/// `AuthMiddleware` and `AuthService` with no front-door proof; the fixture names the
/// capture command. Each row is a role (`public`, `proxied`, `native`, `machines` for the
/// nodes tests, or `mcp` for a native MCP family), the request, and the exact status,
/// content-type and body Python answered. A recorded Authorization is latin-1: each character is one byte on the wire.
const UNPARSABLE: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/unparsable_bearer.json"
));

/// One recorded request and Python's answer to it.
struct Recorded {
    role: String,
    authorization: String,
    method: Method,
    path: String,
    status: u16,
    content_type: Option<String>,
    body: String,
}

fn recorded() -> Vec<Recorded> {
    let document: Value = serde_json::from_str(UNPARSABLE).expect("the recorded fixture");
    let text = |row: &Value, field: &str| {
        row[field]
            .as_str()
            .unwrap_or_else(|| panic!("a recorded {field}"))
            .to_owned()
    };
    document["rows"]
        .as_array()
        .expect("recorded rows")
        .iter()
        .map(|row| Recorded {
            role: text(row, "role"),
            authorization: text(row, "authorization"),
            method: Method::from_bytes(text(row, "method").as_bytes()).expect("a method"),
            path: text(row, "path"),
            status: u16::try_from(row["status"].as_u64().expect("a recorded status"))
                .expect("a status code"),
            content_type: row["content_type"].as_str().map(str::to_owned),
            body: text(row, "body"),
        })
        .collect()
}

/// What the backend saw: the path, the `Authorization` it was sent, and every identity
/// or front-door proof header it carried.
type SeenProof = Arc<Mutex<Vec<(String, Option<String>, Vec<String>)>>>;

async fn proof_recording_backend() -> (SocketAddr, SeenProof) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("stub backend");
    let addr = listener.local_addr().expect("stub backend address");
    let seen: SeenProof = Arc::default();
    let record = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let record = Arc::clone(&record);
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let headers = request.headers();
                    let authorization = headers
                        .get("authorization")
                        .map(|value| value.as_bytes().iter().copied().map(char::from).collect());
                    let stamped = authenticated_headers()
                        .filter(|name| headers.contains_key(*name))
                        .map(str::to_owned)
                        .collect();
                    record.lock().expect("backend record").push((
                        request.uri().path().to_owned(),
                        authorization,
                        stamped,
                    ));
                    async {
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(
                            BACKEND.as_bytes(),
                        ))))
                    }
                });
                let _ = server_http1::Builder::new()
                    .serve_connection(hyper_util::rt::TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, seen)
}

/// `request`, with the recorded latin-1 `authorization` sent as its exact bytes.
fn recorded_request(row: &Recorded, pairs: &[(&str, &str)]) -> Request<Body> {
    let bytes: Vec<u8> = row
        .authorization
        .chars()
        .map(|c| u8::try_from(c).expect("a latin-1 recorded authorization"))
        .collect();
    let mut request = request(row.method.clone(), &row.path, pairs);
    request.headers_mut().insert(
        "authorization",
        HeaderValue::from_bytes(&bytes).expect("a recorded authorization value"),
    );
    request
}

/// The status, content-type and exact body a loopback client saw.
async fn send_raw(door: &FrontDoor, request: Request<Body>) -> (u16, Option<String>, String) {
    let peer: SocketAddr = LOOPBACK_PEER.parse().expect("a fixture peer");
    let response = door.handle(request, peer, false).await;
    let status = response.status().as_u16();
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    (
        status,
        content_type,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

/// A door wired as `serve.rs` wires it: a credential home holding the signing key, and an
/// agent authority.
fn agent_door(
    backend: SocketAddr,
    families: &Families,
    home: &CredentialHome,
    authority: &Arc<Authority>,
) -> FrontDoor {
    door(backend, families, |state| {
        state
            .with_credential_home(home.path().to_owned())
            .with_agent_authority(Arc::clone(authority) as Arc<dyn AgentAuthority>)
    })
}

#[tokio::test]
async fn a_bearer_the_front_door_cannot_parse_reaches_python_unchanged_off_native_paths() {
    let (backend, seen) = proof_recording_backend().await;
    let families = Families::new("agent_door_unparsable_forward");
    let home = key_home();
    let authority = Arc::new(Authority::default());
    let door = agent_door(backend, &families, &home, &authority);
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    let off_native = |row: &&Recorded| row.role == "public" || row.role == "proxied";
    for row in recorded().iter().filter(off_native) {
        let label = format!("{:?} {} {}", row.authorization, row.method, row.path);
        // A client's own proof header is removed, and none is written for this bearer.
        let pairs = [("x-gobby-front-door", "client-forged")];
        let answer = send_raw(&door, recorded_request(row, &pairs)).await;
        let forwarded = std::mem::take(&mut *seen.lock().expect("backend record"));
        observed.push((label.clone(), answer, families.take_served(), forwarded));
        expected.push((
            label,
            (200, None, BACKEND.to_owned()),
            Vec::<String>::new(),
            vec![(
                row.path.clone(),
                Some(row.authorization.clone()),
                Vec::<String>::new(),
            )],
        ));
    }
    assert_eq!(
        observed.len(),
        14,
        "seven bearers on a public and a proxied path"
    );
    assert_eq!(observed, expected);
}

#[tokio::test]
async fn a_bearer_the_front_door_cannot_parse_gets_pythons_recorded_answer_on_a_native_path() {
    let (backend, seen) = proof_recording_backend().await;
    let families = Families::new("agent_door_unparsable_native");
    let home = key_home();
    let authority = Arc::new(Authority::default());
    let door = agent_door(backend, &families, &home, &authority);
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for row in recorded().iter().filter(|row| row.role == "native") {
        let label = format!("{:?} {} {}", row.authorization, row.method, row.path);
        let answer = send_raw(&door, recorded_request(row, &[])).await;
        let forwarded = std::mem::take(&mut *seen.lock().expect("backend record"));
        observed.push((label.clone(), answer, families.take_served(), forwarded));
        expected.push((
            label,
            (row.status, row.content_type.clone(), row.body.clone()),
            Vec::<String>::new(),
            Vec::<(String, Option<String>, Vec<String>)>::new(),
        ));
    }
    assert_eq!(observed.len(), 7, "seven bearers on a claimed native path");
    assert_eq!(observed, expected);
}
