use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::routing::get;
use bytes::Bytes;
use gobby_ai::config::{AiConfigSnapshot, SecretSource};
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::providers::health::{ProviderHealth, WebChatHealth};
use gobby_ai::{AiState, LocalStore, ProvidersFamily};
use gobby_core::admission::{Admission, AgentClaims, BrowserScope, CallerClass, ObjectScope};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::capability_token::SESSION_TOKEN_KIND;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, config_channel,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{BoxFut, PathMatch, RouteFamily};
use gobby_daemon::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
use gobby_daemon::front_door::admission::browser::{
    BrowserTestingOwner, BrowserTestingRegistry, CapabilityLiveness,
};
use gobby_daemon::front_door::admission::cookie::{
    BROWSER_COOKIE_PREFIX, SessionCookieVerifier, session_cookie,
};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::{BackendState, SERVED_BY_HEADER};
use gobby_daemon::front_door::registry::FAMILIES;
use gobby_daemon::front_door::routes::{RouteTable, unimplemented_families};
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use gobby_test_support::credentials::mint_session_token;
#[cfg(unix)]
use gobby_test_support::credentials::write_capability_signing_key;
use gobby_test_support::database::RunDatabase;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use crate::fixture_database::migrated_database;

const FAMILIES_EXPECTED: [(&str, &[&str], RouteBackend); 3] = [
    ("ai", &["/api/llm", "/api/embeddings"], RouteBackend::Proxy),
    (
        "ai-embedding-switch",
        &["/api/embeddings/switch"],
        RouteBackend::Proxy,
    ),
    ("providers", &["/api/providers"], RouteBackend::Proxy),
];
const ROWS: [(Method, &str); 6] = [
    (Method::POST, "/api/embeddings"),
    (Method::GET, "/api/embeddings/status"),
    (Method::GET, "/api/embeddings/doctor"),
    (Method::GET, "/api/llm/status"),
    (Method::GET, "/api/embeddings/switch"),
    (Method::GET, "/api/providers/models"),
];
const BACKEND_BODY: &str = "stub backend";
const PROJECT: &str = "974f6f74-40c4-4d06-87f9-641b3f610b01";
const MACHINE: &str = "974f6f74-40c4-4d06-87f9-641b3f610b02";
const SESSION: &str = "974f6f74-40c4-4d06-87f9-641b3f610b03";
const SIGNING_KEY: [u8; 32] = [0x46; 32];

struct Seen {
    method: Method,
    uri: String,
    body: Bytes,
    headers: HeaderMap,
}

async fn capturing_backend() -> (SocketAddr, UnboundedReceiver<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("stub bind");
    let address = listener.local_addr().expect("stub address");
    let (sender, received) = unbounded_channel();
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
                            .expect("read forwarded body")
                            .to_bytes();
                        let class_b_post = parts.method == Method::POST
                            && parts.uri.path() == "/api/embeddings"
                            && session_cookie(&parts.headers)
                                .is_some_and(|cookie| cookie.starts_with(BROWSER_COOKIE_PREFIX));
                        let _ = sender.send(Seen {
                            method: parts.method,
                            uri: parts.uri.to_string(),
                            body,
                            headers: parts.headers,
                        });
                        let mut reply = axum::http::Response::new(Full::new(Bytes::from_static(
                            BACKEND_BODY.as_bytes(),
                        )));
                        if class_b_post {
                            let refusal = browser_refusal();
                            *reply.status_mut() = refusal.status;
                            *reply.body_mut() = Full::new(refusal.body);
                            reply.headers_mut().insert(
                                "content-type",
                                axum::http::HeaderValue::from_static("application/json"),
                            );
                        }
                        Ok::<_, Infallible>(reply)
                    }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (address, received)
}

fn only_forwarded(seen: &mut UnboundedReceiver<Seen>, label: &str) -> Seen {
    let first = seen.try_recv();
    assert!(first.is_ok(), "{label}: no request reached the upstream");
    assert!(seen.try_recv().is_err(), "{label}: extra upstream request");
    first.expect("asserted one request")
}

struct SyntheticAuthority;

impl KeyResolver for SyntheticAuthority {
    fn resolve<'a>(&'a self, hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            let expected = api_key_format::hash(&api_key_format::encode(&[0x47; 32]));
            Ok((hash == expected).then(|| KeyIdentity {
                user_id: "fixture-user".into(),
                machine_id: MACHINE.into(),
                key_id: "fixture-key".into(),
            }))
        })
    }
}

impl AgentAuthority for SyntheticAuthority {
    fn is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move { Ok(claims.session_id == SESSION && claims.project_id == PROJECT) })
    }

    fn resolve_session<'a>(
        &'a self,
        _reference: &'a str,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async { Ok(None) })
    }
}

impl CapabilityLiveness for SyntheticAuthority {
    fn try_is_live<'a>(
        &'a self,
        claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move { Ok(claims.session_id == SESSION && claims.project_id == PROJECT) })
    }
}

