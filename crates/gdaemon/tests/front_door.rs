//! `gdaemon serve` front door against in-process stub backends.

use super::common;

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::time::Instant;

use axum::body::Body;
use bytes::Bytes;
use common::fixture_isolation::{FixtureRoot, fixture_command, isolated_command};
use common::{
    TIMEOUT, frame, head_has, local_non_loopback_ipv4, read_exact_into, refused_addr, self_signed,
    self_signed_settings, start_front_door, start_front_door_on, start_tls_front_door, tls_connect,
    ws_backend, ws_client, ws_upgrade,
};
use gobby_core::bootstrap::{RouteBackend, TlsBootstrap, TlsMode, parse_hub_database_bootstrap};
use gobby_daemon::front_door::auth::{
    AuthState, KeyIdentity, KeyResolver, PostgresKeyResolver, ResolveFuture,
};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::proxy;
use gobby_daemon::front_door::routes::{FAMILIES, RouteTable};
use gobby_daemon::front_door::tls;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_daemon::serve::{bind, companion_addr, plaintext_allowed};
use gobby_daemon::startup::StartForm;
use http_body_util::{BodyExt, Full};
use hyper::body::{Frame, Incoming};
use hyper::header::HeaderValue;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};

#[cfg(unix)]
#[path = "front_door/code_index.rs"]
pub(super) mod code_index;
#[path = "front_door/public_paths.rs"]
mod public_paths;

/// A response body fed chunk by chunk from a channel.
const TEST_API_KEY: &str = "gobby_003aUlTJC7tjlCTQj2uNU3MFagCXG9LRKRcwGkBIDlf1Yo7hP";

async fn request_challenge(door: &FrontDoor, body: serde_json::Value) -> Response<Body> {
    let request = Request::post("/api/runtime/handshake/challenge")
        .header("content-type", "application/json")
        .header("x-gobby-user-id", "forged-user")
        .header("x-gobby-machine-id", "forged-machine")
        .header("x-gobby-key-id", "forged-key")
        .header("x-gobby-front-door", "forged-secret")
        .body(Body::from(body.to_string()))
        .expect("challenge");
    door.handle(request, "127.0.0.1:1234".parse().expect("peer"), false)
        .await
}

async fn response_json(response: Response<Body>) -> serde_json::Value {
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    serde_json::from_slice(&body).expect("json")
}

#[tokio::test]
async fn interactive_challenge_cannot_expose_managed_signing_key() {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;

    let home = tempfile::tempdir().expect("home");
    let path = home.path().join("bootstrap.yaml");
    std::fs::write(&path, format!("api_key: {TEST_API_KEY}\n")).expect("key");
    let (backend, mut seen) = header_backend().await;
    let auth = Arc::new(AuthState::new("boot-secret".into(), None, path).expect("auth"));
    let state = FrontDoorState::new(backend, BackendState::Down, auth);
    let table = RouteTable::new(FAMILIES, &BTreeMap::new(), &state);
    let door = FrontDoor::new(state, table);
    let response = request_challenge(
        &door,
        serde_json::json!({"nonce": "Z29iYnktbWFuYWdlZC10b2tlbi12MQ=="}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let mut mac = Hmac::<Sha256>::new_from_slice(TEST_API_KEY.as_bytes()).expect("HMAC key");
    mac.update(b"gobby-managed-token-v1");
    let signing_key: String = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_ne!(response_json(response).await["proof"], signing_key);
    assert!(seen.try_recv().is_err(), "native challenge reached Python");
}

#[tokio::test]
async fn interactive_challenge_answered_locally() {
    let home = tempfile::tempdir().expect("home");
    let path = home.path().join("bootstrap.yaml");
    std::fs::write(&path, format!("api_key: {TEST_API_KEY}\n")).expect("key");
    let (backend, mut seen) = header_backend().await;
    let auth = Arc::new(AuthState::new("boot-secret".into(), None, path.clone()).expect("auth"));
    let state = FrontDoorState::new(backend, BackendState::Down, auth);
    let table = RouteTable::new(FAMILIES, &BTreeMap::new(), &state);
    let door = FrontDoor::new(state, table);
    for body in [
        serde_json::json!({"nonce": "aGVsbG8="}),
        serde_json::json!({"nonce": "aGVsbG8"}),
        serde_json::json!({"nonce": "aGVsbG8", "kind": "managed", "caller": {"kind": "interactive"}}),
        serde_json::json!({"nonce": "aGVsbG8", "kind": "unknown", "caller": {}}),
    ] {
        let response = request_challenge(&door, body).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(response.headers()["content-type"], "application/json");
        assert_eq!(
            response_json(response).await,
            serde_json::json!({"proof": "4163c345e4d8622b215e6153831f84cd9f9f5d1dbac5f27bd3760568c3e3ee73"})
        );
    }
    std::fs::write(
        &path,
        "api_key: gobby_00000000000000000000000000000000000000000002CZclj\n",
    )
    .expect("rotate");
    let response = request_challenge(&door, serde_json::json!({"nonce": "aGVsbG8"})).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response_json(response).await["proof"],
        "06c880760459f24b9d4814114c4e6d088427b1f1af1e48552f20bfa222fb9dbd"
    );
    for nonce in ["a".repeat(45), "!invalid!".into(), "aGVsbG8===".into()] {
        let response = request_challenge(&door, serde_json::json!({"nonce": nonce})).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
    let response = request_challenge(
        &door,
        serde_json::json!({"nonce": "aGVsbG8", "unknown": true}),
    )
    .await;
    assert!(response.status().is_client_error());
    let response = request_challenge(
        &door,
        serde_json::json!({"nonce": "aGVsbG8", "caller": {"unknown": true}}),
    )
    .await;
    assert!(response.status().is_client_error());
    for body in [
        serde_json::json!({"nonce": "aGVsbG8", "kind": "unknown"}),
        serde_json::json!({"nonce": "aGVsbG8", "kind": "interactive", "caller": {"kind": "unknown"}}),
    ] {
        let response = request_challenge(&door, body).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(response_json(response).await["code"], "claims_mismatch");
    }
    for authorization in ["Bearer unknown", ""] {
        let request = Request::post("/api/runtime/handshake/challenge")
            .header("authorization", authorization)
            .body(Body::from("not JSON"))
            .expect("request");
        let response = door
            .handle(request, "127.0.0.1:1234".parse().expect("peer"), false)
            .await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            response_json(response).await["code"],
            "credential_before_proof"
        );
    }
    for content in ["api_key: ''\n", "bind_host: 127.0.0.1\n", "not: [valid"] {
        std::fs::write(&path, content).expect("unavailable key");
        let response = request_challenge(&door, serde_json::json!({"nonce": "aGVsbG8"})).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response_json(response).await["code"],
            "key_resolver_unavailable"
        );
    }
    std::fs::remove_file(&path).expect("remove bootstrap");
    let response = request_challenge(&door, serde_json::json!({"nonce": "aGVsbG8"})).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(seen.try_recv().is_err(), "native challenges reached Python");
    for body in [
        serde_json::json!({"nonce": "aGVsbG8", "kind": "managed", "claims": {}}),
        serde_json::json!({"nonce": "aGVsbG8", "kind": "unknown", "caller": {"kind": "managed", "claims": {}}}),
    ] {
        let response = request_challenge(&door, body).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .into_body()
                .collect()
                .await
                .expect("managed body")
                .to_bytes(),
            Bytes::from_static(b"ok")
        );
        let (path, headers) = tokio::time::timeout(TIMEOUT, seen.recv())
            .await
            .expect("managed forwarding")
            .expect("headers");
        assert_eq!(path, "/api/runtime/handshake/challenge");
        for name in [
            "x-gobby-user-id",
            "x-gobby-machine-id",
            "x-gobby-key-id",
            "x-gobby-front-door",
        ] {
            assert!(!headers.contains_key(name), "{name}");
        }
    }
}

struct FixedResolver {
    calls: Mutex<Vec<String>>,
    identity: Option<KeyIdentity>,
}

impl KeyResolver for FixedResolver {
    fn resolve<'a>(&'a self, key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async move {
            self.calls
                .lock()
                .expect("resolver calls")
                .push(key_hash.to_owned());
            Ok(self.identity.clone())
        })
    }
}

struct FailedResolver;

#[tokio::test]
async fn postgres_resolver_and_resolverless_door_fail_closed() {
    let target = refused_addr().await;
    let unreachable = gobby_core::postgres_pool::Pool::build(
        "postgresql://test@127.0.0.1:1/test",
        gobby_core::postgres_pool::PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-front-door-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("lazy pool");
    let resolver = Arc::new(PostgresKeyResolver::new(Arc::new(unreachable)));
    let front_door = authenticated_front_door(target, resolver);
    let auth = Arc::new(
        AuthState::new("boot-secret".into(), None, Default::default()).expect("resolverless auth"),
    );
    let state = FrontDoorState::new(target, BackendState::Down, auth);
    let table = RouteTable::new(FAMILIES, &BTreeMap::new(), &state);
    let resolverless = FrontDoor::new(state, table);
    for door in [front_door, resolverless] {
        let request = Request::builder()
            .uri("/api/mcp/servers")
            .header("authorization", format!("Bearer {TEST_API_KEY}"))
            .body(Body::empty())
            .expect("request");
        let response = door
            .handle(request, "127.0.0.1:1234".parse().expect("peer"), false)
            .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(body["code"], "key_resolver_unavailable");
    }
}

#[path = "front_door/key_lookup.rs"]
mod key_lookup;

impl KeyResolver for FailedResolver {
    fn resolve<'a>(&'a self, _key_hash: &'a str) -> ResolveFuture<'a> {
        Box::pin(async { anyhow::bail!("isolated resolver failure") })
    }
}

#[cfg(unix)]
#[tokio::test]
async fn resolver_error_is_503_and_missing_authority_refuses_start() {
    let front_door = authenticated_front_door(refused_addr().await, Arc::new(FailedResolver));
    let request = Request::builder()
        .uri("/api/mcp/servers")
        .header("authorization", format!("Bearer {TEST_API_KEY}"))
        .body(Body::empty())
        .expect("request");
    let response = front_door
        .handle(request, "127.0.0.1:1234".parse().expect("peer"), false)
        .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(body["code"], "key_resolver_unavailable");

    let home = tempfile::tempdir().expect("home");
    let mut ports = Vec::new();
    while ports.len() < 2 {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("probe");
        let port = probe.local_addr().expect("probe addr").port();
        if port <= 65435
            && !gobby_test_support::ports::is_excluded(port)
            && !gobby_test_support::ports::is_excluded(port + 100)
            && !ports.contains(&port)
        {
            ports.push(port);
        }
    }
    gobby_core::durable_file::durable_replace(
        &home.path().join("bootstrap.yaml"),
        format!("daemon_port: {}\nwebsocket_port: {}\n", ports[0], ports[1]).as_bytes(),
        0o600,
    )
    .expect("bootstrap");
    std::fs::write(
        home.path().join("machine_id"),
        "21000000-0000-4000-8000-000000000002",
    )
    .expect("standalone machine ID");
    let (reader, writer) = std::io::pipe().expect("pipe");
    drop(writer);
    let output = isolated_command(Path::new(env!("CARGO_BIN_EXE_gdaemon")), home.path())
        .arg("serve")
        .env("GOBBY_PARENT_FD", "0")
        .stdin(std::process::Stdio::from(reader))
        .output()
        .expect("serve refusal");
    assert!(
        !output.status.success(),
        "serve accepted a missing database_url"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("runtime ownership requires bootstrap database_url")
    );
}

#[tokio::test]
async fn break_glass_header_passes_through_when_resolver_fails() {
    let (backend, mut seen) = header_backend().await;
    let front_door = authenticated_front_door(backend, Arc::new(FailedResolver));
    let request = Request::builder()
        .uri("/api/mcp/servers")
        .header("x-gobby-break-glass", "recovery-secret")
        .header("x-gobby-user-id", "forged-user")
        .header("x-gobby-machine-id", "forged-machine")
        .header("x-gobby-key-id", "forged-key")
        .header("x-gobby-front-door", "forged-secret")
        .body(Body::empty())
        .expect("request");
    let response = front_door
        .handle(request, "127.0.0.1:1234".parse().expect("peer"), false)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let (_, headers) = tokio::time::timeout(TIMEOUT, seen.recv())
        .await
        .expect("backend request")
        .expect("headers");
    assert_eq!(headers["x-gobby-break-glass"], "recovery-secret");
    for name in [
        "x-gobby-user-id",
        "x-gobby-machine-id",
        "x-gobby-key-id",
        "x-gobby-front-door",
    ] {
        assert!(!headers.contains_key(name), "{name}");
    }
}

#[tokio::test]
async fn unparsable_keys_skip_resolver_and_are_forwarded_while_revoked_keys_refuse() {
    let resolver = Arc::new(FixedResolver {
        calls: Mutex::new(Vec::new()),
        identity: None,
    });
    let front_door = authenticated_front_door(refused_addr().await, resolver.clone());
    // A bearer that is not a space-separated parsable API key is left for the backend to
    // answer, so each reaches the forwarding step and gets its typed 503 for the refused
    // backend. That includes a byte outside visible ASCII and a key after a tab or a
    // no-break space, which Python's whitespace split reads as a bearer.
    let tab_key = format!("Bearer\t{TEST_API_KEY}").into_bytes();
    let no_break_key = [b"Bearer\xa0".as_slice(), TEST_API_KEY.as_bytes()].concat();
    for authorization in [
        b"Bearer gobby_invalid".as_slice(),
        b"Bearer gobby_003aUlTJC7tjlCTQj2uNU3MFagCXG9LRKRcwGkBIDlf1Yo7hQ",
        b"Bearer unknown-token",
        b"Bearer ",
        b"Bearer caf\xe9",
        b"Bearer\tunknown-token",
        &tab_key,
        &no_break_key,
    ] {
        let key = String::from_utf8_lossy(authorization);
        let request = Request::builder()
            .uri("/api/mcp/servers")
            .header(
                "authorization",
                HeaderValue::from_bytes(authorization).expect("an authorization value"),
            )
            .body(Body::empty())
            .expect("request");
        let response = front_door
            .handle(request, "127.0.0.1:1234".parse().expect("peer"), false)
            .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE, "{key}");
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(body["status"], "unavailable", "{key}");
        assert_eq!(body["backend"]["state"], "down", "{key}");
    }
    assert!(resolver.calls.lock().expect("calls").is_empty());
    let request = Request::builder()
        .uri("/api/mcp/servers")
        .header("authorization", format!("Bearer {TEST_API_KEY}"))
        .body(Body::empty())
        .expect("request");
    let response = front_door
        .handle(request, "127.0.0.1:1234".parse().expect("peer"), false)
        .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    assert_eq!(
        body.as_ref(),
        br#"{"error":"Authentication required","code":"missing_auth"}"#
    );
    assert_eq!(resolver.calls.lock().expect("calls").len(), 1);
}

