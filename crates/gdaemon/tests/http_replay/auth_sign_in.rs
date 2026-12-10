//! The recorded `POST /api/auth/sign-in-link` cases (`tests/contracts/v3/auth_sign_in_link_*.json`
//! and `callers_*sign_in_link*.json`) replayed through the real front door against the native
//! mint, with a backend nothing listens on: a request forwarded to Python could only fail.
//!
//! The auth route family is not registered yet, so each case is served by a test family that
//! routes the one path to the native mint over one run database. That database holds the
//! recordings' principals: a signed-in user, the machine it owns, a live and an ended session and
//! a running and a finished agent run. The corpus requests carry no credential headers; each
//! case's `credential` names the recipe (`tests/contracts/recorder_v3_credentials.py`). An
//! operator's API key is resolved and stamped by the front door, and the family reads that stamp,
//! which no client can write.
//!
//! The recordings replace the one-use link with `@redacted:sign_in_url@`, so the replay checks
//! the link's form before it makes the same replacement.
//!
//! `auth_sign_in_link_browser` presents a class B cookie. Under the default class B owner the
//! front door declines it to Python before any family runs, so it is replayed with the class B
//! owner tests through real dispatch, not here.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request};
use axum::routing::post;
use gobby_core::api_key_format;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_daemon::auth_family::limiter::SystemClock;
use gobby_daemon::auth_family::sign_in::{SignIn, SignInLinks, SignInRequest};
use gobby_daemon::front_door::admission::agent::HubAgentAuthority;
use gobby_daemon::front_door::admission::cookie::{SessionCookieVerifier, token_hash};
use gobby_daemon::front_door::auth::{AuthState, KeyIdentity, KeyResolver, ResolveFuture};
use gobby_daemon::front_door::browser_testing::ObservedPeer;
use gobby_daemon::front_door::health::BackendState;
use gobby_daemon::front_door::routes::RouteTable;
use gobby_daemon::front_door::{FrontDoor, FrontDoorState};
use gobby_test_support::credentials::{
    AgentTokenClaims, mint_agent_token, mint_session_token, write_capability_signing_key,
};
use http_body_util::BodyExt;
use serde_json::{Value, json};

use super::corpus::{self, Case};
use crate::fixture_database::ready_database;

const LEDGER_KEY: &str = "HTTP POST /api/auth/sign-in-link";
const PATH: &str = "/api/auth/sign-in-link";
/// The class B case, replayed with the class B owner tests instead.
const CLASS_B_CASE: &str = "auth_sign_in_link_browser";
/// The recorded cases replayed here: three of the auth corpus and six of the callers corpus.
const REPLAYED_CASES: usize = 9;

/// A backend address nothing listens on.
const DEAD_BACKEND: &str = "127.0.0.1:9";
/// The loopback peer every recorded request arrives from.
const PEER: &str = "127.0.0.1:4100";
/// A five-digit port, as the recordings' daemon had: `auth_sign_in_link_operator` records the
/// body's length.
const HOST: &str = "127.0.0.1:60887";
/// The origin the recorder sends with every cookie (`recorder_v3_credentials.py:118`).
const ALLOWED_ORIGIN: &str = "http://localhost:5173";
const REDACTED_URL: &str = "@redacted:sign_in_url@";
const FRONT_DOOR_SECRET: &str = "sign-in-replay-front-door-secret";
const SIGNING_KEY: [u8; 32] = [0x5b; 32];
const API_KEY_SEED: [u8; 32] = [0x2c; 32];
const COOKIE: &str = "sign-in-replay-cookie";

const USER: &str = "59000000-0000-4000-8000-000000000001";
const MACHINE: &str = "59100000-0000-4000-8000-000000000001";
const PROJECT: &str = "59200000-0000-4000-8000-000000000001";
const LIVE_SESSION: &str = "59300000-0000-4000-8000-000000000001";
const ENDED_SESSION: &str = "59300000-0000-4000-8000-000000000002";
const LIVE_RUN: &str = "59400000-0000-4000-8000-000000000001";
const DONE_RUN: &str = "59400000-0000-4000-8000-000000000002";
const KEY_ID: &str = "59500000-0000-4000-8000-000000000001";