struct Caller {
    label: &'static str,
    headers: Vec<(&'static str, String)>,
    admitted: Option<CallerClass>,
}

fn callers(browsers: &BrowserTestingRegistry) -> [Caller; 7] {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock")
        .as_secs() as i64;
    let browser = browsers.mint(
        "fixture-user",
        &AgentClaims {
            kind: SESSION_TOKEN_KIND.into(),
            session_id: SESSION.into(),
            project_id: PROJECT.into(),
            machine_id: MACHINE.into(),
            agent_run_id: None,
            managed_execution_id: None,
            iat: now,
            exp: now + 3600,
        },
    );
    let agent = mint_session_token(&SIGNING_KEY, SESSION, PROJECT, MACHINE, now, 3600);
    [
        Caller {
            label: "unauthenticated",
            headers: vec![],
            admitted: None,
        },
        Caller {
            label: "class A cookie, unverifiable",
            headers: vec![(
                "cookie",
                "gobby_session=abababababababababababababababab".into(),
            )],
            admitted: None,
        },
        Caller {
            label: "class B cookie",
            headers: vec![("cookie", format!("gobby_session={browser}"))],
            admitted: Some(CallerClass::BrowserConfined),
        },
        Caller {
            label: "agent token",
            headers: vec![
                ("authorization", format!("Bearer {agent}")),
                ("x-gobby-session-id", SESSION.into()),
                ("x-gobby-project-id", PROJECT.into()),
            ],
            // read_capability_signing_key reports unavailable outside Unix.
            admitted: cfg!(unix).then_some(CallerClass::Agent),
        },
        Caller {
            label: "grant-shaped header, unverified",
            headers: vec![(
                "x-gobby-runtime-grant",
                "eyJzaWduYXR1cmUiOiJmaXh0dXJlIn0".into(),
            )],
            admitted: None,
        },
        Caller {
            label: "forged identity headers",
            headers: vec![
                ("x-gobby-user-id", "forged-user".into()),
                ("x-gobby-machine-id", "forged-machine".into()),
                ("x-gobby-key-id", "forged-key".into()),
                // Use the door's actual proof value, alongside the forged identity.
                ("x-gobby-front-door", "fixture-front-door".into()),
            ],
            admitted: None,
        },
        Caller {
            label: "API key",
            headers: vec![(
                "authorization",
                format!("Bearer {}", api_key_format::encode(&[0x47; 32])),
            )],
            admitted: Some(CallerClass::ApiKey),
        },
    ]
}

struct ClaimingFamily;

impl RouteFamily<FrontDoorState> for ClaimingFamily {
    fn name(&self) -> &'static str {
        "claiming_fixture"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/providers"]
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new().route("/api/providers/models", get(admitted_class))
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(self)
    }
}

impl BrowserScope for ClaimingFamily {
    fn object_scope(&self, _method: &Method, _path: &str) -> Option<ObjectScope> {
        Some(ObjectScope::ProjectSelector)
    }
}

async fn admitted_class(request: Request<Body>) -> ([(&'static str, &'static str); 1], String) {
    let class = request
        .extensions()
        .get::<Admission>()
        .and_then(Admission::class);
    ([(SERVED_BY_HEADER, "gdaemon")], format!("{class:?}"))
}

static CLAIMING_FAMILY: ClaimingFamily = ClaimingFamily;

struct PoolBaselineFamily;

impl RouteFamily<FrontDoorState> for PoolBaselineFamily {
    fn name(&self) -> &'static str {
        "pool-baseline-fixture"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[
            "/api/llm",
            "/api/embeddings",
            "/api/embeddings/switch",
            "/api/providers",
        ]
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn claims(&self, _parts: &axum::http::request::Parts) -> bool {
        false
    }
}

static POOL_BASELINE_FAMILY: PoolBaselineFamily = PoolBaselineFamily;

fn native_routes() -> BTreeMap<String, RouteBackend> {
    FAMILIES_EXPECTED
        .iter()
        .map(|(name, _, _)| ((*name).into(), RouteBackend::Native))
        .collect()
}

fn state(backend: SocketAddr) -> FrontDoorState {
    let auth = AuthState::new(
        "fixture-front-door".into(),
        Some(Arc::new(SyntheticAuthority)),
        Default::default(),
    )
    .expect("fixture auth");
    FrontDoorState::new(backend, BackendState::Down, Arc::new(auth))
}

fn door(
    state: &FrontDoorState,
    families: &[&'static dyn RouteFamily<FrontDoorState>],
    routes: &BTreeMap<String, RouteBackend>,
) -> FrontDoor {
    FrontDoor::new(state.clone(), RouteTable::new(families, routes, state))
}

fn pool(port: u16) -> Arc<Pool> {
    Arc::new(
        Pool::build(
            &format!("postgresql://fixture@127.0.0.1:{port}/fixture"),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-ai-shell-fixture".into(),
                acquire_timeout: Duration::from_secs(2),
            },
        )
        .expect("lazy fixture pool"),
    )
}

