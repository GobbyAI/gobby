//! The class B `browser-testing.` cookie against Python's oracle.
//!
//! The registry follows `BrowserSessions` (src/gobby/servers/browser_sessions.py): a
//! per-process key signs the base64url payload with HMAC-SHA256, sessions last 3600
//! seconds, at most 1024 are held, and a token over 8192 characters is never read. The
//! decision follows `AuthService.authenticate`'s first branch: the registry entry, the
//! backing capability's liveness, a loopback peer and Host, then `browser_route_allowed`
//! (`/ws` for an upgrade). Confinement follows `AuthMiddleware.dispatch`: session headers,
//! then the body, then the project selectors, each refused with a code-less 403. The auth
//! route exceptions follow the same middleware: sign-in always bypasses, a stale logout
//! reaches its handler, a refused status answers `{"authenticated": false}`, and a path
//! outside the protected prefixes passes through.
//!
//! While Python owns class B (the compiled default), the front door declines the native
//! claim for a class B candidate at every native serving point, except claims under
//! `/api/internal/`, so Python decides the request.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, Response, StatusCode};
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use gobby_core::admission::{AgentClaims, Refusal};
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use gobby_daemon::front_door::admission::browser::{
    ACTIVE_LIMIT, BROWSER_COOKIE_PREFIX, BrowserSession, BrowserTestingRegistry,
    CapabilityLiveness, ClassBGate, ClassBRequest, Clock, SESSION_SECONDS, TOKEN_LIMIT,
    class_b_candidate, confine, decide, gate, route_allowed, selectors_match,
    unauthenticated_status,
};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::headers;

const USER: &str = "user-1";
const PROJECT: &str = "proj-a";
const SESSION: &str = "sess-1";
const NOW: f64 = 1_700_000_000.0;
const FORGED: &str = "browser-testing.forged.0000";

fn claims() -> AgentClaims {
    AgentClaims {
        kind: "agent_run".into(),
        session_id: SESSION.into(),
        project_id: PROJECT.into(),
        machine_id: "machine-1".into(),
        agent_run_id: Some("run-1".into()),
        managed_execution_id: None,
        iat: 1_700_000_000,
        exp: 1_700_003_600,
    }
}

/// A clock the test moves, and the registry clock that reads it.
fn clock_at(now: f64) -> (Arc<Mutex<f64>>, Clock) {
    let cell = Arc::new(Mutex::new(now));
    let read = Arc::clone(&cell);
    (cell, Arc::new(move || *read.lock().expect("test clock")))
}

fn set_clock(cell: &Mutex<f64>, now: f64) {
    *cell.lock().expect("test clock") = now;
}

fn registry_at(now: f64) -> (Arc<Mutex<f64>>, BrowserTestingRegistry) {
    let (cell, clock) = clock_at(now);
    (cell, BrowserTestingRegistry::with_clock(clock))
}

/// A liveness check the test switches, counting every read.
struct Liveness {
    live: AtomicBool,
    calls: AtomicUsize,
}

impl Liveness {
    fn new(live: bool) -> Self {
        Self {
            live: AtomicBool::new(live),
            calls: AtomicUsize::new(0),
        }
    }
}

impl CapabilityLiveness for Liveness {
    fn is_live<'a>(&'a self, _claims: &'a AgentClaims) -> BoxFut<'a, bool> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.live.load(Ordering::SeqCst)
        })
    }
}

/// A GET from a loopback peer with a loopback Host.
fn loopback<'a>(token: &'a str, method: &'a Method, path: &'a str) -> ClassBRequest<'a> {
    ClassBRequest {
        token,
        method,
        path,
        websocket: false,
        peer: Some(IpAddr::from([127, 0, 0, 1])),
        host: Some("localhost:60887"),
    }
}