fn authenticated_front_door(target: SocketAddr, resolver: Arc<dyn KeyResolver>) -> FrontDoor {
    let routes = BTreeMap::from([("mcp-registry".to_owned(), RouteBackend::Proxy)]);
    authenticated_front_door_with_routes(target, resolver, &routes)
}

fn authenticated_front_door_with_routes(
    target: SocketAddr,
    resolver: Arc<dyn KeyResolver>,
    routes: &BTreeMap<String, RouteBackend>,
) -> FrontDoor {
    let state = FrontDoorState::new(
        target,
        BackendState::Down,
        Arc::new(
            AuthState::new("boot-secret".into(), Some(resolver), Default::default())
                .expect("auth state"),
        ),
    );
    let table = RouteTable::new(FAMILIES, routes, &state);
    FrontDoor::new(state, table)
}

async fn start_authenticated_front_door(backend: SocketAddr, auth: Arc<AuthState>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("front door");
    let addr = listener.local_addr().expect("front door addr");
    tokio::spawn(async move {
        gobby_daemon::serve::serve(
            vec![gobby_daemon::serve::PublicListener {
                listener,
                backend,
                ws_listener: false,
            }],
            &BTreeMap::new(),
            None,
            auth,
            std::future::pending(),
        )
        .await
        .expect("serve");
    });
    addr
}

#[tokio::test]
async fn valid_key_forwards_identity_headers() {
    let (backend, mut seen) = header_backend().await;
    let resolver = Arc::new(FixedResolver {
        calls: Mutex::new(Vec::new()),
        identity: Some(KeyIdentity {
            user_id: "operator-user".into(),
            machine_id: "node-machine".into(),
            key_id: "operator-key".into(),
        }),
    });
    let front_door = authenticated_front_door(backend, resolver.clone());
    let request = Request::builder()
        .uri("/api/mcp/servers")
        .header("authorization", format!("Bearer {TEST_API_KEY}"))
        .header("x-gobby-user-id", "forged-user")
        .header("x-gobby-machine-id", "forged-machine")
        .header("x-gobby-key-id", "forged-key")
        .header("x-gobby-front-door", "forged-secret")
        .body(Body::empty())
        .expect("request");
    let response = front_door
        .handle(request, "127.0.0.1:1234".parse().expect("peer"), false)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let (_, headers) = tokio::time::timeout(TIMEOUT, seen.recv())
        .await
        .expect("backend request")
        .expect("headers");
    assert_eq!(headers["x-gobby-user-id"], "operator-user");
    assert_eq!(headers["x-gobby-machine-id"], "node-machine");
    assert_eq!(headers["x-gobby-key-id"], "operator-key");
    assert_eq!(headers["x-gobby-front-door"], "boot-secret");
    assert_eq!(headers["authorization"], format!("Bearer {TEST_API_KEY}"));
    assert_eq!(
        *resolver.calls.lock().expect("calls"),
        vec![gobby_core::api_key_format::hash(TEST_API_KEY)]
    );

    let (backend, capture) = ws_backend(0, Vec::new()).await;
    let auth = Arc::new(
        AuthState::new(
            "boot-secret".into(),
            Some(resolver.clone()),
            Default::default(),
        )
        .expect("auth"),
    );
    let address = start_authenticated_front_door(backend, auth).await;
    let mut client = TcpStream::connect(address).await.expect("client");
    let forged = format!(
        "authorization: Bearer {TEST_API_KEY}\r\nx-gobby-user-id: forged\r\nx-gobby-machine-id: forged\r\nx-gobby-key-id: forged\r\nx-gobby-front-door: forged\r\n"
    );
    let (response, _) = tokio::time::timeout(
        TIMEOUT,
        ws_upgrade(&mut client, address, "/__vite_hmr", &forged),
    )
    .await
    .expect("upgrade");
    assert!(response.starts_with("HTTP/1.1 101"), "{response}");
    // Closing the client ends the client leg, which is what the backend's capture waits for.
    drop(client);
    let capture = tokio::time::timeout(TIMEOUT, capture)
        .await
        .expect("capture")
        .expect("backend");
    for line in [
        "x-gobby-user-id: operator-user",
        "x-gobby-machine-id: node-machine",
        "x-gobby-key-id: operator-key",
        "x-gobby-front-door: boot-secret",
    ] {
        assert!(
            head_has(&capture.request_head, line),
            "{line}: {}",
            capture.request_head
        );
    }
    assert!(!capture.request_head.contains("forged"));
    assert_eq!(resolver.calls.lock().expect("calls").len(), 2);

    let auth = Arc::new(
        AuthState::new(
            "boot-secret".into(),
            Some(resolver.clone()),
            Default::default(),
        )
        .expect("auth"),
    );
    let address = start_authenticated_front_door(refused_addr().await, auth).await;
    // A bearer that does not parse as an API key resolves nothing and earns no front-door
    // refusal: the upgrade is answered as one with no Authorization at all.
    let mut status_lines = Vec::new();
    for authorization in [
        String::new(),
        "authorization: Bearer unknown\r\n".to_owned(),
        "authorization: Bearer gobby_bad-checksum\r\n".to_owned(),
    ] {
        let mut client = TcpStream::connect(address).await.expect("client");
        let (response, _) = tokio::time::timeout(
            TIMEOUT,
            ws_upgrade(&mut client, address, "/ws", &authorization),
        )
        .await
        .expect("upgrade answer");
        status_lines.push(response.lines().next().unwrap_or_default().to_owned());
    }
    assert!(
        !status_lines[0].starts_with("HTTP/1.1 401"),
        "{status_lines:?}"
    );
    assert_eq!(
        status_lines,
        vec![status_lines[0].clone(); 3],
        "unparsable bearers are answered as no Authorization"
    );
    assert_eq!(resolver.calls.lock().expect("calls").len(), 2);
}

/// The identity headers and the front-door proof, as a client nominates them hop-by-hop
/// across two `Connection` fields in mixed case.
const IDENTITY_NOMINATIONS: [&str; 2] = [
    "X-Gobby-User-Id, keep-alive, x-gobby-MACHINE-id",
    "x-gobby-key-id, X-Gobby-Front-Door",
];

const IDENTITY_AND_PROOF: [&str; 4] = [
    "x-gobby-user-id",
    "x-gobby-machine-id",
    "x-gobby-key-id",
    "x-gobby-front-door",
];

fn nominating_request(authorization: Option<&str>) -> Request<Body> {
    let mut request = Request::builder().uri("/api/mcp/servers");
    if let Some(authorization) = authorization {
        request = request.header("authorization", authorization);
    }
    for name in IDENTITY_AND_PROOF {
        request = request.header(name, "forged");
    }
    for nomination in IDENTITY_NOMINATIONS {
        request = request.header("connection", nomination);
    }
    request.body(Body::empty()).expect("request")
}