fn pool_tripwire(port: u16) -> FamilyContext {
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(pool(port)),
        config,
        home: Default::default(),
        degraded: DegradedServices::default(),
        config_publisher,
        startup: None,
        extensions: Extensions::new(),
    })
}

fn request(method: &Method, path: &str, headers: &[(&str, String)]) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header("host", "127.0.0.1");
    for (name, value) in headers {
        builder = builder.header(*name, value.as_str());
    }
    let body = if method == Method::POST {
        builder = builder.header("content-type", "application/json");
        Body::from(r#"{"input":["fixture"],"project_id":"fixture-project","provider":"fixture"}"#)
    } else {
        Body::empty()
    };
    builder.body(body).expect("fixture request")
}

#[derive(Debug, PartialEq, Eq)]
struct Answer {
    status: StatusCode,
    body: Bytes,
    served_by_native: bool,
}

async fn send(door: &FrontDoor, request: Request<Body>) -> Answer {
    let response = door
        .handle(request, SocketAddr::from(([127, 0, 0, 1], 49152)), false)
        .await;
    Answer {
        status: response.status(),
        served_by_native: response.headers().contains_key(SERVED_BY_HEADER),
        body: response
            .into_body()
            .collect()
            .await
            .expect("read fixture response")
            .to_bytes(),
    }
}

async fn send_with_pool_accesses(
    door: &FrontDoor,
    request: Request<Body>,
    tripwire: &TcpListener,
) -> (Answer, usize) {
    let reply = send(door, request);
    tokio::pin!(reply);
    let mut connections = Vec::new();
    loop {
        tokio::select! {
            biased;
            accepted = tripwire.accept() => {
                let (connection, _) = accepted.expect("trip-wire connection");
                // Keep the synthetic connection open until the request completes.
                connections.push(connection);
            }
            answer = &mut reply => return (answer, connections.len()),
        }
    }
}

fn backend_answer() -> Answer {
    Answer {
        status: StatusCode::OK,
        body: Bytes::from_static(BACKEND_BODY.as_bytes()),
        served_by_native: false,
    }
}

fn browser_refusal() -> Answer {
    Answer {
        status: StatusCode::FORBIDDEN,
        body: Bytes::from_static(
            br#"{"error":"Request rejected","code":"browser_authority_refused"}"#,
        ),
        served_by_native: false,
    }
}