/// The admitted user, or the refusal's status and code.
type Summary = Result<String, (u16, Option<&'static str>)>;

fn summary(decision: &Result<BrowserSession, Refusal>) -> Summary {
    match decision {
        Ok(session) => Ok(session.user_id.clone()),
        Err(refusal) => Err((refusal.status.as_u16(), refusal.code)),
    }
}

const SESSION_INVALID: Summary = Err((401, Some("session_invalid")));
const AUTHORITY_REFUSED: Summary = Err((403, Some("browser_authority_refused")));

fn session() -> BrowserSession {
    BrowserSession {
        user_id: USER.into(),
        claims: claims(),
        expires_at: NOW + SESSION_SECONDS,
    }
}

/// The confinement outcome: admitted, or the refusal's message.
fn confined(
    path: &str,
    query: Option<&str>,
    pairs: &[(&'static str, &str)],
    body: &[u8],
) -> Result<(), String> {
    confine(&session(), path, query, &headers(pairs), body)
        .map_err(|refusal| refusal.message.into_owned())
}

/// A confined request: path, query, headers and body.
type ConfinedRequest<'a> = (
    &'a str,
    Option<&'a str>,
    Vec<(&'static str, &'a str)>,
    &'a [u8],
);

/// A selector case: path, query, headers and the expected outcome.
type SelectorCase<'a> = (
    &'a str,
    Option<&'a str>,
    &'a [(&'static str, &'a str)],
    Result<(), &'a str>,
);

/// A body case: content type, body and the expected outcome.
type BodyCase<'a> = (Option<&'a str>, &'a [u8], Result<(), &'a str>);

const SESSION_MISMATCH: &str = "Browser session mismatch";
const BODY_REFUSED: &str = "Browser body refused";
const PROJECT_MISMATCH: &str = "Browser project mismatch";

#[test]
fn registry_round_trip_mints_gets_and_revokes() {
    let (_clock, registry) = registry_at(NOW);
    let token = registry.mint(USER, &claims());
    assert!(
        token.starts_with(BROWSER_COOKIE_PREFIX),
        "minted token {token:?}"
    );
    assert_eq!(registry.get(&token), Some(session()));
    registry.revoke(&token);
    assert_eq!(registry.get(&token), None);
}

#[test]
fn minted_token_carries_the_python_payload_and_a_hex_signature() {
    let (_clock, registry) = registry_at(NOW);
    let token = registry.mint(USER, &claims());
    let rest = token
        .strip_prefix(BROWSER_COOKIE_PREFIX)
        .unwrap_or_default();
    let (body, signature) = rest.split_once('.').unwrap_or_default();
    assert_eq!(signature.len(), 64, "the signature of {token:?}");
    assert!(
        signature
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
        "lowercase hex signature {signature:?}"
    );
    assert!(!body.contains('='), "an unpadded body {body:?}");
    let payload: Value =
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).expect("a base64url body"))
            .expect("a JSON payload");
    let keys: Vec<&str> = payload
        .as_object()
        .expect("an object payload")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "exp",
            "id",
            "kind",
            "project_id",
            "run_id",
            "session_id",
            "user_id"
        ]
    );
    assert_eq!(payload["kind"], "browser-testing");
    assert_eq!(payload["user_id"], USER);
    assert_eq!(payload["project_id"], PROJECT);
    assert_eq!(payload["session_id"], SESSION);
    assert_eq!(payload["run_id"], "run-1");
    assert_eq!(payload["exp"], json!(NOW + SESSION_SECONDS));
    assert_eq!(payload["id"].as_str().map(str::len), Some(32));

    // `run_id` is the agent run, else the managed execution, else null.
    let execution = AgentClaims {
        agent_run_id: None,
        managed_execution_id: Some("exec-1".into()),
        ..claims()
    };
    let unowned = AgentClaims {
        agent_run_id: None,
        managed_execution_id: None,
        ..claims()
    };
    let run_ids: Vec<Value> = [execution, unowned]
        .iter()
        .map(|claims| {
            let token = registry.mint(USER, claims);
            let body = token
                .strip_prefix(BROWSER_COOKIE_PREFIX)
                .and_then(|rest| rest.split_once('.'))
                .map(|(body, _)| body)
                .expect("a minted token");
            let payload: Value =
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).expect("a base64url body"))
                    .expect("a JSON payload");
            payload["run_id"].clone()
        })
        .collect();
    assert_eq!(run_ids, [json!("exec-1"), Value::Null]);
}

#[test]
fn a_tampered_or_foreign_token_is_refused() {
    let (_clock, registry) = registry_at(NOW);
    let token = registry.mint(USER, &claims());
    let rest = token
        .strip_prefix(BROWSER_COOKIE_PREFIX)
        .unwrap_or_default()
        .to_owned();
    let mut bad_signature = token.clone();
    let last = bad_signature.pop();
    bad_signature.push(if last == Some('a') { 'b' } else { 'a' });
    let (_other_clock, other) = registry_at(NOW);
    let foreign = other.mint(USER, &claims());
    let (body, signature) = rest.split_once('.').unwrap_or_default();
    let candidates = [
        token.clone(),
        bad_signature,
        // The signature is compared with the lowercase hex digest, byte for byte.
        format!(
            "{BROWSER_COOKIE_PREFIX}{body}.{}",
            signature.to_ascii_uppercase()
        ),
        format!("{BROWSER_COOKIE_PREFIX}x{rest}"),
        format!("{BROWSER_COOKIE_PREFIX}{}", rest.replace('.', "")),
        format!("{BROWSER_COOKIE_PREFIX}{body}."),
        rest.clone(),
        format!("Browser-Testing.{rest}"),
        foreign,
    ];
    let admitted: Vec<bool> = candidates
        .iter()
        .map(|candidate| registry.get(candidate).is_some())
        .collect();
    assert_eq!(
        admitted,
        [true, false, false, false, false, false, false, false, false]
    );
}