#[tokio::test]
async fn native_registry_refuses_when_key_resolver_is_unavailable() {
    let (backend, mut seen) = header_backend().await;
    let door =
        authenticated_front_door_with_routes(backend, Arc::new(FailedResolver), &BTreeMap::new());
    let request = Request::get("/api/mcp/servers")
        .header("authorization", format!("Bearer {TEST_API_KEY}"))
        .body(Body::empty())
        .expect("request");
    let response = door
        .handle(request, "127.0.0.1:1234".parse().expect("peer"), false)
        .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        response_json(response).await["code"],
        "key_resolver_unavailable"
    );
    assert!(matches!(
        seen.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn native_registry_refuses_a_revoked_key() {
    let (backend, mut seen) = header_backend().await;
    let resolver = Arc::new(FixedResolver {
        calls: Mutex::new(Vec::new()),
        identity: None,
    });
    let door = authenticated_front_door_with_routes(backend, resolver.clone(), &BTreeMap::new());
    let request = Request::get("/api/mcp/servers")
        .header("authorization", format!("Bearer {TEST_API_KEY}"))
        .body(Body::empty())
        .expect("request");
    let response = door
        .handle(request, "127.0.0.1:1234".parse().expect("peer"), false)
        .await;
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(response_json(response).await["code"], "missing_auth");
    assert_eq!(resolver.calls.lock().expect("calls").len(), 1);
    assert!(matches!(
        seen.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn native_registry_treats_forged_identity_as_anonymous() {
    let (backend, mut seen) = header_backend().await;
    let resolver = synthetic_resolver();
    let door = authenticated_front_door_with_routes(backend, resolver.clone(), &BTreeMap::new());
    let peer = "127.0.0.1:1234".parse().expect("peer");
    let request = Request::get("/api/mcp/servers")
        .body(Body::empty())
        .expect("request");
    let anonymous = door.handle(request, peer, false).await;
    let forged = door.handle(nominating_request(None), peer, false).await;
    assert_eq!(anonymous.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(forged.status(), anonymous.status());
    assert_eq!(response_json(forged).await, response_json(anonymous).await);
    assert!(resolver.calls.lock().expect("calls").is_empty());
    assert!(matches!(
        seen.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn connection_nominated_identity_and_proof_survive_to_the_backend() {
    let (backend, mut seen) = header_backend().await;
    let resolver = Arc::new(FixedResolver {
        calls: Mutex::new(Vec::new()),
        identity: Some(KeyIdentity {
            user_id: "operator-user".into(),
            machine_id: "node-machine".into(),
            key_id: "operator-key".into(),
        }),
    });
    let front_door = authenticated_front_door(backend, resolver.clone());
    let peer: SocketAddr = "127.0.0.1:1234".parse().expect("peer");

    // Proxy path, authenticated: what authentication wrote reaches the backend.
    let bearer = format!("Bearer {TEST_API_KEY}");
    let response = front_door
        .handle(nominating_request(Some(&bearer)), peer, false)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let (_, headers) = tokio::time::timeout(TIMEOUT, seen.recv())
        .await
        .expect("backend request")
        .expect("headers");
    let forwarded: Vec<Option<&str>> = IDENTITY_AND_PROOF
        .iter()
        .map(|name| headers.get(*name).and_then(|value| value.to_str().ok()))
        .collect();
    assert_eq!(
        forwarded,
        [
            Some("operator-user"),
            Some("node-machine"),
            Some("operator-key"),
            Some("boot-secret"),
        ]
    );

    // Proxy path, anonymous: the client's own values are still stripped at entry.
    let response = front_door
        .handle(nominating_request(None), peer, false)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let (_, headers) = tokio::time::timeout(TIMEOUT, seen.recv())
        .await
        .expect("anonymous backend request")
        .expect("headers");
    let survivors: Vec<&str> = IDENTITY_AND_PROOF
        .into_iter()
        .filter(|name| headers.contains_key(*name))
        .collect();
    assert_eq!(survivors, Vec::<&str>::new());

    // Splice path: the forwarded head carries the authenticated values and no
    // `Connection` token names them, so no downstream hop can drop them.
    let (backend, capture) = ws_backend(0, Vec::new()).await;
    let auth = Arc::new(
        AuthState::new("boot-secret".into(), Some(resolver), Default::default()).expect("auth"),
    );
    let address = start_authenticated_front_door(backend, auth).await;
    let mut client = TcpStream::connect(address).await.expect("client");
    let mut extra = format!("authorization: Bearer {TEST_API_KEY}\r\n");
    for name in IDENTITY_AND_PROOF {
        extra.push_str(&format!("{name}: forged\r\n"));
    }
    for nomination in IDENTITY_NOMINATIONS {
        extra.push_str(&format!("connection: {nomination}\r\n"));
    }
    let (response, _) = tokio::time::timeout(
        TIMEOUT,
        ws_upgrade(&mut client, address, "/__vite_hmr", &extra),
    )
    .await
    .expect("upgrade");
    assert!(response.starts_with("HTTP/1.1 101"), "{response}");
    // Closing the client ends the client leg, which is what the backend's capture waits for.
    drop(client);
    let capture = tokio::time::timeout(TIMEOUT, capture)
        .await
        .expect("capture")
        .expect("backend");
    let head = capture.request_head.to_ascii_lowercase();
    for line in [
        "x-gobby-user-id: operator-user",
        "x-gobby-machine-id: node-machine",
        "x-gobby-key-id: operator-key",
        "x-gobby-front-door: boot-secret",
    ] {
        assert!(head_has(&head, line), "{line}: {head}");
    }
    assert!(!head.contains("forged"), "{head}");
    let nominated: Vec<&str> = head
        .lines()
        .filter_map(|line| line.strip_prefix("connection:"))
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|token| IDENTITY_AND_PROOF.contains(token))
        .collect();
    assert_eq!(nominated, Vec::<&str>::new(), "{head}");
}

struct ChannelBody(mpsc::Receiver<Bytes>);

impl hyper::body::Body for ChannelBody {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        self.0
            .poll_recv(cx)
            .map(|chunk| chunk.map(|bytes| Ok(Frame::data(bytes))))
    }
}

struct SeenRequest {
    method: String,
    path_and_query: String,
    headers: hyper::HeaderMap,
    body: Bytes,
}

async fn send(
    front_door: std::net::SocketAddr,
    request: Request<Full<Bytes>>,
) -> Response<Incoming> {
    let stream = TcpStream::connect(front_door)
        .await
        .expect("connect front door");
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .expect("client handshake");
    tokio::spawn(connection);
    sender.send_request(request).await.expect("send request")
}

#[tokio::test]
async fn http_passthrough_preserves_headers_and_body() {
    // The backend streams its body in two chunks and holds the second until the client
    // has read the first, so a buffering proxy would stall and time out.
    let (seen_tx, seen_rx) = oneshot::channel::<SeenRequest>();
    let (chunk_tx, chunk_rx) = mpsc::channel::<Bytes>(1);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind backend");
    let backend = listener.local_addr().expect("backend addr");
    let slot = Arc::new(Mutex::new(Some((seen_tx, chunk_rx))));
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let service = service_fn(move |request: Request<Incoming>| {
            let (seen_tx, chunk_rx) = slot.lock().expect("slot").take().expect("single request");
            async move {
                let (parts, body) = request.into_parts();
                let body = body.collect().await.expect("request body").to_bytes();
                let _ = seen_tx.send(SeenRequest {
                    method: parts.method.to_string(),
                    path_and_query: parts.uri.to_string(),
                    headers: parts.headers,
                    body,
                });
                let body = ChannelBody(chunk_rx);
                Ok::<_, Infallible>(
                    Response::builder()
                        .status(StatusCode::MULTI_STATUS)
                        .header("x-backend", "python")
                        .header("set-cookie", "a=1")
                        .header("keep-alive", "timeout=5")
                        .body(body)
                        .expect("response"),
                )
            }
        });
        let _ = server_http1::Builder::new()
            .serve_connection(TokioIo::new(stream), service)
            .await;
    });
    let front_door = start_front_door(backend).await;

    let request = Request::post("/api/sessions/list?limit=5&q=a%20b")
        .header("host", "localhost:60887")
        .header("x-custom", "kept")
        .header("authorization", "Bearer gobby-agent-v1.passthrough")
        .header("connection", "keep-alive, x-hop")
        .header("x-hop", "dropped")
        .body(Full::new(Bytes::from_static(b"{\"payload\":true}")))
        .expect("request");
    let response = tokio::time::timeout(TIMEOUT, send(front_door, request))
        .await
        .expect("response timed out");

    let seen = seen_rx.await.expect("backend saw the request");
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.path_and_query, "/api/sessions/list?limit=5&q=a%20b");
    assert_eq!(seen.headers["host"], "localhost:60887");
    assert_eq!(seen.headers["x-custom"], "kept");
    assert_eq!(
        seen.headers["authorization"],
        "Bearer gobby-agent-v1.passthrough"
    );
    assert!(!seen.headers.contains_key("x-hop"));
    assert_eq!(seen.body, Bytes::from_static(b"{\"payload\":true}"));

    assert_eq!(response.status(), StatusCode::MULTI_STATUS);
    assert_eq!(response.headers()["x-backend"], "python");
    assert_eq!(response.headers()["set-cookie"], "a=1");
    assert!(!response.headers().contains_key("keep-alive"));

    let mut body = response.into_body();
    chunk_tx
        .send(Bytes::from_static(b"first "))
        .await
        .expect("chunk 1");
    let first = tokio::time::timeout(TIMEOUT, body.frame())
        .await
        .expect("first chunk was not streamed")
        .expect("frame")
        .expect("frame ok")
        .into_data()
        .expect("data frame");
    assert_eq!(first, Bytes::from_static(b"first "));
    chunk_tx
        .send(Bytes::from_static(b"second"))
        .await
        .expect("chunk 2");
    drop(chunk_tx);
    let rest = tokio::time::timeout(TIMEOUT, body.collect())
        .await
        .expect("rest of body timed out")
        .expect("rest of body")
        .to_bytes();
    assert_eq!(rest, Bytes::from_static(b"second"));
}

#[tokio::test]
async fn ws_splice_preserves_deflate_and_close() {
    const TEXT_COMPRESSED: u8 = 0xC1; // FIN + RSV1 (permessage-deflate) + text
    const PING: u8 = 0x89;
    const PONG: u8 = 0x8A;
    const CLOSE: u8 = 0x88;
    let deflated = [0xf2, 0x48, 0xcd, 0xc9, 0xc9, 0x07, 0x00];
    let close_payload = [&4001_u16.to_be_bytes()[..], b"bye"].concat();

    let client_frames = [
        frame(TEXT_COMPRESSED, &deflated, true),
        frame(PING, b"p", true),
        frame(CLOSE, &close_payload, true),
    ]
    .concat();
    let backend_frames = [
        frame(TEXT_COMPRESSED, &deflated, false),
        frame(PONG, b"p", false),
        frame(CLOSE, &close_payload, false),
    ]
    .concat();

    let (backend, captured) = ws_backend(client_frames.len(), backend_frames.clone()).await;
    let front_door = start_front_door(backend).await;
    let (mut stream, head, mut received) = ws_client(front_door, "/__vite_hmr").await;

    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    assert!(
        head_has(&head, "sec-websocket-extensions: permessage-deflate"),
        "{head}"
    );
    stream.write_all(&client_frames).await.expect("send frames");
    tokio::time::timeout(
        TIMEOUT,
        read_exact_into(&mut stream, &mut received, backend_frames.len()),
    )
    .await
    .expect("backend frames timed out");
    // Closing the client ends the client leg, which is what the backend's capture waits for.
    drop(stream);
    let capture = tokio::time::timeout(TIMEOUT, captured)
        .await
        .expect("capture timed out")
        .expect("capture");

    assert!(
        head_has(
            &capture.request_head,
            "sec-websocket-extensions: permessage-deflate"
        ),
        "{}",
        capture.request_head
    );
    assert!(head_has(&capture.request_head, "upgrade: websocket"));
    assert_eq!(capture.received, client_frames);
    assert_eq!(received, backend_frames);
}

#[tokio::test]
async fn refused_backend_returns_typed_503() {
    let backend = refused_addr().await;
    let front_door = start_front_door(backend).await;

    let request = Request::get("/api/sessions")
        .header("host", "localhost")
        .body(Full::new(Bytes::new()))
        .expect("request");
    let response = tokio::time::timeout(TIMEOUT, send(front_door, request))
        .await
        .expect("response timed out");

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()["retry-after"], "1");
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&body).expect("json body");
    assert_eq!(
        body,
        serde_json::json!({
            "status": "unavailable",
            "backend": {"state": "down", "target": backend.to_string()},
        })
    );
}

#[cfg(unix)]
#[tokio::test]
async fn unavailable_native_backend_reports_supervisor_state() {
    use gobby_core::bootstrap::RunMode;
    use gobby_daemon::{lifecycle::backend::BackendStatus, state::RuntimeState};

    let backend = refused_addr().await;
    for (status, expected) in [
        (BackendStatus::Standby, "down"),
        (
            BackendStatus::Backoff {
                delay: Duration::from_secs(1),
            },
            "down",
        ),
        (BackendStatus::Starting { pid: 42 }, "starting"),
    ] {
        let (_status, receiver) = tokio::sync::watch::channel(status);
        let mut state = FrontDoorState::new(
            backend,
            BackendState::Down,
            Arc::new(AuthState::new("boot-secret".into(), None, Default::default()).unwrap()),
        );
        state.runtime = Some(Arc::new(RuntimeState {
            mode: RunMode::Node,
            lease: None,
            lease_state: None,
            backend: receiver,
            backend_wait: tokio::sync::watch::channel(None).1,
            write_token: Default::default(),
            terminal_route: Default::default(),
        }));
        let table = RouteTable::new(FAMILIES, &BTreeMap::new(), &state);
        let door = FrontDoor::new(state, table);
        let response = door
            .handle(
                Request::get("/api/auth/status")
                    .body(Body::empty())
                    .unwrap(),
                "127.0.0.1:1234".parse().unwrap(),
                false,
            )
            .await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = response_json(response).await;
        assert_eq!(body["backend"]["state"], expected);
    }
}

/// Read one chunked HTTP/1.1 message, head through the trailer section.
/// A keep-alive backend that, like uvicorn at its keep-alive expiry, closes a
/// connection without answering when a request arrives after `idle_limit` idle.
async fn expiring_keep_alive_backend(idle_limit: Duration) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind backend");
    let addr = listener.local_addr().expect("backend addr");
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.expect("accept");
            tokio::spawn(async move {
                let mut answered: Option<tokio::time::Instant> = None;
                let mut buffer = Vec::new();
                loop {
                    while !buffer.windows(4).any(|window| window == b"\r\n\r\n") {
                        let mut chunk = [0_u8; 1024];
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
                        }
                    }
                    buffer.clear();
                    if answered.is_some_and(|at| at.elapsed() >= idle_limit) {
                        return;
                    }
                    let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
                    if stream.write_all(reply).await.is_err() {
                        return;
                    }
                    answered = Some(tokio::time::Instant::now());
                }
            });
        }
    });
    addr
}

#[tokio::test]
async fn backend_keep_alive_expiry_does_not_surface_502() {
    // Outlasts the front door's pooled-connection idle timeout.
    let idle_gap = Duration::from_millis(2500);
    let backend = expiring_keep_alive_backend(idle_gap).await;
    let front_door = start_front_door(backend).await;

    for attempt in 0..2 {
        if attempt > 0 {
            // Let the pool reclaim the first connection, then idle it on the paused
            // clock that both the pool timer and the backend read.
            tokio::task::yield_now().await;
            tokio::time::pause();
            tokio::time::advance(idle_gap).await;
            tokio::time::resume();
        }
        // A proxied path: the hooks family serves its prefix natively by default.
        let request = Request::get("/api/sessions")
            .header("host", "localhost")
            .body(Full::new(Bytes::new()))
            .expect("request");
        let response = tokio::time::timeout(TIMEOUT, send(front_door, request))
            .await
            .expect("response timed out");
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        assert_eq!(status, StatusCode::OK, "attempt {attempt}: {body:?}");
        assert_eq!(body, "ok", "attempt {attempt}");
    }
}

async fn read_chunked_message(stream: &mut TcpStream) -> String {
    let mut buffer = Vec::new();
    loop {
        let text = String::from_utf8_lossy(&buffer);
        if let Some(last_chunk) = text.find("\r\n0\r\n")
            && text[last_chunk + 3..].contains("\r\n\r\n")
        {
            return text.into_owned();
        }
        let mut chunk = [0_u8; 1024];
        let read = stream.read(&mut chunk).await.expect("read message");
        assert_ne!(read, 0, "closed mid-message: {text}");
        buffer.extend_from_slice(&chunk[..read]);
    }
}

/// The trailer section: everything after the last-chunk line.
fn trailer_section(message: &str) -> String {
    let last_chunk = message.find("\r\n0\r\n").expect("last chunk");
    message[last_chunk + 5..].to_ascii_lowercase()
}

#[tokio::test]
async fn connection_listed_trailers_are_stripped_both_ways() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind backend");
    let backend = listener.local_addr().expect("backend addr");
    let (seen_tx, seen_rx) = oneshot::channel::<String>();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let request = read_chunked_message(&mut stream).await;
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: x-private\r\n\
                  trailer: x-private, x-kept\r\n\r\n5\r\nhello\r\n0\r\n\
                  x-private: secret\r\nx-kept: yes\r\n\r\n",
            )
            .await
            .expect("write response");
        let _ = seen_tx.send(request);
    });
    let front_door = start_front_door(backend).await;

    let mut client = TcpStream::connect(front_door)
        .await
        .expect("connect front door");
    client
        .write_all(
            b"POST /api/upload HTTP/1.1\r\nhost: localhost\r\ntransfer-encoding: chunked\r\n\
              connection: x-private\r\nte: trailers\r\ntrailer: x-private, x-kept\r\n\r\n\
              5\r\nhello\r\n0\r\nx-private: secret\r\nx-kept: yes\r\n\r\n",
        )
        .await
        .expect("write request");
    let response = tokio::time::timeout(TIMEOUT, read_chunked_message(&mut client))
        .await
        .expect("response timed out");
    let request = tokio::time::timeout(TIMEOUT, seen_rx)
        .await
        .expect("backend capture timed out")
        .expect("backend capture");

    let request_trailers = trailer_section(&request);
    assert!(request_trailers.contains("x-kept: yes"), "{request}");
    assert!(!request_trailers.contains("x-private"), "{request}");
    let response_trailers = trailer_section(&response);
    assert!(response_trailers.contains("x-kept: yes"), "{response}");
    assert!(!response_trailers.contains("x-private"), "{response}");
}

#[tokio::test]
async fn refused_upgrade_strips_connection_listed_fields() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind backend");
    let backend = listener.local_addr().expect("backend addr");
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut head = Vec::new();
        while !head.windows(4).any(|window| window == b"\r\n\r\n") {
            let mut chunk = [0_u8; 1024];
            let read = stream.read(&mut chunk).await.expect("read upgrade");
            assert_ne!(read, 0, "closed before the end of the upgrade head");
            head.extend_from_slice(&chunk[..read]);
        }
        stream
            .write_all(
                b"HTTP/1.1 403 Forbidden\r\nconnection: x-private\r\nx-private: secret\r\n\
                  x-kept: yes\r\ncontent-length: 0\r\n\r\n",
            )
            .await
            .expect("write refusal");
    });
    let front_door = start_front_door(backend).await;

    let (_stream, head, _) = tokio::time::timeout(TIMEOUT, ws_client(front_door, "/__vite_hmr"))
        .await
        .expect("refusal timed out");

    assert!(head.starts_with("HTTP/1.1 403"), "{head}");
    assert!(head_has(&head, "x-kept: yes"), "{head}");
    assert!(!head.to_ascii_lowercase().contains("x-private"), "{head}");
}

/// A `gdaemon serve` child and its home, killed on drop so a failed assertion
/// leaks no process.
#[cfg(unix)]
struct ServeChild {
    process: std::process::Child,
    _home: tempfile::TempDir,
}

#[cfg(unix)]
impl Drop for ServeChild {
    fn drop(&mut self) {
        stop_native_fixture(&mut self.process);
    }
}

#[cfg(unix)]
fn stop_native_fixture(process: &mut std::process::Child) {
    if !matches!(process.try_wait(), Ok(Some(_))) {
        // SAFETY: this is the owned, unreaped fixture process.
        unsafe { libc::kill(process.id() as i32, libc::SIGTERM) };
        // Native backend settlement preserves its 17-second process-group grace.
        if wait_for_exit(process, Duration::from_secs(30)).is_none() {
            let _ = process.kill();
        }
    }
    let _ = process.wait();
}