/// The test family: the native mint and nothing else.
struct SignInFamily {
    routes: Arc<SignIn>,
}

impl RouteFamily<FrontDoorState> for SignInFamily {
    fn name(&self) -> &'static str {
        "auth"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/auth"]
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }

    fn router(&self) -> Router<FrontDoorState> {
        let routes = Arc::clone(&self.routes);
        Router::new().route(
            PATH,
            post(move |request: Request<Body>| {
                let routes = Arc::clone(&routes);
                async move {
                    let headers = request.headers();
                    let stamp = stamp(headers);
                    routes
                        .mint(SignInRequest {
                            headers,
                            stamp: stamp.as_ref(),
                            peer: request
                                .extensions()
                                .get::<ObservedPeer>()
                                .map(|ObservedPeer(peer)| peer.ip()),
                            local: None,
                            https: headers.get("x-forwarded-proto")
                                == Some(&HeaderValue::from_static("https")),
                        })
                        .await
                }
            }),
        )
    }
}

/// The identity the front door stamped, if it resolved an API key.
fn stamp(headers: &HeaderMap) -> Option<KeyIdentity> {
    let value = |name: &str| {
        headers
            .get(name)
            .map(|value| value.to_str().expect("an ASCII stamp").to_owned())
    };
    Some(KeyIdentity {
        user_id: value("x-gobby-user-id")?,
        machine_id: value("x-gobby-machine-id")?,
        key_id: value("x-gobby-key-id")?,
    })
}

/// Resolves the replay's one API key to the recorded operator.
struct OneKey;

impl KeyResolver for OneKey {
    fn resolve<'a>(&'a self, key_hash: &'a str) -> ResolveFuture<'a> {
        let known = key_hash == api_key_format::hash(&api_key_format::encode(&API_KEY_SEED));
        Box::pin(async move {
            Ok(known.then(|| KeyIdentity {
                user_id: USER.to_owned(),
                machine_id: MACHINE.to_owned(),
                key_id: KEY_ID.to_owned(),
            }))
        })
    }
}

fn v3_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/v3")
}

/// The recorded cases of the route but the class B one, each with its credential.
fn recorded_cases() -> Vec<(Case, String)> {
    corpus::load_manifest(&v3_dir().join("manifest.json"))
        .expect("the v3 manifest")
        .into_iter()
        .filter(|case| case.ledger_key.as_deref() == Some(LEDGER_KEY) && case.name != CLASS_B_CASE)
        .map(|case| {
            let text = std::fs::read_to_string(v3_dir().join(format!("{}.json", case.name)))
                .expect("read a case");
            let raw: Value = serde_json::from_str(&text).expect("a JSON case");
            let credential = raw["credential"].as_str().expect("a recorded credential");
            (case, credential.to_owned())
        })
        .collect()
}

/// The recordings' principals, with the cookie's session row.
fn plant_recording(client: &mut postgres::Client) {
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash) \
                 VALUES ('{USER}', 'replay-sign-in@example.test', 'Corpus', 'unused'); \
             INSERT INTO machines (id, owner_user_id) VALUES ('{MACHINE}', '{USER}'); \
             INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'replay-sign-in'); \
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, \
                                   seq_num) VALUES \
                 ('{LIVE_SESSION}', 'replay-live', '{MACHINE}', 'test', '{PROJECT}', 'active', \
                  1), \
                 ('{ENDED_SESSION}', 'replay-ended', '{MACHINE}', 'test', '{PROJECT}', \
                  'expired', 2); \
             INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, status) \
                 VALUES \
                 ('{LIVE_RUN}', '{MACHINE}', '{LIVE_SESSION}', 'claude', 'fixture', 'running'), \
                 ('{DONE_RUN}', '{MACHINE}', '{LIVE_SESSION}', 'claude', 'fixture', 'completed'); \
             INSERT INTO auth_sessions (id, user_id, token_hash, expires_at) \
                 VALUES (gen_random_uuid(), '{USER}', '{}', now() + interval '1 hour');",
            token_hash(COOKIE)
        ))
        .expect("plant the recording's rows");
}