#[test]
fn sessions_expire_after_their_ttl_and_stay_gone() {
    let (clock, registry) = registry_at(NOW);
    let token = registry.mint(USER, &claims());
    let mut admitted = Vec::new();
    for now in [NOW + SESSION_SECONDS - 0.5, NOW + SESSION_SECONDS, NOW] {
        set_clock(&clock, now);
        admitted.push(registry.get(&token).is_some());
    }
    // Python pops an expired entry on read, so turning the clock back finds nothing.
    assert_eq!(admitted, [true, false, false]);
}

#[test]
fn the_oldest_session_is_evicted_past_the_cap() {
    let (_clock, registry) = registry_at(NOW);
    let tokens: Vec<String> = (0..=ACTIVE_LIMIT)
        .map(|index| registry.mint(&format!("user-{index}"), &claims()))
        .collect();
    let admitted: Vec<bool> = [0, 1, ACTIVE_LIMIT]
        .iter()
        .map(|&index| registry.get(&tokens[index]).is_some())
        .collect();
    assert_eq!(admitted, [false, true, true]);
}

#[test]
fn a_token_over_the_length_limit_is_refused_unread() {
    let (_clock, clock) = clock_at(NOW);
    let mut found = BTreeMap::new();
    for length in 5_500..6_500 {
        let registry = BrowserTestingRegistry::with_clock(Arc::clone(&clock));
        let token = registry.mint(&"u".repeat(length), &claims());
        if token.len() == TOKEN_LIMIT || token.len() == TOKEN_LIMIT + 1 {
            found.entry(token.len()).or_insert((registry, token));
        }
    }
    let lengths: Vec<usize> = found.keys().copied().collect();
    assert_eq!(lengths, [TOKEN_LIMIT, TOKEN_LIMIT + 1]);
    let admitted: Vec<bool> = found
        .values()
        .map(|(registry, token)| registry.get(token).is_some())
        .collect();
    assert_eq!(admitted, [true, false]);
}

