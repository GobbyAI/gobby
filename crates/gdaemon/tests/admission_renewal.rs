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
use gobby_core::bootstrap::RouteBackend;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_daemon::front_door::admission::agent::HubAgentAuthority;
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

/// The production door over the runtime family routed `backend`.
fn door(
    target: SocketAddr,
    home: &tempfile::TempDir,
    runtime: &'static RuntimeFamily,
    backend: RouteBackend,
) -> FrontDoor {
    let auth = Arc::new(
        AuthState::new(
            "admission-renewal-boot-secret".into(),
            None,
            home.path().join("bootstrap.yaml"),
        )
        .expect("auth state"),
    );
    // Production's agent authority (serve.rs:508), over the same unreachable hub, so a bearer
    // reaches token verification.
    let state = FrontDoorState::new(target, BackendState::Down, auth)
        .with_credential_home(home.path().to_path_buf())
        .with_agent_authority(Arc::new(HubAgentAuthority::new(unreachable_pool())));
    let routes = BTreeMap::from([("runtime".to_owned(), backend)]);
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [runtime];
    let table = RouteTable::new(&families, &routes, &state);
    FrontDoor::new(state, table)
}

/// One client answer: status and body (a non-JSON body reads as a string).
type Answer = (u16, Value);

async fn post(door: &FrontDoor, token: &str, body: &Value) -> Answer {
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