/// Spawn `gdaemon serve` on a fresh public pair with the pipe's read end as stdin,
/// and wait until both ports accept.
#[cfg(unix)]
fn spawn_serve(parent_fd: Option<&str>, reader: std::io::PipeReader) -> (ServeChild, [u16; 2]) {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let mut ports = Vec::new();
    while ports.len() < 2 {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
        let port = probe.local_addr().expect("probe addr").port();
        // Leave room for the +100 backend pair gdaemon derives.
        if port <= 65435 && !ports.contains(&port) {
            ports.push(port);
        }
    }
    let ports = [ports[0], ports[1]];
    let home = tempfile::tempdir().expect("tempdir");
    gobby_core::durable_file::durable_replace(
        &home.path().join("bootstrap.yaml"),
        format!(
            "datastore_mode: remote\nhub_daemon_url: http://127.0.0.1:1\napi_key: {TEST_API_KEY}\nbind_host: 127.0.0.1\ndaemon_port: {}\nwebsocket_port: {}\n",
            ports[0], ports[1]
        )
        .as_bytes(),
        0o600,
    )
    .expect("write bootstrap");
    let mut command = isolated_command(Path::new(env!("CARGO_BIN_EXE_gdaemon")), home.path());
    command
        .arg("serve")
        .env("GOBBY_BACKEND_COMMAND", r#"["/bin/sleep","600"]"#)
        .stdin(Stdio::from(reader));
    if let Some(fd) = parent_fd {
        command.env("GOBBY_PARENT_FD", fd);
    }
    let mut child = ServeChild {
        process: command.spawn().expect("spawn gdaemon serve"),
        _home: home,
    };
    let deadline = Instant::now() + TIMEOUT;
    while !ports
        .iter()
        .all(|port| std::net::TcpStream::connect(("127.0.0.1", *port)).is_ok())
    {
        assert!(
            child.process.try_wait().expect("poll serve").is_none(),
            "serve exited before binding"
        );
        assert!(Instant::now() < deadline, "serve did not bind {ports:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
    (child, ports)
}

/// The child's exit status if it exits within `within`; `None` if it is still running.
#[cfg(unix)]
fn wait_for_exit(
    process: &mut std::process::Child,
    within: Duration,
) -> Option<std::process::ExitStatus> {
    let deadline = std::time::Instant::now() + within;
    loop {
        if let Some(status) = process.try_wait().expect("poll serve") {
            return Some(status);
        }
        if std::time::Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A daemon started from an agent's pane hands none of that pane's identity, and not its agent
/// token, to the worker it starts.
#[cfg(unix)]
#[test]
fn serve_drops_the_pane_identity_it_inherits() {
    const INHERITED: [&str; 8] = [
        "GOBBY_TERMINAL_ID",
        "GOBBY_NODE_ID",
        "GOBBY_NODE_REF",
        "GOBBY_WORKSPACE_ID",
        "GOBBY_TAB_ID",
        "GOBBY_PANE_ID",
        "GOBBY_PANE_REF",
        "GOBBY_AGENT_API_TOKEN",
    ];
    let Some(run) = crate::fixture_database::ready_database() else {
        return;
    };
    // The run has no Qdrant or FalkorDB, so the stored `test_mode` skips the readiness gate that
    // the Rust runner passes before it starts the worker.
    gobby_core::postgres::connect_readwrite_without_grant(run.url())
        .expect("connect to the run database")
        .execute(
            "INSERT INTO config_store (key, value) VALUES ('test_mode', 'true') \
             ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
            &[],
        )
        .expect("store test_mode");
    let root = FixtureRoot::new(run.url());
    let mut command = fixture_command(Path::new(env!("CARGO_BIN_EXE_gdaemon")), root.path());
    command
        .arg("serve")
        .env(
            "GOBBY_BACKEND_COMMAND",
            r#"["/bin/sh","-c","env > \"$GOBBY_HOME/env.tmp\" && mv \"$GOBBY_HOME/env.tmp\" \"$GOBBY_HOME/env\"; exec /bin/sleep 600"]"#,
        )
        .env("GOBBY_SCRUB_CONTROL", "kept")
        .envs(INHERITED.map(|name| (name, "inherited")))
        .stdin(std::process::Stdio::null());
    let mut serve = command.spawn().expect("spawn gdaemon serve");
    let dump = root.path().join("env");
    let deadline = std::time::Instant::now() + TIMEOUT;
    while !dump.exists()
        && std::time::Instant::now() < deadline
        && matches!(serve.try_wait(), Ok(None))
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    let environment = std::fs::read_to_string(dump);
    stop_native_fixture(&mut serve);
    let environment = environment.expect("the worker wrote its environment");
    let names: Vec<&str> = environment
        .lines()
        .filter_map(|line| line.split_once('=').map(|(name, _)| name))
        .collect();

    assert!(
        names.contains(&"GOBBY_SCRUB_CONTROL"),
        "the worker inherits the rest of the environment"
    );
    let leaked: Vec<&str> = INHERITED
        .into_iter()
        .filter(|name| names.contains(name))
        .collect();
    assert_eq!(leaked, Vec::<&str>::new());
}

#[cfg(unix)]
#[test]
fn native_owner_survives_parent_eof_and_frees_ports_on_stop() {
    // Without GOBBY_PARENT_FD there is no watch: EOF on the same pipe changes nothing.
    let (reader, writer) = std::io::pipe().expect("pipe");
    let (mut unwatched, ports) = spawn_serve(None, reader);
    drop(writer);
    assert_eq!(
        wait_for_exit(&mut unwatched.process, Duration::from_millis(500)),
        None,
        "serve without GOBBY_PARENT_FD must keep running"
    );
    assert!(std::net::TcpStream::connect(("127.0.0.1", ports[0])).is_ok());
    drop(unwatched);

    // The native owner no longer inherits a Python parent's lifecycle.
    let (reader, writer) = std::io::pipe().expect("pipe");
    let (mut watched, ports) = spawn_serve(Some("0"), reader);
    drop(writer);
    assert_eq!(
        wait_for_exit(&mut watched.process, Duration::from_millis(500)),
        None
    );
    // SAFETY: signal only the owned test child, whose PID remains unreaped.
    assert_eq!(
        unsafe { libc::kill(watched.process.id() as i32, libc::SIGTERM) },
        0
    );
    let status = wait_for_exit(&mut watched.process, Duration::from_secs(30))
        .expect("serve ignored SIGTERM after backend settlement budget");
    assert!(status.success(), "serve exited with {status}");
    for port in ports {
        assert!(
            std::net::TcpListener::bind(("127.0.0.1", port)).is_ok(),
            "public port {port} still held after serve exited"
        );
    }
}

// ---- Front-door TLS (plan 4.1) ----

fn get(path: &str) -> Request<Full<Bytes>> {
    Request::get(path)
        .header("host", "localhost")
        .body(Full::new(Bytes::new()))
        .expect("request")
}

/// Send one request on an already-open stream (plaintext or TLS).
async fn send_on<S>(stream: S, request: Request<Full<Bytes>>) -> Response<Incoming>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .expect("client handshake");
    tokio::spawn(connection);
    sender.send_request(request).await.expect("send request")
}

/// A backend answering every request `200 ok` and reporting each request's
/// path and headers.
async fn header_backend() -> (
    SocketAddr,
    mpsc::UnboundedReceiver<(String, hyper::HeaderMap)>,
) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind backend");
    let addr = listener.local_addr().expect("backend addr");
    let (seen_tx, seen_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let seen_tx = seen_tx.clone();
            tokio::spawn(async move {
                let service = service_fn(move |request: Request<Incoming>| {
                    let _ =
                        seen_tx.send((request.uri().path().to_owned(), request.headers().clone()));
                    async {
                        Ok::<_, Infallible>(Response::new(Full::new(Bytes::from_static(b"ok"))))
                    }
                });
                let _ = server_http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    (addr, seen_rx)
}

async fn body_text(response: Response<Incoming>) -> String {
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    String::from_utf8(body.to_vec()).expect("utf8 body")
}

#[tokio::test]
async fn ws_splice_over_self_signed_tls() {
    let cert = self_signed("127.0.0.1", &[]);

    let refused = refused_addr().await;
    let front_door =
        start_tls_front_door(refused, cert.loaded.config.clone(), BTreeMap::new()).await;
    let stream = tls_connect(front_door, &cert.cert_pem)
        .await
        .expect("pinned handshake");
    let response = tokio::time::timeout(TIMEOUT, send_on(stream, get("/api/sessions")))
        .await
        .expect("typed 503 timed out");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: serde_json::Value =
        serde_json::from_str(&body_text(response).await).expect("json body");
    assert_eq!(body["backend"]["target"], refused.to_string());

    let (backend, mut seen) = header_backend().await;
    let front_door =
        start_tls_front_door(backend, cert.loaded.config.clone(), BTreeMap::new()).await;
    let stream = tls_connect(front_door, &cert.cert_pem)
        .await
        .expect("pinned handshake");
    let response = tokio::time::timeout(TIMEOUT, send_on(stream, get("/api/sessions?limit=1")))
        .await
        .expect("passthrough timed out");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_text(response).await, "ok");
    let (path, _) = seen.recv().await.expect("backend saw the request");
    assert_eq!(path, "/api/sessions");

    let close_payload = [&1000_u16.to_be_bytes()[..], b"done"].concat();
    let client_frames = [frame(0x81, b"hi", true), frame(0x88, &close_payload, true)].concat();
    let backend_frames = [
        frame(0x81, b"hi", false),
        frame(0x88, &close_payload, false),
    ]
    .concat();
    let (ws_backend_addr, captured) = ws_backend(client_frames.len(), backend_frames.clone()).await;
    let front_door =
        start_tls_front_door(ws_backend_addr, cert.loaded.config.clone(), BTreeMap::new()).await;
    let mut stream = tls_connect(front_door, &cert.cert_pem)
        .await
        .expect("pinned handshake");
    let (head, mut received) = ws_upgrade(&mut stream, front_door, "/__vite_hmr", "").await;
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    stream.write_all(&client_frames).await.expect("send frames");
    tokio::time::timeout(
        TIMEOUT,
        read_exact_into(&mut stream, &mut received, backend_frames.len()),
    )
    .await
    .expect("backend frames timed out");
    // Closing the client ends the client leg, which is what the backend's capture waits for.
    drop(stream);
    let capture = tokio::time::timeout(TIMEOUT, captured)
        .await
        .expect("capture timed out")
        .expect("capture");
    assert_eq!(capture.received, client_frames);
    assert_eq!(received, backend_frames);
}

#[tokio::test]
async fn pinned_client_rejects_unpinned_cert() {
    let served = self_signed("127.0.0.1", &[]);
    let other = self_signed("127.0.0.1", &[]);
    let front_door = start_tls_front_door(
        refused_addr().await,
        served.loaded.config.clone(),
        BTreeMap::new(),
    )
    .await;

    // The pinned root store holds only `other`, so no system root can vouch
    // for the served certificate.
    let error = tls_connect(front_door, &other.cert_pem)
        .await
        .expect_err("a certificate other than the pinned one must be rejected");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData, "{error}");
    assert!(tls_connect(front_door, &served.cert_pem).await.is_ok());

    for fingerprint in [&served.loaded.fingerprint, &other.loaded.fingerprint] {
        let hex = fingerprint.strip_prefix("sha256:").expect("sha256: prefix");
        assert_eq!(hex.len(), 64, "{fingerprint}");
        assert!(
            hex.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "{fingerprint}"
        );
    }
    assert_ne!(served.loaded.fingerprint, other.loaded.fingerprint);
    assert_eq!(
        tls::fingerprint(&served.cert_pem).expect("fingerprint"),
        served.loaded.fingerprint
    );
}

#[tokio::test]
async fn plaintext_only_from_loopback_peers() {
    for (peer, allowed) in [
        ("127.0.0.1", true),
        ("127.8.9.10", true),
        ("::1", true),
        ("::ffff:127.0.0.1", true),
        ("100.64.0.10", false),
        ("2001:db8::1", false),
        ("::ffff:100.64.0.10", false),
    ] {
        let ip: IpAddr = peer.parse().expect("ip");
        assert_eq!(plaintext_allowed(ip), allowed, "{peer}");
    }

    let cert = self_signed("127.0.0.1", &[]);
    let refused = refused_addr().await;
    // IPv4 and IPv6 loopback peers, then an IPv4 loopback peer reaching a
    // dual-stack `[::]` listener as `::ffff:127.0.0.1`.
    for (bind, dial) in [
        ("127.0.0.1:0", "127.0.0.1"),
        ("[::1]:0", "::1"),
        ("[::]:0", "127.0.0.1"),
    ] {
        let mut bind: SocketAddr = bind.parse().expect("bind addr");
        if bind.ip().is_unspecified() {
            // macOS gives a dual-stack `[::]:0` bind the next port without checking IPv4
            // sockets, so it can pick a port another test process holds as `127.0.0.1:P`
            // or `0.0.0.0:P`, and that listener then takes the IPv4 dial. The IPv4
            // allocator skips every held port, and no allocator hands out a port that a
            // `[::]` listener holds, so take P from it and bind `[::]:P`.
            let reserved = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("reserve an IPv4 loopback port");
            bind.set_port(reserved.local_addr().expect("reserved addr").port());
        }
        if TcpListener::bind(bind).await.is_err() {
            eprintln!("{bind} is unavailable here; skipping that family");
            continue;
        }
        let front_door = start_front_door_on(
            bind,
            refused,
            Some(cert.loaded.config.clone()),
            BTreeMap::new(),
        )
        .await;
        let target = SocketAddr::new(dial.parse().expect("dial ip"), front_door.port());
        let Ok(stream) = TcpStream::connect(target).await else {
            eprintln!("{target} is unreachable from {bind}; skipping");
            continue;
        };
        let response = tokio::time::timeout(TIMEOUT, send_on(stream, get("/api/sessions")))
            .await
            .expect("loopback plaintext timed out");
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "{target}"
        );
        if dial == "::1" || bind.ip().is_unspecified() {
            continue; // The certificate's 127.0.0.1 SAN covers the IPv4 TLS case below.
        }
        let stream = tls_connect(target, &cert.cert_pem)
            .await
            .expect("TLS on the same port");
        let response = tokio::time::timeout(TIMEOUT, send_on(stream, get("/api/sessions")))
            .await
            .expect("loopback TLS timed out");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    let Some(ip) = local_non_loopback_ipv4() else {
        eprintln!("no non-loopback IPv4 address; the live non-loopback refusal is skipped");
        return;
    };
    let public_cert = self_signed(&ip.to_string(), &[]);
    let front_door = start_front_door_on(
        SocketAddr::new(ip, 0),
        refused,
        Some(public_cert.loaded.config.clone()),
        BTreeMap::new(),
    )
    .await;
    let mut stream = TcpStream::connect(front_door)
        .await
        .expect("connect from a non-loopback address");
    stream
        .write_all(b"GET /api/sessions HTTP/1.1\r\nhost: localhost\r\n\r\n")
        .await
        .expect("write plaintext request");
    let mut buffer = [0_u8; 64];
    let read = tokio::time::timeout(TIMEOUT, stream.read(&mut buffer))
        .await
        .expect("non-loopback plaintext connection was left open");
    assert!(
        matches!(read, Ok(0) | Err(_)),
        "a non-loopback plaintext peer was served"
    );
    let stream = tls_connect(front_door, &public_cert.cert_pem)
        .await
        .expect("TLS from a non-loopback peer");
    let response = tokio::time::timeout(TIMEOUT, send_on(stream, get("/api/sessions")))
        .await
        .expect("non-loopback TLS timed out");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn concrete_bind_adds_loopback_listener() {
    for (bound, expected) in [
        ("0.0.0.0:60887", None),
        ("[::]:60887", None),
        ("127.0.0.1:60887", None),
        ("[::1]:60887", None),
        ("100.64.0.10:60887", Some("127.0.0.1:60887")),
        ("[2001:db8::1]:60887", Some("[::1]:60887")),
    ] {
        let expected: Option<SocketAddr> = expected.map(|addr| addr.parse().expect("addr"));
        assert_eq!(
            companion_addr(bound.parse().expect("addr")),
            expected,
            "{bound}"
        );
    }

    let wildcard = bind("0.0.0.0", 0, TlsMode::SelfSigned, 1, false)
        .await
        .expect("wildcard bind");
    assert_eq!(wildcard.len(), 1, "a wildcard bind gets no companion");
    let port = wildcard[0].listener.local_addr().expect("addr").port();
    TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("a wildcard listener accepts loopback");
    let loopback = bind("127.0.0.1", 0, TlsMode::Off, 1, false)
        .await
        .expect("loopback bind");
    assert_eq!(loopback.len(), 1, "a loopback bind gets no companion");

    let Some(ip) = local_non_loopback_ipv4() else {
        eprintln!("no non-loopback IPv4 address; the live companion check is skipped");
        return;
    };
    let listeners = bind(&ip.to_string(), 0, TlsMode::SelfSigned, 1, false)
        .await
        .expect("concrete bind");
    assert_eq!(listeners.len(), 2, "a concrete bind adds a companion");
    let primary = listeners[0].listener.local_addr().expect("primary addr");
    let companion = listeners[1].listener.local_addr().expect("companion addr");
    assert_eq!(primary.ip(), ip);
    assert_eq!(
        companion,
        SocketAddr::from(([127, 0, 0, 1], primary.port()))
    );
    TcpStream::connect(companion)
        .await
        .expect("the companion accepts loopback");
}

fn forged(path: &str) -> Request<Full<Bytes>> {
    Request::get(path)
        .header("host", "localhost")
        .header("forwarded", "for=6.6.6.6;proto=https")
        .header("x-forwarded-for", "6.6.6.6")
        .header("x-real-ip", "6.6.6.6")
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", "evil.example")
        // Nominating the observed fields as hop-by-hop, across duplicate
        // fields and mixed case, must not let them be stripped downstream.
        .header("connection", "X-Forwarded-For, keep-alive")
        .header("connection", "x-FORWARDED-proto")
        .body(Full::new(Bytes::new()))
        .expect("request")
}

fn assert_observed(headers: &hyper::HeaderMap, proto: &str) {
    assert_eq!(
        headers
            .get_all("x-forwarded-for")
            .iter()
            .collect::<Vec<_>>(),
        ["127.0.0.1"]
    );
    assert_eq!(headers["x-forwarded-proto"], proto);
    for name in ["forwarded", "x-real-ip", "x-forwarded-host"] {
        assert!(!headers.contains_key(name), "{name} reached the backend");
    }
}

#[tokio::test]
async fn forwarding_headers_carry_only_observed_peer() {
    let loopback: SocketAddr = "127.0.0.1:0".parse().expect("addr");

    // Proxy path, plaintext.
    let (backend, mut seen) = header_backend().await;
    let front_door = start_front_door_on(loopback, backend, None, BTreeMap::new()).await;
    let stream = TcpStream::connect(front_door).await.expect("connect");
    tokio::time::timeout(TIMEOUT, send_on(stream, forged("/api/sessions")))
        .await
        .expect("proxy timed out");
    let (_, headers) = seen.recv().await.expect("backend saw the request");
    assert_observed(&headers, "http");

    // Proxy path over TLS.
    let cert = self_signed("127.0.0.1", &[]);
    let front_door =
        start_tls_front_door(backend, cert.loaded.config.clone(), BTreeMap::new()).await;
    let stream = tls_connect(front_door, &cert.cert_pem)
        .await
        .expect("pinned handshake");
    tokio::time::timeout(TIMEOUT, send_on(stream, forged("/api/sessions")))
        .await
        .expect("TLS proxy timed out");
    let (_, headers) = seen.recv().await.expect("backend saw the TLS request");
    assert_observed(&headers, "https");

    // Native health path.
    let routes = BTreeMap::from([("health".to_owned(), RouteBackend::Native)]);
    let front_door = start_front_door_on(loopback, backend, None, routes).await;
    let stream = TcpStream::connect(front_door).await.expect("connect");
    let response = tokio::time::timeout(TIMEOUT, send_on(stream, forged("/api/health")))
        .await
        .expect("native health timed out");
    assert_eq!(response.headers()["x-gobby-served-by"], "gdaemon");
    let (path, headers) = seen
        .recv()
        .await
        .expect("native health reached the backend");
    assert_eq!(path, "/api/health");
    assert_observed(&headers, "http");

    // WS splice path.
    let (ws_backend_addr, captured) = ws_backend(0, Vec::new()).await;
    let front_door = start_front_door_on(loopback, ws_backend_addr, None, BTreeMap::new()).await;
    let mut stream = TcpStream::connect(front_door).await.expect("connect");
    let (head, _) = ws_upgrade(
        &mut stream,
        front_door,
        "/__vite_hmr",
        "forwarded: for=6.6.6.6\r\nx-forwarded-for: 6.6.6.6\r\nx-real-ip: 6.6.6.6\r\n\
         x-forwarded-proto: https\r\nx-forwarded-host: evil.example\r\n\
         connection: X-Forwarded-For, x-FORWARDED-proto\r\n",
    )
    .await;
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    // Closing the client ends the client leg, which is what the backend's capture waits for.
    drop(stream);
    let capture = tokio::time::timeout(TIMEOUT, captured)
        .await
        .expect("capture timed out")
        .expect("capture");
    let request_head = capture.request_head.to_ascii_lowercase();
    assert!(
        head_has(&request_head, "x-forwarded-for: 127.0.0.1"),
        "{request_head}"
    );
    assert!(
        head_has(&request_head, "x-forwarded-proto: http"),
        "{request_head}"
    );
    assert!(!request_head.contains("6.6.6.6"), "{request_head}");
    assert!(!request_head.contains("evil.example"), "{request_head}");
}

#[tokio::test]
async fn stalled_preauth_connections_expire_without_blocking() {
    let cert = self_signed("127.0.0.1", &[]);
    let front_door = start_tls_front_door(
        refused_addr().await,
        cert.loaded.config.clone(),
        BTreeMap::new(),
    )
    .await;
    let started = Instant::now();
    let mut silent = TcpStream::connect(front_door)
        .await
        .expect("connect silent");
    let mut partial = TcpStream::connect(front_door)
        .await
        .expect("connect partial");
    partial
        .write_all(&[0x16, 0x03, 0x01])
        .await
        .expect("partial ClientHello");

    let stream = TcpStream::connect(front_door)
        .await
        .expect("connect health");
    let response =
        tokio::time::timeout(Duration::from_secs(2), send_on(stream, get("/api/health")))
            .await
            .expect("a stalled peer blocked the listener");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    for (name, stream) in [
        ("zero-byte", &mut silent),
        ("partial ClientHello", &mut partial),
    ] {
        let mut buffer = [0_u8; 16];
        let read = tokio::time::timeout(Duration::from_secs(20), stream.read(&mut buffer))
            .await
            .unwrap_or_else(|_| panic!("the {name} connection was never closed"));
        assert!(
            matches!(read, Ok(0) | Err(_)),
            "the {name} connection received data"
        );
        assert!(
            started.elapsed() >= Duration::from_secs(9),
            "the {name} connection closed before PREAUTH_DEADLINE"
        );
    }
}

#[test]
fn tls_pair_load_or_refuse() {
    let a = self_signed("127.0.0.1", &[]);
    let b = self_signed("127.0.0.1", &[]);
    let a_key = std::fs::read(a.dir.path().join("front_door.key")).expect("key a");
    let b_key = std::fs::read(b.dir.path().join("front_door.key")).expect("key b");
    let files = |dir: &std::path::Path| TlsBootstrap {
        mode: TlsMode::Files,
        ..self_signed_settings(dir, &[])
    };
    let refusal = |settings: &TlsBootstrap| {
        let error = tls::load(settings, "127.0.0.1")
            .err()
            .expect("the pair must be refused");
        format!("{error:#}")
    };

    /// Certificate bytes, key bytes, and the file name the error must name.
    type PairCase<'a> = (Option<&'a [u8]>, Option<&'a [u8]>, &'a str);
    let cases: [PairCase<'_>; 4] = [
        (Some(a.cert_pem.as_slice()), None, "front_door.key"),
        (None, Some(a_key.as_slice()), "front_door.crt"),
        (
            Some(b"not a certificate".as_slice()),
            Some(a_key.as_slice()),
            "front_door.crt",
        ),
        (
            Some(a.cert_pem.as_slice()),
            Some(b_key.as_slice()),
            "front_door.crt",
        ),
    ];
    for (cert, key, named) in cases {
        let dir = tempfile::tempdir().expect("tempdir");
        let cert_path = dir.path().join("front_door.crt");
        let key_path = dir.path().join("front_door.key");
        if let Some(cert) = cert {
            std::fs::write(&cert_path, cert).expect("write cert");
        }
        if let Some(key) = key {
            std::fs::write(&key_path, key).expect("write key");
        }
        let error = refusal(&self_signed_settings(dir.path(), &[]));
        assert!(
            error.contains(&dir.path().join(named).display().to_string()),
            "{error}"
        );
        assert_eq!(std::fs::read(&cert_path).ok().as_deref(), cert, "{error}");
        assert_eq!(std::fs::read(&key_path).ok().as_deref(), key, "{error}");
    }

    let loaded = tls::load(&files(a.dir.path()), "127.0.0.1")
        .expect("operator pair")
        .expect("files mode loads a pair");
    assert_eq!(loaded.fingerprint, a.loaded.fingerprint);

    let mismatched = tempfile::tempdir().expect("tempdir");
    std::fs::write(mismatched.path().join("front_door.crt"), &a.cert_pem).expect("cert");
    std::fs::write(mismatched.path().join("front_door.key"), &b_key).expect("key");
    assert!(refusal(&files(mismatched.path())).contains("does not match"));

    let missing = tempfile::tempdir().expect("tempdir");
    let error = refusal(&files(missing.path()));
    assert!(
        error.contains(&missing.path().join("front_door.crt").display().to_string()),
        "{error}"
    );
    assert!(!missing.path().join("front_door.crt").exists());

    assert!(
        tls::load(&TlsBootstrap::default(), "127.0.0.1")
            .expect("off")
            .is_none()
    );
}

#[test]
fn self_signed_san_policy() {
    let sans = ["hub.example.test".to_owned()];
    assert_eq!(
        tls::self_signed_sans("0.0.0.0", Some("hub-host"), &sans),
        [
            "localhost",
            "hub-host",
            "127.0.0.1",
            "::1",
            "hub.example.test"
        ]
    );
    assert_eq!(
        tls::self_signed_sans("::", None, &[]),
        ["localhost", "127.0.0.1", "::1"]
    );
    assert_eq!(
        tls::self_signed_sans("100.64.0.10", Some("hub-host"), &sans),
        [
            "localhost",
            "hub-host",
            "127.0.0.1",
            "::1",
            "100.64.0.10",
            "hub.example.test"
        ]
    );
    assert_eq!(
        tls::self_signed_sans("[2001:db8::1]", None, &[]),
        ["localhost", "127.0.0.1", "::1", "2001:db8::1"]
    );

    let generated = self_signed("100.64.0.10", &["hub.example.test", "100.64.0.11"]);
    let expected = tls::self_signed_sans(
        "100.64.0.10",
        tls::machine_hostname().as_deref(),
        &["hub.example.test".to_owned(), "100.64.0.11".to_owned()],
    );
    assert!(
        tls::uncovered_names(&generated.cert_pem, &expected)
            .expect("parse")
            .is_empty()
    );
    let extra = ["10.9.8.7".to_owned(), "other.example.test".to_owned()];
    assert_eq!(
        tls::uncovered_names(&generated.cert_pem, &extra).expect("parse"),
        extra
    );
    let wildcard = self_signed("0.0.0.0", &[]);
    assert_eq!(
        tls::uncovered_names(
            &wildcard.cert_pem,
            &["0.0.0.0".to_owned(), "100.64.0.10".to_owned()]
        )
        .expect("parse"),
        ["0.0.0.0", "100.64.0.10"]
    );

    let reloaded = tls::load(
        &self_signed_settings(
            generated.dir.path(),
            &["hub.example.test", "100.64.0.11", "new.example.test"],
        ),
        "100.64.0.10",
    )
    .expect("reuse")
    .expect("pair");
    assert_eq!(reloaded.missing_sans, ["new.example.test"]);
    assert_eq!(reloaded.fingerprint, generated.loaded.fingerprint);

    for san in ["0.0.0.0", "::"] {
        let error = parse_hub_database_bootstrap(&format!(
            "front_door:\n  tls:\n    mode: self-signed\n    sans: ['{san}']\n"
        ))
        .unwrap_err();
        assert!(error.to_string().contains("unspecified address"), "{error}");
    }
}

/// A spawned `gdaemon serve`, killed on drop.
#[cfg(unix)]
struct TlsServe(std::process::Child);

#[cfg(unix)]
impl Drop for TlsServe {
    fn drop(&mut self) {
        stop_native_fixture(&mut self.0);
    }
}

/// Spawn `gdaemon serve` with `home` as `GOBBY_HOME`, stderr captured in
/// `log`, and wait until both public ports accept; returns the captured stderr.
#[cfg(unix)]
fn spawn_tls_serve(home: &std::path::Path, ports: [u16; 2], log: &str) -> (TlsServe, String) {
    use std::process::Stdio;

    let log = home.join(log);
    // TLS transport tests use a node's PID claim, without a hub lease.
    let bootstrap = home.join("bootstrap.yaml");
    let content = std::fs::read_to_string(&bootstrap).expect("read bootstrap");
    std::fs::write(
        &bootstrap,
        format!("datastore_mode: remote\nhub_daemon_url: http://127.0.0.1:1\napi_key: {TEST_API_KEY}\n{content}"),
    )
    .expect("node bootstrap");
    let mut child = TlsServe(
        isolated_command(Path::new(env!("CARGO_BIN_EXE_gdaemon")), home)
            .arg("serve")
            .env("GOBBY_BACKEND_COMMAND", r#"["/bin/sleep","600"]"#)
            .stdin(Stdio::null())
            .stderr(Stdio::from(std::fs::File::create(&log).expect("log file")))
            .spawn()
            .expect("spawn gdaemon serve"),
    );
    let deadline = Instant::now() + TIMEOUT;
    while !ports
        .iter()
        .all(|port| std::net::TcpStream::connect(("127.0.0.1", *port)).is_ok())
    {
        if child.0.try_wait().expect("poll serve").is_some() {
            panic!(
                "serve exited before binding: {}",
                std::fs::read_to_string(&log).unwrap_or_default()
            );
        }
        assert!(Instant::now() < deadline, "serve did not bind {ports:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
    (child, std::fs::read_to_string(&log).expect("read log"))
}

#[cfg(unix)]
fn printed_fingerprint(stderr: &str) -> String {
    stderr
        .lines()
        .find_map(|line| line.strip_prefix("front door certificate "))
        .unwrap_or_else(|| panic!("no fingerprint line in {stderr:?}"))
        .to_owned()
}

#[cfg(unix)]
#[tokio::test]
async fn self_signed_generated_once_and_reused() {
    use std::os::unix::fs::PermissionsExt;

    let mut ports = Vec::new();
    let mut held_backends = Vec::new();
    while ports.len() < 2 {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
        let port = probe.local_addr().expect("probe addr").port();
        if port > 65435
            || gobby_test_support::ports::is_excluded(port)
            || gobby_test_support::ports::is_excluded(port + 100)
            || ports.contains(&port)
            || ports.contains(&(port + 100))
        {
            continue;
        }
        // Keep the derived backend unavailable throughout both daemon launches.
        let backend = tokio::net::TcpSocket::new_v4().expect("backend socket");
        if backend
            .bind(SocketAddr::from(([127, 0, 0, 1], port + 100)))
            .is_err()
        {
            continue;
        }
        held_backends.push(backend);
        ports.push(port);
    }
    let ports = [ports[0], ports[1]];
    let home = tempfile::tempdir().expect("tempdir");
    let cert = home.path().join("tls").join("front_door.crt");
    let key = home.path().join("tls").join("front_door.key");
    let write_bootstrap = |sans: &str| {
        gobby_core::durable_file::durable_replace(
            &home.path().join("bootstrap.yaml"),
            format!(
                "bind_host: 127.0.0.1\ndaemon_port: {}\nwebsocket_port: {}\nfront_door:\n  tls:\n    \
                 mode: self-signed\n    cert: {}\n    key: {}\n    sans: [{sans}]\n",
                ports[0],
                ports[1],
                cert.display(),
                key.display()
            )
            .as_bytes(),
            0o600,
        )
        .expect("write bootstrap");
    };

    write_bootstrap("hub.example.test");
    let (first, stderr) = spawn_tls_serve(home.path(), ports, "first.log");
    let fingerprint = printed_fingerprint(&stderr);
    for path in [&cert, &key] {
        let mode = std::fs::metadata(path)
            .expect("generated file")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{}", path.display());
    }
    let cert_pem = std::fs::read(&cert).expect("read cert");
    assert_eq!(
        fingerprint,
        tls::fingerprint(&cert_pem).expect("fingerprint")
    );
    drop(first);

    write_bootstrap("hub.example.test, new.example.test");
    let (_second, stderr) = spawn_tls_serve(home.path(), ports, "second.log");
    assert_eq!(printed_fingerprint(&stderr), fingerprint);
    assert_eq!(std::fs::read(&cert).expect("reread cert"), cert_pem);
    assert!(
        stderr.contains("front_door.tls.sans entry new.example.test is missing"),
        "{stderr}"
    );

    let stream = tls_connect(SocketAddr::from(([127, 0, 0, 1], ports[0])), &cert_pem)
        .await
        .expect("pinned handshake with the reused pair");
    let response = tokio::time::timeout(TIMEOUT, send_on(stream, get("/api/health")))
        .await
        .expect("pinned request timed out");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[cfg(unix)]
fn write_door(backend: SocketAddr, token: gobby_terminals::write_api::TokenSlot) -> FrontDoor {
    use gobby_core::bootstrap::RunMode;
    use gobby_daemon::{lifecycle::backend::BackendStatus, state::RuntimeState};

    let (_status, receiver) = tokio::sync::watch::channel(BackendStatus::Starting { pid: 42 });
    let mut state = FrontDoorState::new(
        backend,
        BackendState::Down,
        Arc::new(AuthState::new("boot-secret".into(), None, Default::default()).unwrap()),
    );
    state.runtime = Some(Arc::new(RuntimeState {
        mode: RunMode::Standalone,
        lease: None,
        lease_state: None,
        backend: receiver,
        backend_wait: tokio::sync::watch::channel(None).1,
        write_token: token,
        terminal_route: Default::default(),
    }));
    let table = RouteTable::new(FAMILIES, &BTreeMap::new(), &state);
    FrontDoor::new(state, table)
}

/// A token retired while the body is still arriving refuses the request with 401
/// before the route slot is read.
#[cfg(unix)]
#[tokio::test]
async fn terminal_write_route_refuses_a_paused_body_once_its_token_retires() {
    use gobby_terminals::write_api::TokenSlot;

    const LOOPBACK: &str = "127.0.0.1:4000";

    let backend = refused_addr().await;
    let token = TokenSlot::default();
    let _first = token.install("first-token".into());
    let door = Arc::new(write_door(backend, token.clone()));

    // The body yields nothing until the test releases it, after the door has
    // admitted the caller and started reading.
    let (polled_tx, polled_rx) = tokio::sync::oneshot::channel::<()>();
    let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
    let body = Body::from_stream(futures_util::stream::once(async move {
        let _ = polled_tx.send(());
        let _ = go_rx.await;
        Ok::<_, std::io::Error>(bytes::Bytes::from_static(b"{}"))
    }));
    let request = Request::post("/api/internal/terminals/write")
        .header("x-gobby-write-token", "first-token")
        .body(body)
        .expect("request");
    let caller = {
        let door = door.clone();
        tokio::spawn(async move {
            door.handle(request, LOOPBACK.parse().expect("peer"), false)
                .await
        })
    };
    polled_rx.await.expect("the door is reading the body");

    let _second = token.install("second-token".into());
    go_tx.send(()).expect("the body is still waiting");
    let response = caller.await.expect("door task");
    assert_eq!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "a token retired mid-body is refused"
    );
    let text = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let text = String::from_utf8_lossy(&text);
    assert!(text.contains("retired_token"), "{text}");
    assert!(
        !text.contains("first-token") && !text.contains("second-token"),
        "a refusal never echoes a token"
    );
}

/// The terminal write route gates in order: loopback peers, the backend
/// child's current token, the body bound, then the route's services. A refusal
/// never echoes the token it was given.
#[cfg(unix)]
#[tokio::test]
async fn terminal_write_route_requires_loopback_and_the_current_token() {
    use gobby_terminals::write_api::TokenSlot;

    const LOOPBACK: &str = "127.0.0.1:4000";
    const REMOTE: &str = "203.0.113.9:4000";
    // MAX_CONTROL_LINE (2 MiB) plus 64 KiB of envelope.
    const BODY_LIMIT: usize = 2 * 1024 * 1024 + 64 * 1024;

    async fn answer(
        door: &FrontDoor,
        peer: &str,
        token: Option<&str>,
        body: Vec<u8>,
    ) -> (StatusCode, String) {
        let mut builder = Request::post("/api/internal/terminals/write");
        if let Some(token) = token {
            builder = builder.header("x-gobby-write-token", token);
        }
        let request = builder.body(Body::from(body)).expect("request");
        let response = door
            .handle(request, peer.parse().expect("peer"), false)
            .await;
        let status = response.status();
        let text = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        (status, String::from_utf8_lossy(&text).into_owned())
    }

    let backend = refused_addr().await;
    let body = b"{}".to_vec();

    // A child's token is retired once the next child installs its own.
    let token = TokenSlot::default();
    let _retired = token.install("retired-token".into());
    let _current = token.install("current-token".into());
    let door = write_door(backend, token);

    let (status, _) = answer(&door, REMOTE, Some("current-token"), body.clone()).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "non-loopback peers never reach the route"
    );

    let (status, _) = answer(&door, LOOPBACK, None, body.clone()).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "a missing token is refused"
    );
    for presented in ["wrong-token", "retired-token"] {
        let (status, text) = answer(&door, LOOPBACK, Some(presented), body.clone()).await;
        assert_eq!(
            status,
            StatusCode::UNAUTHORIZED,
            "{presented} is not the current token"
        );
        assert!(
            !text.contains("current-token"),
            "a refusal never echoes the token"
        );
    }

    let no_child = write_door(backend, TokenSlot::default());
    let (status, _) = answer(&no_child, LOOPBACK, Some("current-token"), body.clone()).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "no backend child is unavailable"
    );

    let (status, _) = answer(&door, LOOPBACK, Some("current-token"), body.clone()).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "no route services are published"
    );

    let (status, _) = answer(
        &door,
        LOOPBACK,
        Some("current-token"),
        vec![b' '; BODY_LIMIT],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "a body at the bound is admitted"
    );
    let (status, _) = answer(
        &door,
        LOOPBACK,
        Some("current-token"),
        vec![b' '; BODY_LIMIT + 1],
    )
    .await;
    assert_eq!(
        status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "a body over the bound is refused"
    );
}

/// Door A's routes: native health and the native startup-progress row.
const NATIVE_DOOR_ROUTES: [(&str, RouteBackend); 2] = [
    ("health", RouteBackend::Native),
    ("startup_progress", RouteBackend::Native),
];
/// Door B's routes: health in Compare mode, whose native and proxied legs each forward.
const COMPARE_DOOR_ROUTES: [(&str, RouteBackend); 1] = [("health", RouteBackend::Compare)];

/// One request on a path that reaches the backend target, and how many dials it makes when the
/// door forwards.
struct ForwardingCase {
    compare_door: bool,
    path: &'static str,
    upgrade: bool,
    dials: usize,
}

/// Every forwarding path: a row with no entry, native health, the native router's fallback,
/// Compare's two legs, and the upgrade fallback.
const FORWARDING_CASES: [ForwardingCase; 5] = [
    ForwardingCase {
        compare_door: false,
        path: "/api/forwarding-probe",
        upgrade: false,
        dials: 1,
    },
    ForwardingCase {
        compare_door: false,
        path: "/api/health",
        upgrade: false,
        dials: 1,
    },
    ForwardingCase {
        compare_door: false,
        path: "/api/health/unrouted-probe",
        upgrade: false,
        dials: 1,
    },
    ForwardingCase {
        compare_door: true,
        path: "/api/health",
        upgrade: false,
        dials: 2,
    },
    ForwardingCase {
        compare_door: false,
        path: "/api/upgrade-probe",
        upgrade: true,
        dials: 1,
    },
];

/// A door on `target` with `routes` and `client`, whose resolver accepts [`TEST_API_KEY`].
fn forwarding_door(
    target: SocketAddr,
    routes: &[(&str, RouteBackend)],
    client: proxy::ProxyClient,
) -> FrontDoor {
    forwarding_door_with_context(
        target,
        routes,
        client,
        gobby_core::family::FamilyContext::unconfigured(),
    )
}

pub(super) fn forwarding_door_with_context(
    target: SocketAddr,
    routes: &[(&str, RouteBackend)],
    client: proxy::ProxyClient,
    context: gobby_core::family::FamilyContext,
) -> FrontDoor {
    let state = forwarding_state(target, client, context);
    let routes: BTreeMap<String, RouteBackend> = routes
        .iter()
        .map(|(name, backend)| ((*name).to_owned(), *backend))
        .collect();
    let table = RouteTable::new(FAMILIES, &routes, &state);
    FrontDoor::new(state, table)
}

fn forwarding_state(
    target: SocketAddr,
    client: proxy::ProxyClient,
    context: gobby_core::family::FamilyContext,
) -> FrontDoorState {
    let resolver: Arc<dyn KeyResolver> = Arc::new(FixedResolver {
        calls: Mutex::new(Vec::new()),
        identity: Some(KeyIdentity {
            user_id: "operator-user".into(),
            machine_id: "node-machine".into(),
            key_id: "operator-key".into(),
        }),
    });
    let mut state = FrontDoorState::new(
        target,
        BackendState::Down,
        Arc::new(
            AuthState::new("boot-secret".into(), Some(resolver), Default::default())
                .expect("auth state"),
        ),
    );
    state.client = client;
    state.context = Arc::new(context);
    state
}

/// An authenticated GET of `path`, asking to upgrade to WebSocket when `upgrade`.
pub(super) fn forwarding_request(path: &str, upgrade: bool) -> Request<Body> {
    let mut request = Request::get(path).header("authorization", format!("Bearer {TEST_API_KEY}"));
    if upgrade {
        request = request
            .header("upgrade", "websocket")
            .header("connection", "Upgrade")
            .header("sec-websocket-key", "AAAAAAAAAAAAAAAAAAAAAA==")
            .header("sec-websocket-version", "13");
    }
    request.body(Body::empty()).expect("request")
}

/// The status, headers and collected body `door` answers `request` with.
pub(super) async fn door_answer(
    door: &FrontDoor,
    request: Request<Body>,
) -> (StatusCode, hyper::HeaderMap, Bytes) {
    let response = door
        .handle(request, "127.0.0.1:1234".parse().expect("peer"), false)
        .await;
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    (status, headers, body)
}

#[tokio::test]
async fn no_worker_door_dials_nothing_on_any_forwarding_path() {
    let (target, dialed) =
        common::recording_listener("127.0.0.1:0".parse().expect("an ephemeral address")).await;
    let native = forwarding_door(
        target,
        &NATIVE_DOOR_ROUTES,
        proxy::client_for(StartForm::NoWorker),
    );
    let compare = forwarding_door(
        target,
        &COMPARE_DOOR_ROUTES,
        proxy::client_for(StartForm::NoWorker),
    );
    let down = serde_json::json!({
        "status": "unavailable",
        "backend": {"state": "down", "target": target.to_string()},
    });

    for case in FORWARDING_CASES {
        let door = if case.compare_door { &compare } else { &native };
        let (status, headers, body) =
            door_answer(door, forwarding_request(case.path, case.upgrade)).await;
        // A routed health row names an absent backend and keeps the down 503; a path no row
        // claims, and an upgrade, answer Python's 404 (R6 commit 14).
        let (expected_status, expected_body) = if case.path == "/api/health" {
            (StatusCode::SERVICE_UNAVAILABLE, down.clone())
        } else {
            (
                StatusCode::NOT_FOUND,
                serde_json::json!({"detail": "Not Found"}),
            )
        };
        assert_eq!(
            status,
            expected_status,
            "{} (compare door: {}) answers without dialing; it answered {:?}",
            case.path,
            case.compare_door,
            String::from_utf8_lossy(&body)
        );
        let body: serde_json::Value = serde_json::from_slice(&body).expect("a JSON body");
        assert_eq!(body, expected_body, "{}", case.path);
        if !case.compare_door && case.path == "/api/health" {
            assert_eq!(headers["x-gobby-served-by"], "gdaemon");
        }
    }
    let (status, _, body) = door_answer(
        &native,
        forwarding_request("/api/admin/startup-progress", false),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "the native row answers: {:?}",
        String::from_utf8_lossy(&body)
    );

    common::assert_never_dialed(&dialed, Duration::from_millis(200)).await;
}

#[tokio::test]
async fn worker_door_still_forwards_on_every_path() {
    let (target, dialed) =
        common::recording_listener("127.0.0.1:0".parse().expect("an ephemeral address")).await;
    let native = forwarding_door(target, &NATIVE_DOOR_ROUTES, proxy::client());
    let compare = forwarding_door(target, &COMPARE_DOOR_ROUTES, proxy::client());

    let mut expected = 0;
    for case in FORWARDING_CASES {
        let door = if case.compare_door { &compare } else { &native };
        let (status, _, body) =
            door_answer(door, forwarding_request(case.path, case.upgrade)).await;
        expected += case.dials;
        assert_eq!(
            (status, body.as_ref()),
            (StatusCode::OK, b"recorded".as_slice()),
            "{} (compare door: {}) answers the backend target's answer",
            case.path,
            case.compare_door
        );
        assert_eq!(
            dialed.load(std::sync::atomic::Ordering::SeqCst),
            expected,
            "{} (compare door: {}) dialed the target {} time(s)",
            case.path,
            case.compare_door,
            case.dials
        );
    }
}

#[tokio::test]
async fn code_index_search_uses_proxy_default_and_native_opt_in() {
    let (target, _) = common::recording_listener("127.0.0.1:0".parse().expect("loopback")).await;
    let route =
        "/api/code-index/graph/search?project_id=00000000-0000-0000-0000-000000000001&q=symbol";
    let proxy_default = forwarding_door(target, &[], proxy::client());
    let (status, _, body) = door_answer(&proxy_default, forwarding_request(route, false)).await;
    assert_eq!(
        (status, body.as_ref()),
        (StatusCode::OK, b"recorded".as_slice())
    );

    let native = forwarding_door(
        target,
        &[("code_index", RouteBackend::Native)],
        proxy::client(),
    );
    let (status, _, body) = door_answer(&native, forwarding_request(route, false)).await;
    assert_eq!(
        status,
        StatusCode::SERVICE_UNAVAILABLE,
        "native search needs active state"
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).expect("native body"),
        serde_json::json!({"detail":"Code indexer not available"})
    );
    let (status, _, body) = door_answer(
        &native,
        forwarding_request("/api/code-index/unlisted", false),
    )
    .await;
    assert_eq!(
        (status, body.as_ref()),
        (StatusCode::OK, b"recorded".as_slice())
    );
}

struct CodeIndexMutationProbe(Arc<std::sync::atomic::AtomicUsize>);

impl gobby_core::route_family::RouteFamily<FrontDoorState> for CodeIndexMutationProbe {
    fn name(&self) -> &'static str {
        "code_index_mutation_probe"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/code-index"]
    }

    fn router(&self) -> axum::Router<FrontDoorState> {
        let hits = Arc::clone(&self.0);
        axum::Router::new().fallback(move || async move {
            hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            StatusCode::OK
        })
    }
}

#[tokio::test]
async fn code_index_mutations_fail_closed_before_grant_binding() {
    use gobby_core::family::{
        ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel,
    };
    use gobby_daemon::front_door::admission::grant::GrantTable;

    let (target, forwarded) =
        common::recording_listener("127.0.0.1:0".parse().expect("loopback")).await;
    // The production table binds these routes, so an empty one takes its place.
    let mut extensions = Extensions::new();
    extensions.insert(GrantTable::default());
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let context = FamilyContext::new(ContextParts {
        publisher: FamilyContext::unconfigured().publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: Default::default(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    let state = forwarding_state(target, proxy::client(), context);
    let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    // Exercise the real refusal with an otherwise callable native handler on routes
    // no family binds.
    let probe = Box::leak(Box::new(CodeIndexMutationProbe(Arc::clone(&writes))));
    let routes = BTreeMap::from([("code_index_mutation_probe".to_owned(), RouteBackend::Native)]);
    let table = RouteTable::new(&[probe], &routes, &state);
    let native = FrontDoor::new(state, table);
    for uri in [
        "/api/code-index/graph/clear?project_id=00000000-0000-0000-0000-000000000001",
        "/api/code-index/graph/rebuild?project_id=00000000-0000-0000-0000-000000000001",
        "/api/code-index/invalidate",
    ] {
        let mut api_key = forwarding_request(uri, false);
        *api_key.method_mut() = hyper::Method::POST;
        let unauthenticated = Request::post(uri).body(Body::empty()).expect("request");
        for (request, code) in [
            (api_key, "missing_grant"),
            (unauthenticated, "missing_auth"),
        ] {
            let (status, _, body) = door_answer(&native, request).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
            let body: serde_json::Value = serde_json::from_slice(&body).expect("refusal body");
            assert_eq!(body["code"], code, "{uri}");
        }
    }
    assert_eq!(
        writes.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "refusal must bypass the native mutation handler",
    );
    assert_eq!(
        forwarded.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "unadmitted code-index writes must never reach a mutating backend",
    );
}

/// Global prune is served to an API key or the break-glass credential. The front door
/// refuses every other caller itself, and forwards them all while the family is proxied.
#[cfg(unix)]
#[tokio::test]
async fn code_index_prune_requires_operator_admission() {
    let (target, dials) =
        common::recording_listener("127.0.0.1:0".parse().expect("loopback")).await;
    let callers = code_index::Callers::new();
    let native = callers.door(target, code_index::NATIVE, |state| state);
    let proxied = callers.door(target, &[], |state| state);
    let api_key = format!("Bearer {TEST_API_KEY}");
    let served = "503 Code index pruner not available";
    let rows: [code_index::CallerRow<'_>; 5] = [
        ("API key", &[("authorization", &api_key)], served),
        (
            "break-glass",
            &[("x-gobby-break-glass", crate::admission_local::BREAK_GLASS)],
            served,
        ),
        (
            "agent",
            &[("authorization", &callers.agent)],
            "401 route_not_permitted",
        ),
        ("no credential", &[], "401 missing_auth"),
        (
            "bearer scheme alone",
            &[("authorization", "Bearer")],
            "401 missing_auth",
        ),
    ];
    let prune = (&hyper::Method::POST, "/api/code-index/prune");
    let mut answers = code_index::Answers::default();
    for (caller, headers, answer) in rows {
        answers.ask(&native, caller, prune, headers, answer).await;
        let caller = format!("{caller}, proxied");
        answers
            .ask(&proxied, &caller, prune, headers, code_index::FORWARDED)
            .await;
    }
    answers.check(&dials);
}

/// The web client sends a nested file path with plain slashes. An encoded slash is refused
/// under a native entry, where Python decodes it.
#[cfg(unix)]
#[tokio::test]
async fn code_index_file_read_takes_plain_slashes_only() {
    let (target, dials) =
        common::recording_listener("127.0.0.1:0".parse().expect("loopback")).await;
    let callers = code_index::Callers::new();
    let native = callers.door(target, code_index::NATIVE, |state| state);
    let proxied = callers.door(target, &[], |state| state);
    let api_key = format!("Bearer {TEST_API_KEY}");
    let headers = [("authorization", api_key.as_str())];
    let mut answers = code_index::Answers::default();
    for (path, answer) in [
        (
            "/api/code-index/graph/file/src/my%20file%231.rs?project_id=proj-a",
            "503 Code graph not available",
        ),
        (
            "/api/code-index/graph/file/src%2Fmy%20file%231.rs?project_id=proj-a",
            "400 Invalid request path",
        ),
    ] {
        let read = (&hyper::Method::GET, path);
        answers.ask(&native, "native", read, &headers, answer).await;
        answers
            .ask(&proxied, "proxied", read, &headers, code_index::FORWARDED)
            .await;
    }
    answers.check(&dials);
}

/// Each grant route requires its own brokered operation. A request with several faults is
/// refused for the first one in Python's order, and no refusal reaches the backend. An agent
/// presents only its own project's grant, and an operator only its own machine's. Every request
/// is forwarded while the family is proxied.
#[cfg(unix)]
#[tokio::test]
async fn code_index_grant_mutations_keep_refusal_order_and_agent_scope() {
    use code_index::{Answers, Callers, FORWARDED, GRANT_ROUTES, Grants, NATIVE, Presenter};

    let (target, dials) =
        common::recording_listener("127.0.0.1:0".parse().expect("loopback")).await;
    let callers = Callers::new();
    let native = callers.grant_door(target, NATIVE, Grants::Valid, None);
    let unreadable = callers.grant_door(target, NATIVE, Grants::Unreadable, None);
    let proxied = callers.grant_door(target, &[], Grants::Valid, None);
    let project = Some(code_index::PROJECT);
    let served = "503 Code indexer not available";
    let mut answers = Answers::default();
    for route in GRANT_ROUTES {
        let right = route.operation();
        let mut other_kind = right.clone();
        other_kind.name = "other_projection".into();
        for presenter in Presenter::operators()
            .into_iter()
            .chain(Presenter::agents())
        {
            // A grant with every fault, then one fault fewer at each step.
            let mut grant = presenter.grant(route.store, other_kind.clone());
            if presenter.is_agent() {
                grant.principal.project_id = code_index::OTHER_PROJECT.into();
            } else {
                grant.principal.machine_id = "another-machine".into();
            }
            let forged = code_index::signed(&grant);
            grant.deployment.fencing_epoch -= 1;
            let stale = code_index::signed(&grant);
            let nobody = Presenter::nobody();
            let mut rows = vec![
                (&native, &nobody, Some(stale.clone()), "401 missing_auth"),
                (&native, &presenter, None, "401 missing_grant"),
                (
                    &native,
                    &presenter,
                    Some("not a grant".to_owned()),
                    "401 invalid_signature",
                ),
                (&unreadable, &presenter, Some(stale), "409 stale_epoch"),
                (
                    &unreadable,
                    &presenter,
                    Some(forged.clone()),
                    "503 runtime_grant_authority_unavailable",
                ),
                (&native, &presenter, Some(forged), "401 forged_identity"),
            ];
            // An operation that differs in one part is another operation.
            let mut other_method = right.clone();
            other_method.method = "PUT".into();
            let mut other_path = right.clone();
            other_path.path.push_str("/other");
            let other_store = GRANT_ROUTES
                .iter()
                .map(|other| other.store)
                .find(|store| *store != route.store)
                .expect("the routes change two stores");
            for (store, operation, answer) in [
                (route.store, other_kind.clone(), "401 wrong_capability"),
                (route.store, other_method, "401 wrong_capability"),
                (route.store, other_path, "401 wrong_capability"),
                (other_store, right.clone(), "401 wrong_capability"),
                (route.store, right.clone(), served),
            ] {
                let grant = code_index::signed(&presenter.grant(store, operation));
                rows.push((&native, &presenter, Some(grant), answer));
            }
            for (door, presenter, grant, answer) in rows {
                let caller = format!("{}, expecting {answer}", presenter.name);
                let request = || presenter.post(route, project, grant.as_deref());
                answers.send(door, &caller, request(), answer).await;
                answers
                    .send(&proxied, "proxied", request(), FORWARDED)
                    .await;
            }
        }
    }
    answers.check(&dials);
}

/// A caller with no agent bearer names its project. The grant's own project is neither a
/// default nor a limit, and the same holds for break-glass beside an agent bearer, where Python
/// would use the bearer's project.
#[cfg(unix)]
#[tokio::test]
async fn code_index_grant_without_bearer_project_requires_project_id() {
    use code_index::{Answers, Callers, GRANT_ROUTES, Grants, Hub, NATIVE, Presenter};

    let Some(hub) = Hub::open().await else {
        return;
    };
    let (target, dials) =
        common::recording_listener("127.0.0.1:0".parse().expect("loopback")).await;
    let callers = Callers::new();
    let native = callers.grant_door(target, NATIVE, Grants::Valid, Some(&hub));
    let mut answers = Answers::default();
    for route in GRANT_ROUTES {
        for presenter in Presenter::operators() {
            let grant = code_index::signed(&presenter.grant(route.store, route.operation()));
            for project in route.without_project() {
                let request = presenter.post(route, *project, Some(&grant));
                answers
                    .send(
                        &native,
                        presenter.name,
                        request,
                        "400 project_id is required",
                    )
                    .await;
            }
            for project in [code_index::PROJECT, code_index::OTHER_PROJECT] {
                let request = presenter.post(route, Some(project), Some(&grant));
                let answer = route.not_indexed(project);
                answers
                    .send(&native, presenter.name, request, &answer)
                    .await;
            }
        }
    }
    answers.check(&dials);
}

/// An agent bearer's project is the one its request changes, whatever owns the bearer. A
/// request naming any other project is refused, an empty one included.
#[cfg(unix)]
#[tokio::test]
async fn code_index_grant_uses_verified_bearer_project() {
    use code_index::{Answers, Callers, GRANT_ROUTES, Grants, Hub, NATIVE, Presenter};

    let Some(hub) = Hub::open().await else {
        return;
    };
    let (target, dials) =
        common::recording_listener("127.0.0.1:0".parse().expect("loopback")).await;
    let callers = Callers::new();
    let native = callers.grant_door(target, NATIVE, Grants::Valid, Some(&hub));
    let mut answers = Answers::default();
    for route in GRANT_ROUTES {
        for presenter in Presenter::agents() {
            let grant = code_index::signed(&presenter.grant(route.store, route.operation()));
            let named = [code_index::PROJECT, code_index::OTHER_PROJECT].map(Some);
            for project in named.iter().chain(route.without_project()) {
                let answer = match *project {
                    None | Some(code_index::PROJECT) => route.not_indexed(code_index::PROJECT),
                    Some(_) => "403 Project does not match agent capability".to_owned(),
                };
                let request = presenter.post(route, *project, Some(&grant));
                answers
                    .send(&native, presenter.name, request, &answer)
                    .await;
            }
        }
    }
    answers.check(&dials);
}

/// The text of the item `signature` opens in `source`, through the first closing brace at
/// column zero after it.
fn item_text<'a>(source: &'a str, signature: &str) -> &'a str {
    let start = source
        .find(signature)
        .unwrap_or_else(|| panic!("the source has {signature}"));
    let rest = &source[start..];
    let end = rest.find("\n}\n").map_or(rest.len(), |end| end + 3);
    &rest[..end]
}

#[test]
fn backend_dials_follow_the_start_form_check() {
    for (source, signature, dial) in [
        (
            include_str!("../src/front_door/proxy.rs"),
            "pub async fn try_forward(",
            "http.request(",
        ),
        (
            include_str!("../src/front_door/ws.rs"),
            "pub async fn splice(",
            "worker_admission::connect_leg(",
        ),
    ] {
        let text: String = item_text(source, signature).split_whitespace().collect();
        let dialed = text
            .find(dial)
            .unwrap_or_else(|| panic!("{signature} dials the target with {dial}"));
        let checked = text.find("state.client.forwards()");
        assert!(
            checked.is_some_and(|checked| checked < dialed),
            "{signature} checks the client's start form before {dial}"
        );
    }
}

/// The parenthesized argument list `source` opens with, through its matching close.
fn call_arguments(source: &str) -> &str {
    let mut depth = 0_usize;
    for (index, character) in source.char_indices() {
        match character {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return &source[..=index];
                }
            }
            _ => {}
        }
    }
    panic!("the argument list closes")
}