#[tokio::test]
async fn families_are_scoped_and_fail_closed() {
    let families: Vec<_> = FAMILIES
        .iter()
        .copied()
        .filter(|family| FAMILIES_EXPECTED.iter().any(|row| row.0 == family.name()))
        .collect();
    let rows: Vec<_> = families
        .iter()
        .map(|family| (family.name(), family.prefixes(), family.default_backend()))
        .collect();
    assert_eq!(
        rows, FAMILIES_EXPECTED,
        "registered Proxy-default AI families"
    );

    let (backend, mut seen) = capturing_backend().await;
    let mut state = state(backend);
    for family in families {
        let expected_claims: &[(Option<Method>, PathMatch)] =
            if family.name() == "ai-embedding-switch" {
                &[
                    (
                        Some(Method::GET),
                        PathMatch::Exact("/api/embeddings/switch/status"),
                    ),
                    (
                        Some(Method::POST),
                        PathMatch::Exact("/api/embeddings/switch/start"),
                    ),
                    (
                        Some(Method::POST),
                        PathMatch::Exact("/api/embeddings/switch/resume"),
                    ),
                    (
                        Some(Method::POST),
                        PathMatch::Exact("/api/embeddings/switch/abort"),
                    ),
                ]
            } else {
                &[]
            };
        let claims: Vec<_> = family
            .route_claims()
            .iter()
            .map(|claim| (claim.method.clone(), claim.path))
            .collect();
        assert_eq!(claims, expected_claims, "{} claim rows", family.name());
        for (method, path) in &ROWS {
            let (parts, _) = request(method, path, &[]).into_parts();
            assert!(
                !family.claims(&parts),
                "{} claims {method} {path}",
                family.name()
            );
            let reply = tower_service::Service::call(
                &mut family.router().with_state::<()>(state.clone()),
                Request::from_parts(parts, Body::empty()),
            )
            .await
            .expect("empty router response");
            assert_eq!(
                reply.status(),
                StatusCode::NOT_FOUND,
                "{} router {method} {path}",
                family.name()
            );
        }
    }

    for (name, switch_is_native) in [("ai-embedding-switch", true), ("ai", false)] {
        let routes = BTreeMap::from([(name.into(), RouteBackend::Native)]);
        let table = RouteTable::new(FAMILIES, &routes, &state);
        assert_eq!(
            table.native_path(&state, &Method::GET, "/api/embeddings/switch", false),
            switch_is_native
        );
        assert_eq!(
            table.native_path(&state, &Method::GET, "/api/embeddings/status", false),
            !switch_is_native
        );
    }

    let tripwire = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("trip-wire bind");
    let tripwire_port = tripwire.local_addr().expect("trip-wire address").port();
    let context = Arc::new(pool_tripwire(tripwire_port));
    let baseline_tripwire = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("baseline trip-wire bind");
    let baseline_port = baseline_tripwire
        .local_addr()
        .expect("baseline trip-wire address")
        .port();
    let baseline_context = Arc::new(pool_tripwire(baseline_port));
    let browsers = Arc::new(BrowserTestingRegistry::new());
    let callers = callers(&browsers);
    let home = tempfile::tempdir().expect("credential fixture home");
    #[cfg(unix)]
    write_capability_signing_key(home.path(), &SIGNING_KEY).expect("fixture signing key");
    state = state
        .with_credential_home(home.path().to_path_buf())
        .with_agent_authority(Arc::new(SyntheticAuthority))
        .with_session_cookies(Arc::new(SessionCookieVerifier::new(pool(1))));
    state.context = Arc::clone(&context);
    let native = state.clone().with_browser_testing(
        BrowserTestingOwner::Native,
        Arc::clone(&browsers),
        Arc::new(SyntheticAuthority),
    );
    let python = state.with_browser_testing(
        BrowserTestingOwner::Python,
        browsers,
        Arc::new(SyntheticAuthority),
    );

    let recording: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_embeddings_auth_browser.json"
    ))
    .expect("class B POST recording");
    let refusal = browser_refusal();
    assert_eq!(
        recording["response"]["status"].as_u64(),
        Some(u64::from(refusal.status.as_u16())),
        "Python owner fixture HTTP status"
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&refusal.body).expect("refusal body"),
        recording["response"]["body"],
        "Python owner fixture refusal body"
    );

    for (owner, state) in [
        (BrowserTestingOwner::Native, &native),
        (BrowserTestingOwner::Python, &python),
    ] {
        let ai = door(state, FAMILIES, &native_routes());
        let empty = door(state, &[], &BTreeMap::new());
        let mut baseline_state = state.clone();
        baseline_state.context = Arc::clone(&baseline_context);
        let baseline = door(&baseline_state, &[&POOL_BASELINE_FAMILY], &BTreeMap::new());

        for (method, path) in &ROWS {
            for caller in &callers {
                let class_b = caller.admitted == Some(CallerClass::BrowserConfined);
                if owner == BrowserTestingOwner::Python && !class_b {
                    continue;
                }
                let label = format!("{owner:?} owner, {method} {path}, {}", caller.label);
                let class_b_post = class_b && method == Method::POST && *path == "/api/embeddings";
                let native_refusal = class_b_post && owner == BrowserTestingOwner::Native;
                // A selected unclaiming Native family runs the same admission
                // enrichment before falling through to the proxy.
                let (native_baseline, baseline_accesses) = send_with_pool_accesses(
                    &baseline,
                    request(method, path, &caller.headers),
                    &baseline_tripwire,
                )
                .await;
                if native_refusal {
                    assert!(
                        seen.try_recv().is_err(),
                        "{label}: native baseline forwarded"
                    );
                } else {
                    assert_eq!(only_forwarded(&mut seen, &label).uri, *path);
                }
                let (actual, ai_accesses) =
                    send_with_pool_accesses(&ai, request(method, path, &caller.headers), &tripwire)
                        .await;
                // browser_sessions.py:81–87 and auth_service.py:311–320 deny this POST.
                // The Native owner answers at the door. The Python owner relays to the stub.
                let expected = if class_b_post {
                    browser_refusal()
                } else {
                    backend_answer()
                };
                assert_eq!(actual, expected, "{label}: AI door");
                assert_eq!(native_baseline, actual, "{label}: native baseline door");
                assert!(
                    ai_accesses <= baseline_accesses,
                    "{label}: dormant AI route opened {ai_accesses} pool connections vs {baseline_accesses} on the unclaiming Native baseline",
                );

                let forwarded = if native_refusal {
                    assert!(seen.try_recv().is_err(), "{label}: AI door forwarded");
                    None
                } else {
                    Some(only_forwarded(&mut seen, &label))
                };
                assert_eq!(
                    send(&empty, request(method, path, &caller.headers)).await,
                    actual,
                    "{label}: empty door"
                );
                let Some(forwarded) = forwarded else {
                    assert!(seen.try_recv().is_err(), "{label}: empty door forwarded");
                    continue;
                };
                let baseline = only_forwarded(&mut seen, &label);
                assert_eq!(
                    forwarded.method, baseline.method,
                    "{label}: forwarded method"
                );
                assert_eq!(forwarded.uri, baseline.uri, "{label}: forwarded URI");
                assert_eq!(forwarded.body, baseline.body, "{label}: forwarded body");
                assert!(
                    forwarded.headers == baseline.headers,
                    "{label}: forwarded headers differ"
                );
                if caller.label == "forged identity headers" {
                    for (name, _) in &caller.headers {
                        assert!(
                            !forwarded.headers.contains_key(*name),
                            "{label}: forwarded {name}"
                        );
                    }
                }
            }
        }
    }

    let control = door(&native, &[&CLAIMING_FAMILY], &BTreeMap::new());
    for caller in callers.iter().filter(|caller| caller.admitted.is_some()) {
        let (reply, _) = send_with_pool_accesses(
            &control,
            request(&Method::GET, "/api/providers/models", &caller.headers),
            &tripwire,
        )
        .await;
        assert_eq!(
            reply.status,
            StatusCode::OK,
            "{}: native control",
            caller.label
        );
        assert!(
            reply.served_by_native,
            "{}: native control marker",
            caller.label
        );
        let admitted = format!("{:?}", caller.admitted);
        assert_eq!(
            reply.body.as_ref(),
            admitted.as_bytes(),
            "{}: admitted class",
            caller.label
        );
    }
    assert!(seen.try_recv().is_err(), "native control forwarded");

    // A connection outside the measured requests remains in the listener backlog.
    for (label, listener) in [("AI", &tripwire), ("native baseline", &baseline_tripwire)] {
        assert!(
            tokio::time::timeout(Duration::from_millis(30), listener.accept())
                .await
                .is_err(),
            "unmeasured {label} serve-pool connection",
        );
    }
    let serve_pool = context
        .serve_pool()
        .expect("control has the trip-wire pool");
    let acquire = tokio::spawn(async move { serve_pool.get().await });
    let (connection, _) = tokio::time::timeout(Duration::from_secs(2), tripwire.accept())
        .await
        .expect("pool control reached the trip-wire")
        .expect("accepted pool connection");
    drop(connection);
    assert!(acquire.await.expect("pool control joined").is_err());
}