#[test]
fn route_allowlist_matches_python() {
    let query = Method::from_bytes(b"QUERY").expect("the QUERY method");
    let cases = [
        (Method::GET, "/", true),
        (Method::HEAD, "/api/tasks", true),
        (Method::OPTIONS, "/api/tasks", true),
        (Method::POST, "/api/tasks", false),
        (Method::PUT, "/api/tasks", false),
        (Method::PATCH, "/api/tasks", false),
        (Method::DELETE, "/api/tasks", false),
        (query, "/api/tasks", false),
        (Method::GET, "/ws", true),
        (Method::GET, "/api/auth/status", true),
        (Method::HEAD, "/api/auth/status", false),
        (Method::POST, "/api/auth/status", false),
        (Method::POST, "/api/auth/logout", true),
        (Method::GET, "/api/auth/logout", false),
        (Method::GET, "/api/auth/sign-in", false),
        (Method::POST, "/api/auth/sign-in", false),
        (Method::GET, "/api/auth", true),
        (Method::GET, "/api/authx", true),
        (Method::GET, "/api/users", false),
        (Method::HEAD, "/api/users", false),
        (Method::GET, "/api/users/u-1", false),
        (Method::GET, "/api/usersx", true),
    ];
    let actual: Vec<(String, bool)> = cases
        .iter()
        .map(|(method, path, _)| (format!("{method} {path}"), route_allowed(method, path)))
        .collect();
    let expected: Vec<(String, bool)> = cases
        .iter()
        .map(|(method, path, allowed)| (format!("{method} {path}"), *allowed))
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn selectors_match_at_every_depth_with_the_session_keys() {
    let cases = [
        (json!({}), Some(SESSION), true),
        (json!({"project_id": PROJECT}), Some(SESSION), true),
        (json!({"project_id": "proj-b"}), Some(SESSION), false),
        (json!({"projectId": "proj-b"}), Some(SESSION), false),
        (
            json!({"a": [{"b": {"project_id": "proj-b"}}]}),
            Some(SESSION),
            false,
        ),
        (
            json!({"a": [1, "x", {"project_id": PROJECT}]}),
            Some(SESSION),
            true,
        ),
        (json!([{"project_id": "proj-b"}]), Some(SESSION), false),
        (json!({"project_id": 7}), Some(SESSION), false),
        (json!({"project_id": null}), Some(SESSION), false),
        (json!({"x": "project_id"}), Some(SESSION), true),
        (json!({"session_id": "sess-2"}), Some(SESSION), false),
        (json!({"sessionId": "sess-2"}), Some(SESSION), false),
        (json!({"conversation_id": "sess-2"}), Some(SESSION), false),
        (
            json!({"nested": {"session_id": SESSION}}),
            Some(SESSION),
            true,
        ),
        (json!({"session_id": "sess-2"}), None, true),
    ];
    let actual: Vec<bool> = cases
        .iter()
        .map(|(body, session, _)| selectors_match(body, PROJECT, *session))
        .collect();
    let expected: Vec<bool> = cases.iter().map(|(_, _, matched)| *matched).collect();
    assert_eq!(actual, expected);
}

#[test]
fn a_class_b_candidate_is_the_last_cookie_value_outside_internal_paths() {
    let cases: [(&[&str], &str, bool); 11] = [
        (&["gobby_session=browser-testing.a.b"], "/api/tasks", true),
        (
            &["gobby_session=class-a; gobby_session=browser-testing.a.b"],
            "/api/tasks",
            true,
        ),
        (
            &["gobby_session=browser-testing.a.b; gobby_session=class-a"],
            "/api/tasks",
            false,
        ),
        (
            &["gobby_session=browser-testing.a.b", "gobby_session=class-a"],
            "/api/tasks",
            false,
        ),
        (
            &["gobby_session=class-a", "gobby_session=browser-testing.a.b"],
            "/api/tasks",
            true,
        ),
        (&["gobby_session=\"browser-testing.a.b\""], "/", true),
        (&["other=browser-testing.a.b"], "/api/tasks", false),
        (&[], "/api/tasks", false),
        (
            &["gobby_session=browser-testing.a.b"],
            "/api/internal/x",
            false,
        ),
        (
            &["gobby_session=browser-testing.a.b"],
            "/api/internalx",
            true,
        ),
        (
            &["gobby_session=browser-testing.a.b"],
            "/api/internal",
            true,
        ),
    ];
    let actual: Vec<bool> = cases
        .iter()
        .map(|(cookies, path, _)| {
            let pairs: Vec<(&'static str, &str)> =
                cookies.iter().map(|cookie| ("cookie", *cookie)).collect();
            class_b_candidate(&headers(&pairs), path)
        })
        .collect();
    let expected: Vec<bool> = cases.iter().map(|(_, _, candidate)| *candidate).collect();
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn the_decision_follows_pythons_order() {
    let (clock, registry) = registry_at(NOW - 4_000.0);
    let expired = registry.mint(USER, &claims());
    set_clock(&clock, NOW);
    let valid = registry.mint(USER, &claims());
    let revoked = registry.mint(USER, &claims());
    registry.revoke(&revoked);
    let liveness = Liveness::new(true);
    let get_method = Method::GET;
    let post = Method::POST;
    let remote = Some(IpAddr::from([10, 0, 0, 5]));
    let loopback_v6 = Some(IpAddr::from([0, 0, 0, 0, 0, 0, 0, 1]));
    let cases = [
        ("valid GET", loopback(&valid, &get_method, "/api/tasks")),
        ("valid HEAD", loopback(&valid, &Method::HEAD, "/")),
        (
            "upgrade on /ws",
            ClassBRequest {
                websocket: true,
                ..loopback(&valid, &get_method, "/ws")
            },
        ),
        (
            "upgrade elsewhere",
            ClassBRequest {
                websocket: true,
                ..loopback(&valid, &get_method, "/api/tasks")
            },
        ),
        ("valid POST", loopback(&valid, &post, "/api/tasks")),
        (
            "remote peer",
            ClassBRequest {
                peer: remote,
                ..loopback(&valid, &get_method, "/api/tasks")
            },
        ),
        (
            "no peer",
            ClassBRequest {
                peer: None,
                ..loopback(&valid, &get_method, "/api/tasks")
            },
        ),
        (
            "IPv6 loopback peer",
            ClassBRequest {
                peer: loopback_v6,
                ..loopback(&valid, &get_method, "/api/tasks")
            },
        ),
        (
            "remote host",
            ClassBRequest {
                host: Some("gobby.example:60887"),
                ..loopback(&valid, &get_method, "/api/tasks")
            },
        ),
        (
            "no host",
            ClassBRequest {
                host: None,
                ..loopback(&valid, &get_method, "/api/tasks")
            },
        ),
        (
            "IPv4 host",
            ClassBRequest {
                host: Some("127.0.0.1:60887"),
                ..loopback(&valid, &get_method, "/api/tasks")
            },
        ),
        (
            "bracketed IPv6 host",
            ClassBRequest {
                host: Some("[::1]:60887"),
                ..loopback(&valid, &get_method, "/api/tasks")
            },
        ),
        (
            "upper-case host",
            ClassBRequest {
                host: Some("LOCALHOST"),
                ..loopback(&valid, &get_method, "/api/tasks")
            },
        ),
        ("forged", loopback(FORGED, &get_method, "/api/tasks")),
        ("revoked", loopback(&revoked, &get_method, "/api/tasks")),
        ("expired", loopback(&expired, &get_method, "/api/tasks")),
        (
            "forged, remote, POST",
            ClassBRequest {
                peer: remote,
                ..loopback(FORGED, &post, "/api/tasks")
            },
        ),
    ];
    let mut actual = Vec::new();
    for (label, request) in &cases {
        actual.push((
            *label,
            summary(&decide(&registry, &liveness, request).await),
        ));
    }
    let admitted: Summary = Ok(USER.into());
    let expected = vec![
        ("valid GET", admitted.clone()),
        ("valid HEAD", admitted.clone()),
        ("upgrade on /ws", admitted.clone()),
        ("upgrade elsewhere", AUTHORITY_REFUSED),
        ("valid POST", AUTHORITY_REFUSED),
        ("remote peer", AUTHORITY_REFUSED),
        ("no peer", AUTHORITY_REFUSED),
        ("IPv6 loopback peer", admitted.clone()),
        ("remote host", AUTHORITY_REFUSED),
        ("no host", AUTHORITY_REFUSED),
        ("IPv4 host", admitted.clone()),
        ("bracketed IPv6 host", admitted.clone()),
        ("upper-case host", admitted),
        ("forged", SESSION_INVALID),
        ("revoked", SESSION_INVALID),
        ("expired", SESSION_INVALID),
        ("forged, remote, POST", SESSION_INVALID),
    ];
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn liveness_is_read_on_every_request_with_no_cached_authority() {
    let (_clock, registry) = registry_at(NOW);
    let token = registry.mint(USER, &claims());
    let liveness = Liveness::new(true);
    let method = Method::GET;
    let request = loopback(&token, &method, "/api/tasks");
    let remote = ClassBRequest {
        peer: Some(IpAddr::from([10, 0, 0, 5])),
        ..loopback(&token, &method, "/api/tasks")
    };
    let mut outcomes = vec![summary(&decide(&registry, &liveness, &request).await)];
    liveness.live.store(false, Ordering::SeqCst);
    outcomes.push(summary(&decide(&registry, &liveness, &request).await));
    // A dead capability is refused before the peer is looked at.
    outcomes.push(summary(&decide(&registry, &liveness, &remote).await));
    liveness.live.store(true, Ordering::SeqCst);
    outcomes.push(summary(&decide(&registry, &liveness, &request).await));
    assert_eq!(
        outcomes,
        [
            Ok(USER.to_owned()),
            SESSION_INVALID,
            SESSION_INVALID,
            Ok(USER.to_owned())
        ]
    );
    assert_eq!(liveness.calls.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn confinement_refusals_render_pythons_code_less_bodies() {
    let json_type = ("content-type", "application/json");
    let requests: [ConfinedRequest; 3] = [
        (
            "/api/tasks",
            None,
            vec![("x-gobby-session-id", "sess-2")],
            b"",
        ),
        (
            "/api/tasks",
            None,
            vec![json_type],
            br#"{"project_id":"proj-b"}"#,
        ),
        ("/api/tasks", Some("project_id=proj-b"), vec![], b""),
    ];
    let mut rendered = Vec::new();
    for (path, query, pairs, body) in &requests {
        let Err(refusal) = confine(&session(), path, *query, &headers(pairs), body) else {
            rendered.push(None);
            continue;
        };
        let response = refusal.into_response();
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
            .expect("refusal body")
            .to_bytes();
        rendered.push(Some((
            status,
            content_type,
            String::from_utf8_lossy(&bytes).into_owned(),
        )));
    }
    let json = Some("application/json".to_owned());
    assert_eq!(
        rendered,
        [
            Some((
                403,
                json.clone(),
                r#"{"error":"Browser session mismatch"}"#.to_owned()
            )),
            Some((
                403,
                json.clone(),
                r#"{"error":"Browser body refused"}"#.to_owned()
            )),
            Some((
                403,
                json,
                r#"{"error":"Browser project mismatch"}"#.to_owned()
            )),
        ]
    );
}

#[test]
fn confinement_checks_the_session_then_the_body_then_the_project() {
    let json_type = ("content-type", "application/json");
    let foreign_body: &[u8] = br#"{"project_id":"proj-b"}"#;
    let outcomes = [
        confined(
            "/api/projects/proj-b/tasks",
            Some("project_id=proj-b"),
            &[("x-gobby-session-id", "sess-2"), json_type],
            foreign_body,
        ),
        confined(
            "/api/projects/proj-b/tasks",
            Some("project_id=proj-b"),
            &[json_type],
            foreign_body,
        ),
        confined(
            "/api/projects/proj-b/tasks",
            Some("project_id=proj-b"),
            &[],
            b"",
        ),
    ];
    assert_eq!(
        outcomes,
        [
            Err(SESSION_MISMATCH.to_owned()),
            Err(BODY_REFUSED.to_owned()),
            Err(PROJECT_MISMATCH.to_owned()),
        ]
    );
}

#[test]
fn confinement_checks_every_project_and_session_selector() {
    let cases: [SelectorCase; 17] = [
        (
            "/api/tasks",
            Some("project_id=proj-a&project_id=proj-b"),
            &[],
            Err(PROJECT_MISMATCH),
        ),
        (
            "/api/tasks",
            Some("projectId=proj-b"),
            &[],
            Err(PROJECT_MISMATCH),
        ),
        ("/api/tasks", Some("project_id=proj%2Da"), &[], Ok(())),
        (
            "/api/tasks",
            Some("project_id="),
            &[],
            Err(PROJECT_MISMATCH),
        ),
        ("/api/tasks", Some("other=proj-b"), &[], Ok(())),
        (
            "/api/tasks",
            None,
            &[("x-gobby-project-id", "proj-b")],
            Err(PROJECT_MISMATCH),
        ),
        (
            "/api/tasks",
            None,
            &[
                ("x-gobby-project-id", PROJECT),
                ("x-gobby-project-id", "proj-b"),
            ],
            Err(PROJECT_MISMATCH),
        ),
        (
            "/api/tasks",
            None,
            &[("x-gobby-caller-project-id", "proj-b")],
            Err(PROJECT_MISMATCH),
        ),
        (
            "/api/projects/proj-b/tasks",
            None,
            &[],
            Err(PROJECT_MISMATCH),
        ),
        ("/api/projects/proj-a/tasks", None, &[], Ok(())),
        ("/api/projects/init", None, &[], Ok(())),
        ("/api/projects/register", None, &[], Ok(())),
        ("/api/projects", None, &[], Ok(())),
        ("/api/projects/", None, &[], Err(PROJECT_MISMATCH)),
        (
            "/api/tasks",
            None,
            &[("x-gobby-session-id", SESSION)],
            Ok(()),
        ),
        (
            "/api/tasks",
            None,
            &[
                ("x-gobby-session-id", SESSION),
                ("x-gobby-session-id", "sess-2"),
            ],
            Err(SESSION_MISMATCH),
        ),
        (
            "/api/tasks",
            Some("project_id=proj-a"),
            &[("x-gobby-project-id", PROJECT)],
            Ok(()),
        ),
    ];
    let actual: Vec<Result<(), String>> = cases
        .iter()
        .map(|(path, query, pairs, _)| confined(path, *query, pairs, b""))
        .collect();
    let expected: Vec<Result<(), String>> = cases
        .iter()
        .map(|(_, _, _, outcome)| outcome.map_err(str::to_owned))
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn confinement_admits_only_json_object_bodies_with_matching_selectors() {
    let own: &[u8] = br#"{"project_id":"proj-a"}"#;
    let cases: [BodyCase; 13] = [
        (Some("application/json"), own, Ok(())),
        (Some("application/json; charset=utf-8"), own, Ok(())),
        (Some("application/vnd.gobby+json"), own, Ok(())),
        (Some("Application/JSON"), own, Ok(())),
        (Some("text/plain"), own, Err(BODY_REFUSED)),
        (None, own, Err(BODY_REFUSED)),
        (Some("application/jsonx"), own, Err(BODY_REFUSED)),
        (Some("application/json"), b"{", Err(BODY_REFUSED)),
        (Some("application/json"), b"\xff", Err(BODY_REFUSED)),
        (Some("application/json"), b"[]", Err(BODY_REFUSED)),
        (
            Some("application/json"),
            br#"{"a":[{"projectId":"proj-b"}]}"#,
            Err(BODY_REFUSED),
        ),
        // The session keys are checked too, which Python's middleware leaves out.
        (
            Some("application/json"),
            br#"{"session_id":"sess-2"}"#,
            Err(BODY_REFUSED),
        ),
        (Some("text/plain"), b"", Ok(())),
    ];
    let actual: Vec<Result<(), String>> = cases
        .iter()
        .map(|(content_type, body, _)| {
            let pairs: Vec<(&'static str, &str)> = content_type
                .iter()
                .map(|value| ("content-type", *value))
                .collect();
            confined("/api/tasks", None, &pairs, body)
        })
        .collect();
    let expected: Vec<Result<(), String>> = cases
        .iter()
        .map(|(_, _, outcome)| outcome.map_err(str::to_owned))
        .collect();
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn auth_route_exceptions_hold_for_stale_and_invalid_cookies() {
    let (clock, registry) = registry_at(NOW - 4_000.0);
    let stale = registry.mint(USER, &claims());
    set_clock(&clock, NOW);
    let liveness = Liveness::new(true);
    let session_invalid = ClassBGate::Refuse(Refusal::new(
        StatusCode::UNAUTHORIZED,
        Some("session_invalid"),
    ));
    let routes = [
        (Method::POST, "/api/auth/sign-in", ClassBGate::PassThrough),
        (Method::GET, "/api/auth/sign-in", ClassBGate::PassThrough),
        (Method::POST, "/api/auth/logout", ClassBGate::PassThrough),
        (Method::GET, "/api/auth/logout", session_invalid.clone()),
        (
            Method::GET,
            "/api/auth/status",
            ClassBGate::StatusUnauthenticated,
        ),
        (Method::GET, "/dashboard", ClassBGate::PassThrough),
        (Method::GET, "/assetsx", ClassBGate::PassThrough),
        (Method::GET, "/mcpx", session_invalid.clone()),
        (Method::GET, "/memory-anything", session_invalid.clone()),
        (Method::GET, "/api/tasks", session_invalid),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (label, token) in [("stale", stale.as_str()), ("invalid", FORGED)] {
        for (method, path, disposition) in &routes {
            let decision = decide(&registry, &liveness, &loopback(token, method, path)).await;
            actual.push((
                label,
                format!("{method} {path}"),
                gate(method, path, &decision),
            ));
            expected.push((label, format!("{method} {path}"), disposition.clone()));
        }
    }
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn a_valid_cookie_is_admitted_or_refused_by_route() {
    let (_clock, registry) = registry_at(NOW);
    let token = registry.mint(USER, &claims());
    let liveness = Liveness::new(true);
    let refused = ClassBGate::Refuse(Refusal::new(
        StatusCode::FORBIDDEN,
        Some("browser_authority_refused"),
    ));
    let remote = Some(IpAddr::from([10, 0, 0, 5]));
    let cases = [
        (Method::GET, "/api/tasks", None, ClassBGate::Admit),
        (
            Method::POST,
            "/api/auth/sign-in",
            None,
            ClassBGate::PassThrough,
        ),
        (
            Method::GET,
            "/api/auth/status",
            remote,
            ClassBGate::StatusUnauthenticated,
        ),
        (Method::POST, "/api/auth/logout", remote, refused.clone()),
        (Method::POST, "/api/tasks", None, refused),
        (Method::POST, "/dashboard", None, ClassBGate::PassThrough),
    ];
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for (method, path, peer, disposition) in &cases {
        let request = ClassBRequest {
            peer: peer.or(Some(IpAddr::from([127, 0, 0, 1]))),
            ..loopback(&token, method, path)
        };
        let decision = decide(&registry, &liveness, &request).await;
        actual.push((format!("{method} {path}"), gate(method, path, &decision)));
        expected.push((format!("{method} {path}"), disposition.clone()));
    }
    assert_eq!(actual, expected);

    let response = unauthenticated_status();
    let status = response.status();
    let content_type = response.headers().get("content-type").cloned();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("status body")
        .to_bytes();
    assert_eq!(
        (status, content_type, body),
        (
            StatusCode::OK,
            Some(axum::http::HeaderValue::from_static("application/json")),
            Bytes::from_static(br#"{"authenticated":false}"#)
        )
    );
}

// Front-door serving points, under the compiled default owner (Python).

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
}

/// One row per claim phase, plus a native-only internal row.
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
        path: PathMatch::Exact("/api/internal/class-b"),
        gate: Gate::AfterRefusal,
        credential: Credential::Unchecked,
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

/// What the stub backend saw: the path and its `Cookie` header.
type Seen = Arc<Mutex<Vec<(String, Option<String>)>>>;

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
                    let cookie = request
                        .headers()
                        .get("cookie")
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned);
                    record
                        .lock()
                        .expect("backend record")
                        .push((request.uri().path().to_owned(), cookie));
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

fn door(
    backend: SocketAddr,
    resolver: Option<Arc<dyn KeyResolver>>,
    families: &[&'static dyn RouteFamily<FrontDoorState>],
) -> FrontDoor {
    let auth = Arc::new(
        AuthState::new("boot-secret".into(), resolver, Default::default()).expect("auth state"),
    );
    let state = FrontDoorState::new(backend, BackendState::Down, auth);
    let table = RouteTable::new(families, &BTreeMap::new(), &state);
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

async fn body_of(door: &FrontDoor, request: Request<Body>) -> String {
    let peer: SocketAddr = "127.0.0.1:4000".parse().expect("loopback peer");
    let response = door.handle(request, peer, false).await;
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    String::from_utf8_lossy(&bytes).into_owned()
}

const CLASS_B_COOKIE: &str = "gobby_session=browser-testing.payload.signature";

#[tokio::test]
async fn a_class_b_cookie_on_a_route_table_entry_reaches_python() {
    let (backend, seen) = recording_backend().await;
    let table = TableFamily::leak(
        "class_b_table",
        &["/class-b-table"],
        "/class-b-table/item",
        RouteBackend::Native,
    );
    let compare = TableFamily::leak(
        "class_b_compare",
        &["/class-b-compare"],
        "/class-b-compare/item",
        RouteBackend::Compare,
    );
    let door = door(backend, None, &[table, compare]);
    let cases: [(Method, &str, &str, &str); 7] = [
        (
            Method::GET,
            "/class-b-table/item",
            CLASS_B_COOKIE,
            "backend",
        ),
        (
            Method::POST,
            "/class-b-table/item",
            CLASS_B_COOKIE,
            "backend",
        ),
        (
            Method::GET,
            "/class-b-compare/item",
            CLASS_B_COOKIE,
            "backend",
        ),
        // A Python-owned GET the allowlist admits stays Python's.
        (Method::GET, "/python-owned/page", CLASS_B_COOKIE, "backend"),
        (
            Method::GET,
            "/class-b-table/item",
            "gobby_session=class-a; gobby_session=browser-testing.payload.signature",
            "backend",
        ),
        (
            Method::GET,
            "/class-b-table/item",
            "gobby_session=browser-testing.payload.signature; gobby_session=class-a",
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
    assert_eq!(seen.lock().expect("backend record").len(), 5);
}

#[tokio::test]
async fn a_class_b_cookie_is_declined_in_every_claim_phase_but_internal_claims() {
    let (backend, seen) = recording_backend().await;
    let family = ClaimFamily::leak();
    let door = door(backend, None, &[family]);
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
            request(Method::GET, path, &[("cookie", CLASS_B_COOKIE)]),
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
    let forwarded: Vec<String> = seen
        .lock()
        .expect("backend record")
        .iter()
        .map(|(path, _)| path.clone())
        .collect();
    assert_eq!(
        forwarded,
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
    let table = TableFamily::leak(
        "class_b_table",
        &["/class-b-table"],
        "/class-b-table/item",
        RouteBackend::Native,
    );
    let claims_family = ClaimFamily::leak();
    let door = door(backend, Some(Arc::new(AnyKey)), &[table, claims_family]);
    let bearer = format!("Bearer {}", api_key_format::generate());
    let forged_cookie = format!("gobby_session={FORGED}");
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
    let forwarded = seen.lock().expect("backend record").clone();
    assert_eq!(
        forwarded,
        [
            (
                "/class-b-table/item".to_owned(),
                Some(forged_cookie.clone())
            ),
            (
                "/class-b/after-authenticated".to_owned(),
                Some(forged_cookie)
            ),
        ]
    );
}