#[test]
fn no_worker_transport_gets_no_backend_token() {
    let source = concat!(
        include_str!("../src/serve.rs"),
        include_str!("../src/serve/start.rs"),
    );
    let calls: Vec<usize> = source
        .match_indices("NativeWs::new(")
        .map(|(index, _)| index)
        .collect();
    assert_eq!(
        calls.len(),
        1,
        "serve.rs builds one native WebSocket transport"
    );
    let arguments: String = call_arguments(&source[calls[0] + "NativeWs::new".len()..])
        .split_whitespace()
        .collect();
    let token: String = "(form == StartForm::Worker).then(|| state.write_token.clone())"
        .split_whitespace()
        .collect();
    assert!(
        arguments.contains(&token),
        "the transport holds the backend token only in the worker form: NativeWs::new{arguments}"
    );
}

/// The two internal-call headers only gdaemon's own outbound client may present. Inbound,
/// authentication removes both and writes neither.
const INTERNAL_CALL_HEADERS: [&str; 2] = ["x-gobby-internal-call", "x-gobby-caller-class"];

fn synthetic_identity() -> KeyIdentity {
    KeyIdentity {
        user_id: "synthetic-user".into(),
        machine_id: "synthetic-machine".into(),
        key_id: "synthetic-key".into(),
    }
}