#[tokio::test]
async fn node_and_absent_config_leave_python_routing() {
    assert_eq!(
        unimplemented_families(FAMILIES, &native_routes()),
        Vec::<String>::new(),
        "the registry recognizes all three AI route overrides",
    );
    let (backend, mut seen) = capturing_backend().await;
    let state = state(backend);
    let routes = BTreeMap::new();
    let table = RouteTable::new(FAMILIES, &routes, &state);
    let hub = FrontDoor::new(state.clone(), table);
    let table = RouteTable::new(FAMILIES, &routes, &state);
    for (method, path) in &ROWS {
        assert!(
            !table.native_path(&state, method, path, false),
            "{method} {path}"
        );
        assert_eq!(
            send(&hub, request(method, path, &[])).await,
            backend_answer(),
            "{method} {path}"
        );
        let got = only_forwarded(&mut seen, path);
        assert_eq!(&got.method, method);
        assert_eq!(got.uri, *path);
    }
    let native = door(
        &state,
        FAMILIES,
        &BTreeMap::from([("ai".into(), RouteBackend::Native)]),
    );
    let llm = "/api/llm/status";
    assert_eq!(
        send(&native, request(&Method::GET, llm, &[])).await,
        backend_answer()
    );
    assert_eq!(only_forwarded(&mut seen, llm).uri, llm);

    #[cfg(unix)]
    assert_node_relays_ai_paths(backend, &mut seen).await;
}

#[cfg(unix)]
async fn assert_node_relays_ai_paths(backend: SocketAddr, seen: &mut UnboundedReceiver<Seen>) {
    use gobby_core::bootstrap::parse_hub_database_bootstrap;
    use gobby_daemon::state::NodeServices;

    let home = tempfile::tempdir().expect("node home");
    let path = super::common::channel::write_bootstrap(
        home.path(),
        &format!("http://{backend}"),
        None,
        None,
    );
    let bootstrap =
        parse_hub_database_bootstrap(&std::fs::read_to_string(&path).expect("read node"))
            .expect("parse node")
            .expect("node config");
    let (services, _claim) = NodeServices::prepare(&bootstrap, &path, home.path())
        .expect("prepare node")
        .expect("node claim");
    let node = FrontDoor::node(services, false);
    let unowned = "/api/unowned-fixture";
    for (method, path) in &ROWS {
        let baseline = send(&node, request(method, unowned, &[])).await;
        assert_eq!(baseline, backend_answer(), "{method} unowned path");
        let baseline_relay = only_forwarded(seen, unowned);
        assert_eq!(baseline_relay.uri, unowned);
        assert_eq!(
            send(&node, request(method, path, &[])).await,
            baseline,
            "{method} {path}"
        );
        let relayed = only_forwarded(seen, path);
        assert_eq!(relayed.uri, *path);
        assert_eq!(relayed.method, baseline_relay.method);
        assert_eq!(relayed.body, baseline_relay.body);
    }
}

const CATALOG_ENDPOINT_KEY: &str = "synthetic-catalog-endpoint-key";
const CATALOG_EXECUTABLE: &str = "/fixture/catalog-bin/codex";

struct CatalogHealth;

impl WebChatHealth for CatalogHealth {
    fn health(&self, _provider: &str) -> ProviderHealth {
        ProviderHealth {
            available: true,
            startup_error: None,
        }
    }
}

/// Answers the one configured endpoint's model listing; launches nothing.
struct CatalogHost;

