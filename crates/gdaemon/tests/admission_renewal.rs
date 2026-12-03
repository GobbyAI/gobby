//! Agent-bearer admission on `POST /api/runtime/handshake` (rulings R17, R25).
//!
//! When the runtime family is routed Native, an Agent bearer the front door refuses on the
//! handshake is the family's: it claims the refusal and the door answers it, so nothing reaches
//! Python (R25). Routed Proxy, the request is forwarded unchanged.
//!
//! The backend's health is Down and the runtime family's pool points at a closed port, so an
//! answer that is not a forward proves native service. A live stub backend records every forward.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, Response};
use bytes::Bytes;
use gobby_core::admission::AgentClaims;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_daemon::front_door::admission::agent::{
    AgentAuthority, AuthorityUnavailable, HubAgentAuthority, LookupError,
};
use gobby_daemon::front_door::auth::AuthState;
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

const HANDSHAKE_PATH: &str = "/api/runtime/handshake";
const HOST: &str = "127.0.0.1:60887";
const PEER: &str = "127.0.0.1:4100";
const BACKEND: &str = "backend";
const MACHINE: &str = "21000000-0000-4000-8000-000000000002";
const PROJECT: &str = "21000000-0000-4000-8000-000000000003";
const SESSION: &str = "21000000-0000-4000-8000-000000000004";
const RUN: &str = "21000000-0000-4000-8000-000000000005";

/// The daemon's capability signing key, and a key it never issued.
const SIGNING_KEY: [u8; 32] = [0x21; 32];
const FOREIGN_KEY: [u8; 32] = [0x42; 32];