fn synthetic_resolver() -> Arc<FixedResolver> {
    Arc::new(FixedResolver {
        calls: Mutex::new(Vec::new()),
        identity: Some(synthetic_identity()),
    })
}

fn with_internal_call_headers(headers: &mut hyper::HeaderMap) {
    headers.insert(
        "x-gobby-internal-call",
        "forged-proof".parse().expect("value"),
    );
    headers.insert(
        "x-gobby-caller-class",
        "daemon_owned".parse().expect("value"),
    );
}

fn internal_call_survivors(headers: &hyper::HeaderMap) -> Vec<&'static str> {
    INTERNAL_CALL_HEADERS
        .into_iter()
        .filter(|name| headers.contains_key(*name))
        .collect()
}

#[tokio::test]
async fn internal_compat_headers_are_stripped_and_never_inserted() {
    let auth = AuthState::new(
        "boot-secret".into(),
        Some(synthetic_resolver()),
        Default::default(),
    )
    .expect("auth state");
    // Every authorization shape authentication can see, each of which returns at a
    // different point: none, a non-bearer scheme, an agent bearer and a resolved API key.
    let bearer = format!("Bearer {TEST_API_KEY}");
    let mut survivors = Vec::new();
    for authorization in [
        None,
        Some("Basic abc"),
        Some("Bearer gobby-agent-v1.x"),
        Some(bearer.as_str()),
    ] {
        let mut request = hyper::Request::new(());
        with_internal_call_headers(request.headers_mut());
        if let Some(authorization) = authorization {
            request
                .headers_mut()
                .insert("authorization", authorization.parse().expect("value"));
        }
        auth.authenticate(&mut request)
            .await
            .expect("authenticated");
        let headers = request.headers();
        survivors.push((
            authorization.map(str::to_owned),
            internal_call_survivors(headers),
        ));
        if authorization == Some(bearer.as_str()) {
            // The four headers authentication writes are unchanged.
            let written: Vec<Option<&str>> = IDENTITY_AND_PROOF
                .iter()
                .map(|name| headers.get(*name).and_then(|value| value.to_str().ok()))
                .collect();
            assert_eq!(
                written,
                [
                    Some("synthetic-user"),
                    Some("synthetic-machine"),
                    Some("synthetic-key"),
                    Some("boot-secret"),
                ]
            );
        }
    }
    let expected: Vec<(Option<String>, Vec<&str>)> = [
        None,
        Some("Basic abc"),
        Some("Bearer gobby-agent-v1.x"),
        Some(bearer.as_str()),
    ]
    .into_iter()
    .map(|authorization| (authorization.map(str::to_owned), Vec::new()))
    .collect();
    assert_eq!(
        survivors, expected,
        "internal-call headers survived authentication"
    );
    assert_eq!(
        gobby_daemon::front_door::auth::authenticated_headers().collect::<Vec<_>>(),
        IDENTITY_AND_PROOF
    );
    // The strip the CORS preflight forward and the class B path share.
    let mut stripped = hyper::HeaderMap::new();
    with_internal_call_headers(&mut stripped);
    gobby_daemon::front_door::auth::strip_authenticated(&mut stripped);
    assert_eq!(internal_call_survivors(&stripped), Vec::<&str>::new());

    // Through the front door's proxy path, anonymous and with a resolved key.
    let (backend, mut seen) = header_backend().await;
    let front_door = authenticated_front_door(backend, synthetic_resolver());
    let peer: SocketAddr = "127.0.0.1:1234".parse().expect("peer");
    let mut forwarded = Vec::new();
    for authorization in [None, Some(bearer.as_str())] {
        let mut request = Request::builder().uri("/api/mcp/servers");
        if let Some(authorization) = authorization {
            request = request.header("authorization", authorization);
        }
        let mut request = request.body(Body::empty()).expect("request");
        with_internal_call_headers(request.headers_mut());
        let response = front_door.handle(request, peer, false).await;
        assert_eq!(response.status(), StatusCode::OK);
        let (_, headers) = tokio::time::timeout(TIMEOUT, seen.recv())
            .await
            .expect("backend request")
            .expect("headers");
        forwarded.push(internal_call_survivors(&headers));
    }
    assert_eq!(forwarded, vec![Vec::<&str>::new(), Vec::new()]);
}