impl AiHost for CatalogHost {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        assert_eq!(
            (request.method.as_str(), request.url.as_str()),
            ("GET", "http://127.0.0.1:34/v1/models"),
            "catalog discovery destination",
        );
        Box::pin(async {
            Ok(HostResponse {
                status: StatusCode::OK,
                headers: HeaderMap::new(),
                body: Bytes::from_static(br#"{"data":[{"id":"synthetic-catalog-chat"}]}"#),
            })
        })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("model catalog must not launch a provider")
    }

    fn which(&self, name: &str) -> Option<PathBuf> {
        (name == "codex").then(|| PathBuf::from(CATALOG_EXECUTABLE))
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

struct NoSecrets;

impl SecretSource for NoSecrets {
    fn open_sealed<'a>(
        &'a self,
        _token: &'a str,
        _aad: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("the catalog fixture has no sealed values");
    }

    fn secret<'a>(&'a self, _name: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("the catalog fixture has no secret references");
    }
}

/// Family state over `active_values`, the catalog host and an optional local store.
pub(super) fn catalog_state(
    active_values: serde_json::Value,
    store: Option<LocalStore>,
) -> Arc<AiState> {
    let snapshot = AiConfigSnapshot::from_active(
        ActiveState {
            revision: 41,
            document: serde_json::from_value(serde_json::json!({
                "desired_values": {},
                "active_values": active_values,
                "desired_overrides": {},
                "pending_restart_keys": [],
                "failed_live_keys": {},
                "desired_bindings": {},
                "active_bindings": {},
            }))
            .expect("active state document"),
        },
        "ai-catalog-door-fixture",
    )
    .expect("valid synthetic catalog config");
    let (_, config) = tokio::sync::watch::channel(Some(Arc::new(snapshot)));
    AiState::with_serve_pool(config, Arc::new(NoSecrets), Arc::new(CatalogHost), store)
}

fn catalog_family() -> &'static ProvidersFamily {
    let ai = catalog_state(
        serde_json::json!({
            "ai.generation.endpoints.synthetic-catalog.api_base": "http://127.0.0.1:34/v1",
            "ai.generation.endpoints.synthetic-catalog.model": "synthetic-catalog-chat",
            "ai.generation.endpoints.synthetic-catalog.protocol": "openai-compatible",
            "ai.generation.endpoints.synthetic-catalog.api_key": CATALOG_ENDPOINT_KEY,
        }),
        None,
    );
    Box::leak(Box::new(ProvidersFamily::with_services(
        Arc::new(CatalogHealth),
        ai,
    )))
}

/// Caller, project and credential facts that no confined providers answer carries.
const CONFINED_WITHHELD: [(&str, &str); 6] = [
    ("endpoint credential", CATALOG_ENDPOINT_KEY),
    ("project identifier", PROJECT),
    ("session identifier", SESSION),
    ("project selector", "project_id"),
    ("raw auth header", "Bearer"),
    ("browser cookie", "gobby_session"),
];

fn is_json(headers: &HeaderMap) -> bool {
    headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"))
}

/// Reads `path` from `family` directly, which must answer 200 JSON, then from the shared
/// front door as a verified project-confined browser with the family mounted natively,
/// which must also answer 200 JSON. Returns the direct JSON, the confined body bytes and
/// the backend capture, so each test asserts its own no-relay outcome.
async fn direct_and_confined(
    family: &'static ProvidersFamily,
    path: &str,
) -> (serde_json::Value, Bytes, UnboundedReceiver<Seen>) {
    let mut direct = <ProvidersFamily as RouteFamily<()>>::router(family);
    let reply = tower_service::Service::call(
        &mut direct,
        Request::get(path)
            .body(Body::empty())
            .expect("direct request"),
    )
    .await
    .expect("direct response");
    assert_eq!(reply.status(), StatusCode::OK, "direct status for {path}");
    assert!(
        is_json(reply.headers()),
        "direct JSON content type for {path}"
    );
    let global: serde_json::Value = serde_json::from_slice(
        &reply
            .into_body()
            .collect()
            .await
            .expect("direct bytes")
            .to_bytes(),
    )
    .expect("direct JSON");

    let (backend, seen) = capturing_backend().await;
    let browsers = Arc::new(BrowserTestingRegistry::new());
    let callers = callers(&browsers);
    let browser = callers
        .iter()
        .find(|caller| caller.admitted == Some(CallerClass::BrowserConfined))
        .expect("confined browser caller");
    let state = state(backend)
        .with_session_cookies(Arc::new(SessionCookieVerifier::new(pool(1))))
        .with_browser_testing(
            BrowserTestingOwner::Native,
            Arc::clone(&browsers),
            Arc::new(SyntheticAuthority),
        );
    let routes = BTreeMap::from([("providers".to_owned(), RouteBackend::Native)]);
    let door = door(
        &state,
        &[family as &'static dyn RouteFamily<FrontDoorState>],
        &routes,
    );
    let response = door
        .handle(
            request(&Method::GET, path, &browser.headers),
            SocketAddr::from(([127, 0, 0, 1], 49152)),
            false,
        )
        .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "confined browser status for {path}"
    );
    assert!(
        is_json(response.headers()),
        "confined JSON content type for {path}"
    );
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("confined bytes")
        .to_bytes();
    (global, bytes, seen)
}