/// What the backend saw: each forwarded path and body.
type Seen = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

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
                    async move {
                        let path = request.uri().path().to_owned();
                        let body = request
                            .into_body()
                            .collect()
                            .await
                            .map(|collected| collected.to_bytes().to_vec())
                            .unwrap_or_default();
                        record.lock().expect("backend record").push((path, body));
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

fn take_forwarded(seen: &Seen) -> Vec<(String, Vec<u8>)> {
    std::mem::take(&mut *seen.lock().expect("backend record"))
}

/// A pool whose every connection attempt fails.
fn unreachable_pool() -> Arc<Pool> {
    Arc::new(
        Pool::build(
            "postgresql://test@127.0.0.1:1/test",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-admission-renewal-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("lazy pool"),
    )
}

/// A Gobby home with the machine identity, a bootstrap and the capability signing key.
fn home() -> tempfile::TempDir {
    let home = tempfile::tempdir().expect("a temporary gobby home");
    std::fs::write(home.path().join("machine_id"), MACHINE).expect("machine id");
    std::fs::write(
        home.path().join("bootstrap.yaml"),
        "database_url: 'postgresql://test@127.0.0.1:1/test'\n",
    )
    .expect("bootstrap");
    write_capability_signing_key(home.path(), &SIGNING_KEY).expect("signing key");
    home
}

fn runtime(home: &tempfile::TempDir) -> &'static RuntimeFamily {
    Box::leak(Box::new(RuntimeFamily::new(
        unreachable_pool(),
        home.path().to_owned(),
    )))
}

/// The production door over the runtime family routed `backend`, with production's agent
/// authority (serve.rs:508) over the same unreachable hub, so a bearer reaches token
/// verification.
fn door(
    target: SocketAddr,
    home: &tempfile::TempDir,
    runtime: &'static RuntimeFamily,
    backend: RouteBackend,
) -> FrontDoor {
    let authority = Arc::new(HubAgentAuthority::new(unreachable_pool()));
    door_over(target, home, runtime, backend, authority)
}

fn door_over(
    target: SocketAddr,
    home: &tempfile::TempDir,
    runtime: &'static RuntimeFamily,
    backend: RouteBackend,
    authority: Arc<dyn AgentAuthority>,
) -> FrontDoor {
    let auth = Arc::new(
        AuthState::new(
            "admission-renewal-boot-secret".into(),
            None,
            home.path().join("bootstrap.yaml"),
        )
        .expect("auth state"),
    );
    let state = FrontDoorState::new(target, BackendState::Down, auth)
        .with_credential_home(home.path().to_path_buf())
        .with_agent_authority(authority);
    let routes = BTreeMap::from([("runtime".to_owned(), backend)]);
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [runtime];
    let table = RouteTable::new(&families, &routes, &state);
    FrontDoor::new(state, table)
}

/// One client answer: status and body (a non-JSON body reads as a string).
type Answer = (u16, Value);

async fn post(door: &FrontDoor, token: &str, body: &Value) -> Answer {
    post_as(door, token, &[], body).await
}

/// [`post`] with the identity headers `identity`.
async fn post_as(
    door: &FrontDoor,
    token: &str,
    identity: &[(&'static str, &str)],
    body: &Value,
) -> Answer {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri(HANDSHAKE_PATH)
        .body(Body::from(body.to_string()))
        .expect("a request");
    let headers = request.headers_mut();
    headers.insert("host", HeaderValue::from_static(HOST));
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    headers.insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {token}")).expect("a bearer header"),
    );
    for (name, value) in identity {
        headers.insert(
            *name,
            HeaderValue::from_str(value).expect("an identity header"),
        );
    }
    let peer: SocketAddr = PEER.parse().expect("a fixture peer");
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

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

/// An unexpired agent_run token signed with a key the daemon never issued.
fn forged_token() -> String {
    let now = now();
    mint_agent_token(
        &FOREIGN_KEY,
        &AgentTokenClaims {
            session_id: SESSION,
            project_id: PROJECT,
            machine_id: MACHINE,
            iat: now,
            exp: now + 600,
            agent_run_id: Some(RUN),
            managed_execution_id: None,
            kind: Some("agent_run"),
        },
    )
}

#[tokio::test]
async fn native_handshake_agent_refusal_is_not_proxied() {
    let (target, seen) = recording_backend().await;
    let home = home();
    let runtime = runtime(&home);
    let token = forged_token();
    let body = json!({"machine_id": MACHINE, "project_id": PROJECT});

    // Proxy: the refused bearer's request reaches Python unchanged.
    let proxied = door(target, &home, runtime, RouteBackend::Proxy);
    assert_eq!(
        (post(&proxied, &token, &body).await, take_forwarded(&seen)),
        (
            (200, Value::String(BACKEND.into())),
            vec![(HANDSHAKE_PATH.to_owned(), body.to_string().into_bytes())]
        ),
        "Proxy: the handshake is forwarded"
    );

    // Native: the runtime family claims the refusal and the door answers it.
    let native = door(target, &home, runtime, RouteBackend::Native);
    let answer = post(&native, &token, &body).await;
    let reached = take_forwarded(&seen);
    assert_eq!(
        (answer, reached.len()),
        (
            (
                401,
                json!({"error": "Request rejected", "code": "capability_invalid"})
            ),
            0
        ),
        "Native: the agent refusal is answered, never proxied (R25)"
    );
}

const OTHER_PROJECT: &str = "21000000-0000-4000-8000-000000000013";
const OTHER_SESSION: &str = "21000000-0000-4000-8000-000000000014";
const OTHER_RUN: &str = "21000000-0000-4000-8000-000000000015";

const PROJECT_HEADER: &str = "x-gobby-project-id";
const SESSION_HEADER: &str = "x-gobby-session-id";
const RUN_HEADER: &str = "x-gobby-agent-run-id";

/// The seat's own identity headers.
const SEAT: [(&str, &str); 3] = [
    (PROJECT_HEADER, PROJECT),
    (SESSION_HEADER, SESSION),
    (RUN_HEADER, RUN),
];

/// An authority with fixed answers: the liveness of every claim and the session that every
/// reference names.
struct Fixed {
    live: Result<bool, LookupError>,
    resolved: Result<Option<&'static str>, LookupError>,
}

/// The seat's run is live, and a session reference names the seat's own session.
const LIVE: Fixed = Fixed {
    live: Ok(true),
    resolved: Ok(Some(SESSION)),
};

impl AgentAuthority for Fixed {
    fn liveness<'a>(&'a self, _claims: &'a AgentClaims) -> BoxFut<'a, Result<bool, LookupError>> {
        Box::pin(async move { self.live })
    }

    fn resolve_session_checked<'a>(
        &'a self,
        _reference: &'a str,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, LookupError>> {
        Box::pin(async move { self.resolved.map(|id| id.map(str::to_owned)) })
    }

    fn is_live<'a>(
        &'a self,
        _claims: &'a AgentClaims,
    ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
        Box::pin(async move {
            match self.live {
                Err(LookupError::Pool) => Err(AuthorityUnavailable),
                answer => Ok(answer == Ok(true)),
            }
        })
    }

    fn resolve_session<'a>(
        &'a self,
        _reference: &'a str,
        _project_id: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
        Box::pin(async move {
            match self.resolved {
                Err(LookupError::Pool) => Err(AuthorityUnavailable),
                answer => Ok(answer.ok().flatten().map(str::to_owned)),
            }
        })
    }
}

/// A token of the seat's session, signed with the daemon's key and expired a minute ago.
fn expired_token(agent_run_id: Option<&str>, managed_execution_id: Option<&str>) -> String {
    let now = now();
    mint_agent_token(
        &SIGNING_KEY,
        &AgentTokenClaims {
            session_id: SESSION,
            project_id: PROJECT,
            machine_id: MACHINE,
            iat: now - 3600,
            exp: now - 60,
            agent_run_id,
            managed_execution_id,
            kind: Some(if agent_run_id.is_some() {
                "agent_run"
            } else {
                "tool_chat"
            }),
        },
    )
}