#[tokio::test]
async fn internal_compat_connection_nomination_is_ignored() {
    let (backend, capture) = ws_backend(0, Vec::new()).await;
    let auth = Arc::new(
        AuthState::new(
            "boot-secret".into(),
            Some(synthetic_resolver()),
            Default::default(),
        )
        .expect("auth"),
    );
    let address = start_authenticated_front_door(backend, auth).await;
    let mut client = TcpStream::connect(address).await.expect("client");
    let extra = format!(
        "authorization: Bearer {TEST_API_KEY}\r\n\
         x-gobby-internal-call: forged-proof\r\n\
         x-gobby-caller-class: daemon_owned\r\n\
         connection: X-Gobby-Internal-Call, keep-alive\r\n\
         connection: x-gobby-CALLER-class\r\n"
    );
    let (response, _) = tokio::time::timeout(
        TIMEOUT,
        ws_upgrade(&mut client, address, "/__vite_hmr", &extra),
    )
    .await
    .expect("upgrade");
    assert!(response.starts_with("HTTP/1.1 101"), "{response}");
    // Closing the client ends the client leg, which is what the backend's capture waits for.
    drop(client);
    let capture = tokio::time::timeout(TIMEOUT, capture)
        .await
        .expect("capture")
        .expect("backend");
    let head = capture.request_head.to_ascii_lowercase();
    let header_lines: Vec<&str> = head
        .lines()
        .filter(|line| {
            INTERNAL_CALL_HEADERS
                .iter()
                .any(|name| line.starts_with(&format!("{name}:")))
        })
        .collect();
    let nominated: Vec<&str> = head
        .lines()
        .filter_map(|line| line.strip_prefix("connection:"))
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|token| INTERNAL_CALL_HEADERS.contains(token))
        .collect();
    assert_eq!(
        (header_lines, nominated),
        (Vec::<&str>::new(), Vec::<&str>::new()),
        "{head}"
    );
    for line in [
        "x-gobby-user-id: synthetic-user",
        "x-gobby-machine-id: synthetic-machine",
        "x-gobby-key-id: synthetic-key",
        "x-gobby-front-door: boot-secret",
    ] {
        assert!(head_has(&head, line), "{line}: {head}");
    }
}