fn now_seconds() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after the epoch");
    i64::try_from(elapsed.as_secs()).expect("the clock fits in an i64")
}

fn run_bearer(run: &str) -> String {
    let now = now_seconds();
    let token = mint_agent_token(
        &SIGNING_KEY,
        &AgentTokenClaims {
            session_id: LIVE_SESSION,
            project_id: PROJECT,
            machine_id: MACHINE,
            iat: now,
            exp: now + 3600,
            agent_run_id: Some(run),
            managed_execution_id: None,
            kind: Some("agent_run"),
        },
    );
    format!("Bearer {token}")
}

/// The headers a recorded credential's recipe sends.
fn credential_headers(credential: &str) -> Vec<(&'static str, String)> {
    let session = |id: &str| {
        let token = mint_session_token(&SIGNING_KEY, id, PROJECT, MACHINE, now_seconds(), 3600);
        vec![
            ("authorization", format!("Bearer {token}")),
            ("x-gobby-session-id", id.to_owned()),
            ("x-gobby-project-id", PROJECT.to_owned()),
        ]
    };
    let run = |id: &str| {
        vec![
            ("authorization", run_bearer(id)),
            ("x-gobby-session-id", LIVE_SESSION.to_owned()),
            ("x-gobby-agent-run-id", id.to_owned()),
        ]
    };
    let bound = |mut headers: Vec<(&'static str, String)>| {
        headers.push(("x-gobby-project-id", PROJECT.to_owned()));
        headers
    };
    match credential {
        // The recordings' label for a resolved API key.
        "operator" => vec![(
            "authorization",
            format!("Bearer {}", api_key_format::encode(&API_KEY_SEED)),
        )],
        "cookie:holder" => vec![
            ("cookie", format!("gobby_session={COOKIE}")),
            ("origin", ALLOWED_ORIGIN.to_owned()),
        ],
        "session:live" => session(LIVE_SESSION),
        "session:ended" => session(ENDED_SESSION),
        "agent_run:live" => bound(run(LIVE_RUN)),
        "agent_run:done" => bound(run(DONE_RUN)),
        "agent_run_unbound:live" => run(LIVE_RUN),
        other => panic!("no recipe for credential {other}"),
    }
}

/// The recorded request on the wire: the replay's `Host`, the credential's headers, then the
/// recording's own.
fn wire_request(case: &Case, credential: &str) -> Request<Body> {
    let recorded = case.request.as_ref().expect("a recorded request");
    assert_eq!(
        (&recorded["method"], &recorded["path"], &recorded["body"]),
        (&json!("POST"), &json!(PATH), &Value::Null),
        "{}",
        case.name
    );
    let mut request = Request::post(PATH).body(Body::empty()).expect("a request");
    let headers = request.headers_mut();
    headers.insert("host", HeaderValue::from_static(HOST));
    let recorded_headers = recorded["headers"].as_object().expect("recorded headers");
    for (name, value) in credential_headers(credential)
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .chain(recorded_headers.iter().map(|(name, value)| {
            (
                name.as_str(),
                value.as_str().expect("a recorded header is text"),
            )
        }))
    {
        headers.insert(
            HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
            HeaderValue::from_str(value).expect("a header value"),
        );
    }
    request
}

/// `body` with the one-use link replaced as the recorder replaces it, once it has the form of a
/// link on `HOST` around a `token_urlsafe(32)` token
/// (`src/gobby/servers/routes/browser_sign_in.py:135`, `:162-165`).
fn redacted(mut body: Value) -> Value {
    let token = body["url"]
        .as_str()
        .and_then(|url| url.strip_prefix(&format!("http://{HOST}/api/auth/sign-in?token=")));
    if token.is_some_and(|token| {
        token.len() == 43
            && token
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    }) {
        body["url"] = json!(REDACTED_URL);
    }
    body
}