/// The native door's answer to `token` presented with `identity` under `authority`, and how
/// many requests reached the backend.
async fn renewal(
    authority: Fixed,
    token: &str,
    identity: &[(&'static str, &str)],
) -> (Answer, usize) {
    let (target, seen) = recording_backend().await;
    let home = home();
    let door = door_over(
        target,
        &home,
        runtime(&home),
        RouteBackend::Native,
        Arc::new(authority),
    );
    let body = json!({"machine_id": MACHINE, "project_id": PROJECT});
    let answer = post_as(&door, token, identity, &body).await;
    (answer, take_forwarded(&seen).len())
}

/// The refusal of an expired capability, answered by the door. Issuance reads the hub before
/// anything else and answers 503 here, so a 401 also shows that issuance was never entered.
fn capability_expired() -> (Answer, usize) {
    let body = json!({"error": "Request rejected", "code": "capability_expired"});
    ((401, body), 0)
}

/// An admitted renewal enters native issuance, which finds no hub.
fn renewing() -> (Answer, usize) {
    let body = json!({"status": "error", "message": "Hub temporarily unavailable"});
    ((503, body), 0)
}

/// An expired token of a live run renews from its own seat, whether its session header is the
/// session's id or a reference that resolves to it.
#[tokio::test]
async fn live_same_seat_renews() {
    let token = expired_token(Some(RUN), None);
    let mut by_reference = SEAT;
    by_reference[1].1 = "#4";
    assert_eq!(
        [
            ("session id", renewal(LIVE, &token, &SEAT).await),
            (
                "session reference",
                renewal(LIVE, &token, &by_reference).await
            ),
        ],
        [
            ("session id", renewing()),
            ("session reference", renewing()),
        ]
    );
}

/// A seat that is no longer live, names no identity or holds a token with no agent run cannot
/// renew.
#[tokio::test]
async fn native_handshake_refuses_expired_foreign_seat_without_proxy_or_writes() {
    let token = expired_token(Some(RUN), None);
    let runless = expired_token(None, Some(RUN));
    let runless_seat = [
        (PROJECT_HEADER, PROJECT),
        (SESSION_HEADER, SESSION),
        ("x-gobby-managed-execution-id", RUN),
    ];
    let ended = Fixed {
        live: Ok(false),
        ..LIVE
    };
    assert_eq!(
        [
            ("run ended", renewal(ended, &token, &SEAT).await),
            ("no identity headers", renewal(LIVE, &token, &[]).await),
            ("no run header", renewal(LIVE, &token, &SEAT[..2]).await),
            (
                "no agent run claim",
                renewal(LIVE, &runless, &runless_seat).await
            ),
        ],
        [
            ("run ended", capability_expired()),
            ("no identity headers", capability_expired()),
            ("no run header", capability_expired()),
            ("no agent run claim", capability_expired()),
        ]
    );
}

/// Python reads any liveness failure as not live, a hub outage included
/// (auth_service.py, `expired_renewal_claims`).
#[tokio::test]
async fn native_handshake_refuses_renewal_when_liveness_lookup_fails() {
    let token = expired_token(Some(RUN), None);
    let failing = |error| Fixed {
        live: Err(error),
        ..LIVE
    };
    assert_eq!(
        [
            renewal(failing(LookupError::Pool), &token, &SEAT).await,
            renewal(failing(LookupError::Query), &token, &SEAT).await,
        ],
        [capability_expired(), capability_expired()]
    );
}

/// A session reference that cannot be resolved matches no seat, whatever the cause.
#[tokio::test]
async fn native_handshake_refuses_renewal_when_selector_resolution_fails() {
    let token = expired_token(Some(RUN), None);
    let mut by_reference = SEAT;
    by_reference[1].1 = "#4";
    let resolving = |resolved| Fixed { resolved, ..LIVE };
    let mut actual = Vec::new();
    for resolved in [Err(LookupError::Pool), Err(LookupError::Query), Ok(None)] {
        let answer = renewal(resolving(resolved), &token, &by_reference).await;
        actual.push((resolved, answer));
    }
    assert_eq!(
        actual,
        [
            (Err(LookupError::Pool), capability_expired()),
            (Err(LookupError::Query), capability_expired()),
            (Ok(None), capability_expired()),
        ]
    );
}

/// An expired token presented by another session, project or run is refused.
#[tokio::test]
async fn expired_token_reuse_elsewhere_401() {
    let token = expired_token(Some(RUN), None);
    let elsewhere = Fixed {
        resolved: Ok(Some(OTHER_SESSION)),
        ..LIVE
    };
    let mut other_project = SEAT;
    other_project[0].1 = OTHER_PROJECT;
    let mut other_session = SEAT;
    other_session[1].1 = OTHER_SESSION;
    let mut other_run = SEAT;
    other_run[2].1 = OTHER_RUN;
    assert_eq!(
        [
            ("project", renewal(LIVE, &token, &other_project).await),
            ("session", renewal(elsewhere, &token, &other_session).await),
            ("run", renewal(LIVE, &token, &other_run).await),
        ],
        [
            ("project", capability_expired()),
            ("session", capability_expired()),
            ("run", capability_expired()),
        ]
    );
}