/// The shared front door serves a verified project-confined browser the global model
/// catalog natively: the same ordered provider groups, availability, models and pending
/// refresh facts the family serves any caller, with no project-keyed row or selector
/// metadata, no executable path, no endpoint credential and no raw auth header.
#[tokio::test]
async fn provider_models_serves_confined_browser() {
    let (global, bytes, mut seen) =
        direct_and_confined(catalog_family(), "/api/providers/models").await;
    assert!(
        matches!(seen.try_recv(), Err(TryRecvError::Empty)),
        "nothing relayed to the backend"
    );
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("confined catalog JSON");
    assert_eq!(
        body, global,
        "the confined browser reads the global catalog"
    );

    let recorded: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_providers_models_auth_browser.json"
    ))
    .expect("confined browser recording");
    let cli_rows = |body: &serde_json::Value| -> Vec<serde_json::Value> {
        body["providers"]
            .as_array()
            .expect("providers array")
            .iter()
            .filter(|row| {
                row["provider"]
                    .as_str()
                    .is_some_and(|name| !name.starts_with("endpoint:"))
            })
            .map(|row| serde_json::json!([row["provider"], row["refresh"]]))
            .collect()
    };
    assert_eq!(
        cli_rows(&body),
        cli_rows(&recorded["response"]["body"]),
        "recorded provider order and pending refresh",
    );
    let endpoint = body["providers"]
        .as_array()
        .expect("providers array")
        .iter()
        .find(|row| row["provider"] == "endpoint:synthetic-catalog")
        .expect("configured endpoint group");
    assert!(
        endpoint["models"]
            .as_array()
            .expect("endpoint models")
            .iter()
            .any(|model| model["canonical_id"] == "synthetic-catalog-chat"),
        "configured endpoint model",
    );
    let text = String::from_utf8_lossy(&bytes);
    for (label, withheld) in CONFINED_WITHHELD
        .into_iter()
        .chain([("executable path", CATALOG_EXECUTABLE)])
    {
        assert!(!text.contains(withheld), "confined catalog carries {label}");
    }
}

/// The shared front door serves a verified project-confined browser the global provider
/// list natively: the rows the family serves any caller, the CLI providers in the recorded
/// order and then the configured endpoint, each CLI's public resolved path and projected
/// unavailability reason, and no project-keyed, credential or browser authority data.
#[tokio::test]
async fn provider_list_serves_confined_browser() {
    let (global, bytes, mut seen) = direct_and_confined(catalog_family(), "/api/providers").await;
    assert!(
        matches!(seen.try_recv(), Err(TryRecvError::Empty)),
        "nothing relayed to the backend"
    );
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("confined list JSON");
    assert_eq!(
        body, global,
        "the confined browser reads the global provider list"
    );

    let recorded: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_providers_auth_browser.json"
    ))
    .expect("confined browser list recording");
    let names = |body: &serde_json::Value| -> Vec<serde_json::Value> {
        body["providers"]
            .as_array()
            .expect("providers array")
            .iter()
            .map(|row| row["name"].clone())
            .collect()
    };
    let recorded_names = names(&recorded["response"]["body"]);
    let served_names = names(&body);
    let (cli, extra) = served_names.split_at(recorded_names.len().min(served_names.len()));
    assert_eq!(cli, recorded_names, "recorded global provider order");
    assert_eq!(
        extra,
        [serde_json::json!("endpoint:synthetic-catalog")],
        "the configured endpoint row follows the CLI providers",
    );

    let rows = body["providers"].as_array().expect("providers array");
    let row = |name: &str| {
        rows.iter()
            .find(|row| row["name"] == name)
            .unwrap_or_else(|| panic!("{name} row"))
    };
    let codex = row("codex");
    assert_eq!(
        (&codex["path"], &codex["installed"]),
        (
            &serde_json::json!(CATALOG_EXECUTABLE),
            &serde_json::json!(true)
        ),
        "the resolved CLI path is public",
    );
    let agy = row("agy");
    assert!(
        agy["unavailable_reason"].is_string() && agy["unavailable_reason"] == agy["startup_error"],
        "the version gate's projected reason",
    );
    for name in ["claude", "codex", "droid", "grok"] {
        assert!(
            row(name)["unavailable_reason"].is_null(),
            "{name} carries no version gate reason"
        );
    }
    let text = String::from_utf8_lossy(&bytes);
    for (label, withheld) in CONFINED_WITHHELD {
        assert!(!text.contains(withheld), "confined list carries {label}");
    }
}