/// The parts of a recorded answer the replay compares. `content-length` is compared with the
/// body's own length where the recording kept it.
fn recorded_answer(case: &Case) -> Value {
    let response = case.response.as_ref().expect("a recorded response");
    json!({
        "status": response["status"],
        "cache-control": response["headers"]["cache-control"],
        "content-type": response["headers"]["content-type"],
        // The callers recordings keep no `referrer-policy`.
        "referrer-policy": response["headers"].get("referrer-policy"),
        "length": response["headers"].get("content-length"),
        "set-cookie": response["headers"].get("set-cookie"),
        "body": response["body"],
    })
}

/// Send one case through the front door and read what [`recorded_answer`] reads.
async fn replay(door: &FrontDoor, case: &Case, credential: &str) -> Value {
    let peer: SocketAddr = PEER.parse().expect("the peer address");
    let (parts, body) = door
        .handle(wire_request(case, credential), peer, false)
        .await
        .into_parts();
    let bytes = body.collect().await.expect("a response body").to_bytes();
    let header = |name: &str| {
        parts
            .headers
            .get(name)
            .map(|value| value.to_str().expect("an ASCII header").to_owned())
    };
    let recorded = &case.response.as_ref().expect("a recorded response")["headers"];
    let kept = |name: &str, value: Option<String>| recorded.get(name).and(value);
    json!({
        "status": parts.status.as_u16(),
        "cache-control": header("cache-control"),
        "content-type": header("content-type"),
        "referrer-policy": kept("referrer-policy", header("referrer-policy")),
        "length": kept("content-length", Some(bytes.len().to_string())),
        "set-cookie": header("set-cookie"),
        "body": serde_json::from_slice(&bytes).map_or_else(
            |_| json!(String::from_utf8_lossy(&bytes)),
            redacted,
        ),
    })
}

/// The front door over `family` alone, admitting callers from the run database.
fn door(family: &'static SignInFamily, home: &Path, pool: &Arc<Pool>) -> FrontDoor {
    let auth = AuthState::new(
        FRONT_DOOR_SECRET.to_owned(),
        Some(Arc::new(OneKey)),
        PathBuf::new(),
    )
    .expect("auth state");
    let state = FrontDoorState::new(
        DEAD_BACKEND.parse().expect("the dead backend address"),
        BackendState::Down,
        Arc::new(auth),
    )
    .with_credential_home(home.to_path_buf())
    .with_session_cookies(Arc::new(SessionCookieVerifier::new(Arc::clone(pool))))
    .with_agent_authority(Arc::new(HubAgentAuthority::new(Arc::clone(pool))));
    let table = RouteTable::new(&[family], &BTreeMap::new(), &state);
    FrontDoor::new(state, table)
}

/// The recorded mints replay through the native route with no request reaching Python: a live
/// run, a live session and the operator's key each get a link, an ended run or session and an
/// unbound run have no principal, and a foreign origin, the web UI's development one included,
/// is refused (`src/gobby/servers/routes/browser_sign_in.py:121-165`).
#[test]
fn recorded_sign_in_link_cases_replay_natively() {
    let cases = recorded_cases();
    assert_eq!(cases.len(), REPLAYED_CASES, "the recorded cases");
    let Some(run) = ready_database() else {
        return;
    };
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    plant_recording(&mut client);
    let home = tempfile::tempdir().expect("home");
    write_capability_signing_key(home.path(), &SIGNING_KEY).expect("write the signing key");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let observed: Vec<(String, Value)> = runtime.block_on(async {
        let pool = Arc::new(
            Pool::build(
                run.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-auth-sign-in-replay".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .expect("a run database pool"),
        );
        let family: &'static SignInFamily = Box::leak(Box::new(SignInFamily {
            routes: Arc::new(SignIn::new(
                Some(Arc::clone(&pool)),
                Arc::new(SignInLinks::with_clock(SystemClock)),
                home.path().to_path_buf(),
                MACHINE.to_owned(),
            )),
        }));
        let door = door(family, home.path(), &pool);
        let mut observed = Vec::new();
        for (case, credential) in &cases {
            observed.push((case.name.clone(), replay(&door, case, credential).await));
        }
        observed
    });
    let expected: Vec<(String, Value)> = cases
        .iter()
        .map(|(case, _)| (case.name.clone(), recorded_answer(case)))
        .collect();
    assert_eq!(observed, expected);
}