/// Spellings of a path under the compat prefix, each of which decodes and normalizes to it.
const COMPAT_PATH_VARIANTS: [(&str, &str); 7] = [
    ("POST", "/api/internal/mcp-compat/tools/call"),
    ("POST", "/api/internal/mcp-compat/tools/list"),
    ("POST", "/api/internal/%6dcp-compat/tools/call"),
    ("POST", "/api/internal/%6Dcp%2Dcompat/tools/schema"),
    ("POST", "/api/internal/other/../mcp-compat/tools/call"),
    ("POST", "/api/./internal/mcp-compat/tools/context"),
    ("POST", "/api/internal/other/%2e%2e/mcp-compat/tools/call"),
];

/// One request for a variant, with a JSON body (the node door's fake hub parses it) and the
/// given extra headers: none, a browser cookie, or (backend door) a resolved key.
fn compat_variant_request(method: &str, path: &str, extra: &[(&str, &str)]) -> Request<Body> {
    let mut request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    for (name, value) in extra {
        request = request.header(*name, *value);
    }
    request.body(Body::from("{}")).expect("request")
}

async fn status_and_body(response: Response<Body>) -> (u16, String) {
    let status = response.status().as_u16();
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .expect("body");
    (status, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test]
async fn internal_compat_prefix_answers_404_on_the_backend_door() {
    let (backend, mut seen) = header_backend().await;
    let front_door = authenticated_front_door(backend, synthetic_resolver());
    let peer: SocketAddr = "127.0.0.1:1234".parse().expect("peer");
    let bearer = format!("Bearer {TEST_API_KEY}");
    let header_sets: [Vec<(&str, &str)>; 3] = [
        Vec::new(),
        vec![("cookie", "gobby_session=synthetic-session")],
        vec![("authorization", bearer.as_str())],
    ];
    let mut outcomes = Vec::new();
    let mut expected = Vec::new();
    for extra in &header_sets {
        for (method, path) in COMPAT_PATH_VARIANTS {
            let response = front_door
                .handle(compat_variant_request(method, path, extra), peer, false)
                .await;
            let (status, body) = status_and_body(response).await;
            let reached_backend = seen.try_recv().is_ok();
            outcomes.push((
                format!("{method} {path} {extra:?}"),
                status,
                body,
                reached_backend,
            ));
            expected.push((
                format!("{method} {path} {extra:?}"),
                404,
                String::new(),
                false,
            ));
        }
    }
    // A near miss outside the prefix is still proxied.
    let response = front_door
        .handle(
            compat_variant_request("POST", "/api/internal/mcp-compatible/tools/call", &[]),
            peer,
            false,
        )
        .await;
    let (status, body) = status_and_body(response).await;
    let near_miss = "POST /api/internal/mcp-compatible/tools/call []".to_owned();
    outcomes.push((near_miss.clone(), status, body, seen.try_recv().is_ok()));
    expected.push((near_miss, 200, "ok".to_owned(), true));
    assert_eq!(outcomes, expected);
}

#[cfg(unix)]
#[tokio::test]
async fn internal_compat_prefix_answers_404_on_the_node_door() {
    use super::node_support::{NodeHome, fake_hub::FakeHub};

    let hub = FakeHub::start().await.expect("fake hub");
    for (_, path) in COMPAT_PATH_VARIANTS {
        hub.script(
            path,
            vec![
                (StatusCode::OK, serde_json::json!({})),
                (StatusCode::OK, serde_json::json!({})),
            ],
        );
    }
    let node = NodeHome::new(&hub).expect("node home");
    let front_door = FrontDoor::node(node.node.clone(), false);
    let peer: SocketAddr = "127.0.0.1:12345".parse().expect("peer");
    let header_sets: [Vec<(&str, &str)>; 2] = [
        Vec::new(),
        vec![("cookie", "gobby_session=synthetic-session")],
    ];
    let mut outcomes = Vec::new();
    let mut expected = Vec::new();
    for extra in &header_sets {
        for (method, path) in COMPAT_PATH_VARIANTS {
            let before = hub.requests().len();
            let response = front_door
                .handle(compat_variant_request(method, path, extra), peer, false)
                .await;
            let (status, body) = status_and_body(response).await;
            let relayed = hub.requests().len() - before;
            outcomes.push((format!("{method} {path} {extra:?}"), status, body, relayed));
            expected.push((format!("{method} {path} {extra:?}"), 404, String::new(), 0));
        }
    }
    assert_eq!(outcomes, expected);
    hub.shutdown().await;
}