const CAPACITY_OWNER: &str = "974f6f74-40c4-4d06-87f9-641b3f610b04";
const OTHER_MACHINE: &str = "974f6f74-40c4-4d06-87f9-641b3f610b05";
const OTHER_MACHINE_SOURCE: &str = "synthetic-other-machine-source";
const OBSERVED_AT: &str = "2026-01-01T00:00:00+00:00";

/// An isolated migrated database where the serving machine and a second machine each hold
/// a persisted codex capacity row at one fixed observation time, the second marked with its
/// own source version.
fn capacity_database() -> RunDatabase {
    let url = database_url_for_tests().expect("set DATABASE_URL to the isolated test hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    let database = migrated_database(&guard).expect("start a migrated run database");
    let mut client =
        connect_readwrite_without_grant(database.url()).expect("connect the capacity database");
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) \
             VALUES ('{CAPACITY_OWNER}', 'capacity-door@test.local', 'capacity-door', 'x'); \
             INSERT INTO machines (id, hostname, owner_user_id) \
             VALUES ('{MACHINE}', 'capacity-door-serving', '{CAPACITY_OWNER}'), \
                    ('{OTHER_MACHINE}', 'capacity-door-other', '{CAPACITY_OWNER}');"
        ))
        .expect("seed the fixture machines");
    let recorded = include_str!(
        "../../../tests/contracts/v3/seeds/catalog_ai_providers_usage_no_reporter_persisted.sql"
    )
    .replace(
        "now() - interval '2 hours'",
        &format!("TIMESTAMPTZ '{OBSERVED_AT}'"),
    );
    for (machine, source) in [
        (MACHINE, "catalog-ai-seed"),
        (OTHER_MACHINE, OTHER_MACHINE_SOURCE),
    ] {
        client
            .batch_execute(
                &recorded
                    .replace("21000000-0000-4000-8000-000000000002", machine)
                    .replace("catalog-ai-seed", source),
            )
            .expect("seed a persisted capacity row");
    }
    let rows: i64 = client
        .query_one(
            "SELECT count(*) FROM provider_capacity_snapshots WHERE provider = 'codex'",
            &[],
        )
        .expect("count the codex capacity rows")
        .get(0);
    assert_eq!(rows, 2, "both machines hold a codex capacity row");
    database
}

/// The shared front door serves a verified project-confined browser the serving machine's
/// capacity snapshots natively, with no usage reporter: the recorded empty snapshot for a
/// provider with no observation, and the serving machine's persisted snapshot, never a
/// second machine's row for the same provider.
#[tokio::test]
async fn provider_usage_serves_confined_browser() {
    let database = tokio::task::spawn_blocking(capacity_database)
        .await
        .expect("capacity seed task");
    let pool = Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-ai-usage-door-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("build the isolated capacity pool");
    let store = LocalStore {
        pool: Arc::new(pool),
        machine_id: MACHINE.into(),
    };
    let family: &'static ProvidersFamily = Box::leak(Box::new(ProvidersFamily::with_services(
        Arc::new(CatalogHealth),
        catalog_state(serde_json::json!({}), Some(store)),
    )));

    let empty: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_providers_usage_auth_browser.json"
    ))
    .expect("confined browser usage recording");
    let path = empty["request"]["path"]
        .as_str()
        .expect("recorded empty usage path");
    let (global, bytes, mut seen) = direct_and_confined(family, path).await;
    assert!(
        matches!(seen.try_recv(), Err(TryRecvError::Empty)),
        "nothing relayed to the backend for the empty snapshot"
    );
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("confined empty JSON");
    assert_eq!(
        body, global,
        "the confined browser reads the empty snapshot"
    );
    assert_eq!(body, empty["response"]["body"], "recorded empty snapshot");
    let empty_text = String::from_utf8_lossy(&bytes).into_owned();

    let mut persisted: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/v3/catalog_ai_providers_usage_no_reporter_persisted.json"
    ))
    .expect("recorded persisted usage response");
    let path = persisted["request"]["path"]
        .as_str()
        .expect("recorded persisted usage path")
        .to_owned();
    let expected = &mut persisted["response"]["body"];
    expected["observed_at"] = serde_json::json!(OBSERVED_AT);
    expected["details"]["components"]["codex:synthetic-daily"]["source_observed_at"] =
        serde_json::json!(OBSERVED_AT);
    let (global, bytes, mut seen) = direct_and_confined(family, &path).await;
    assert!(
        matches!(seen.try_recv(), Err(TryRecvError::Empty)),
        "nothing relayed to the backend for the persisted snapshot"
    );
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("confined persisted JSON");
    assert_eq!(
        body, global,
        "the confined browser reads the persisted snapshot"
    );
    assert_eq!(body, *expected, "recorded persisted snapshot");
    assert_eq!(
        body["source_version"], "catalog-ai-seed",
        "the serving machine's snapshot"
    );
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        !text.contains(OTHER_MACHINE_SOURCE),
        "confined usage carries another machine's snapshot"
    );
    for (label, withheld) in CONFINED_WITHHELD {
        assert!(
            !text.contains(withheld) && !empty_text.contains(withheld),
            "confined usage carries {label}"
        );
    }
}
