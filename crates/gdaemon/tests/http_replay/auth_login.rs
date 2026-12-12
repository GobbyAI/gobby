//! The recorded `POST /api/auth/login` cases (`tests/contracts/v3/auth_login_*.json`) replayed
//! through the front door against native login, by the differential tripwire: the proxy leg
//! answers the recording, the native leg's proxy target is a tripwire, and a request that
//! reaches it is a fall-through, never a match.
//!
//! The auth route family is not registered yet, so each case is served by a test family named
//! `auth` that routes the one login path to native login over its own run database and limiter.
//! The planted user's hash verifies the corpus password literal `@test_user_password@` under a
//! cheap stand-in derivation, so no leg spends Argon2id time against the leg timeout. A case's
//! seed steps run first through a native listener over the same family. Python's recorder wrote
//! the cookie token as `@redacted:session_cookie@`, a place the shared declarations do not
//! name for this route, so the native token is checked as a fresh 64-character hex token and
//! the cookie value is then masked on both legs.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::Extension;
use axum::http::HeaderMap;
use axum::routing::post;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::database_concurrency::MIN_EXECUTOR_WORKERS;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_daemon::auth_family::limiter::{KeyConfig, LoginLimiter, MonotonicClock};
use gobby_daemon::auth_family::login::Login;
use gobby_daemon::auth_family::password::{DIGEST_LEN, PasswordKdf};
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::browser_testing::ObservedPeer;
use gobby_daemon::ui_serving::config::UiSettings;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use super::backend::{Backends, start_listener_task, stub_target_task};
use super::corpus::{Case, parse_case};
use super::differential::{Extras, Verdict, run_differential, run_leg};
use super::open_window;
use super::platform_http::{COOKIE_KEY, case_target, send_case};
use crate::fixture_database::ready_database;

const CASE_PREFIX: &str = "auth_login_";
/// The five recorded login cases.
const RECORDED_CASES: usize = 5;
const USER: &str = "54000000-0000-4000-8000-000000000001";
/// The corpus user and its password literal (`tests/contracts/recorder_v3_seeds.py:571`).
const EMAIL: &str = "test-user@gobby.local";
const PASSWORD: &str = "@test_user_password@";
const SALT: &[u8] = b"gobby-replay-salt";
/// The mask the cookie value takes on both legs.
const COOKIE_VALUE: &str = "/response/session_cookie/value";

/// sha256 over the salt and the password, in place of Argon2id.
struct StandInKdf;

fn stand_in_digest(password: &[u8], salt: &[u8]) -> [u8; DIGEST_LEN] {
    let mut digest = Sha256::new();
    digest.update(salt);
    digest.update(password);
    digest.finalize().into()
}

impl PasswordKdf for StandInKdf {
    fn derive(&self, password: &[u8], salt: &[u8]) -> [u8; DIGEST_LEN] {
        stand_in_digest(password, salt)
    }
}

/// A clock that never moves, so a locked case's `Retry-After` is the whole lock.
struct FrozenClock(Instant);

impl MonotonicClock for FrozenClock {
    fn now(&self) -> Instant {
        self.0
    }
}

/// The test family: `auth`, serving `POST /api/auth/login` natively and nothing else.
struct LoginFamily {
    login: Arc<Login<StandInKdf, FrozenClock>>,
    settings: Arc<UiSettings>,
}

impl RouteFamily<FrontDoorState> for LoginFamily {
    fn name(&self) -> &'static str {
        "auth"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/auth"]
    }

    fn router(&self) -> Router<FrontDoorState> {
        let login = Arc::clone(&self.login);
        let settings = Arc::clone(&self.settings);
        Router::new().route(
            "/api/auth/login",
            post(
                move |Extension(ObservedPeer(peer)): Extension<ObservedPeer>,
                      headers: HeaderMap,
                      body: Body| {
                    let login = Arc::clone(&login);
                    let settings = Arc::clone(&settings);
                    async move {
                        let config = KeyConfig {
                            settings: &settings,
                            bind_host: "127.0.0.1",
                        };
                        login
                            .serve(Some(peer.ip()), Some(config), &headers, body)
                            .await
                    }
                },
            ),
        )
    }
}

fn v3_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/v3")
}

/// Every recorded login case, as written and as loaded, by name.
fn login_cases() -> Vec<(Value, Case)> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(v3_dir())
        .expect("read the v3 corpus")
        .map(|entry| entry.expect("a corpus entry").path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(CASE_PREFIX) && name.ends_with(".json"))
        })
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let text = std::fs::read_to_string(&path).expect("read a login case");
            let raw: Value = serde_json::from_str(&text).expect("a JSON case");
            let case = parse_case(&raw).expect("the login case loads");
            (raw, case)
        })
        .collect()
}

/// A canonical Argon2id encoding of `password` under the stand-in derivation.
fn stand_in_hash(password: &str) -> String {
    format!(
        "$argon2id$v=19$m=65536,t=3,p=4${}${}",
        STANDARD_NO_PAD.encode(SALT),
        STANDARD_NO_PAD.encode(stand_in_digest(password.as_bytes(), SALT))
    )
}

/// A fresh test family over `pool`, with verification permits sized as the smallest executor
/// the resolver admits and a limiter of its own, leaked for the registry slice.
fn family(pool: &Arc<Pool>) -> &'static LoginFamily {
    Box::leak(Box::new(LoginFamily {
        login: Arc::new(Login::new(
            Some(Arc::clone(pool)),
            Arc::new(Semaphore::new(MIN_EXECUTOR_WORKERS as usize)),
            Arc::new(LoginLimiter::with_clock(FrozenClock(Instant::now()))),
            Arc::new(StandInKdf),
        )),
        settings: Arc::new(UiSettings::from_values(&Map::new())),
    }))
}

/// Run each seed step of `raw` through a native listener over `family`, checking its
/// recorded status, with a tripwire as the proxy target.
async fn run_seeds(raw: &Value, case: &Case, family: &'static LoginFamily) {
    let Some(seeds) = raw.get("seed").and_then(Value::as_array) else {
        return;
    };
    let home = tempfile::tempdir().expect("seed home");
    let (tripwire, reached, tripwire_task) = stub_target_task().await;
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [family];
    let (addr, listener) = start_listener_task(
        &families,
        &Backends::new([("auth", RouteBackend::Native)]),
        tripwire,
        home.path(),
    )
    .await;
    for (index, seed) in seeds.iter().enumerate() {
        let step = &seed["http"];
        let request = json!({
            "method": step["method"],
            "path": step["path"],
            "query": {},
            "headers": {},
            "body": step["body"],
        });
        let observed = send_case(addr, &request, case)
            .await
            .unwrap_or_else(|error| panic!("{} seed {index}: {error}", case.name));
        assert_eq!(
            observed["status"], step["expected_status"],
            "{} seed {index}: {observed}",
            case.name
        );
    }
    listener.abort();
    tripwire_task.abort();
    assert!(
        reached.lock().expect("tripwire").is_empty(),
        "{}: a seed step reached Python",
        case.name
    );
}

/// The recorded login cases replay through native login with no request reaching Python:
/// 200 with the session cookie, with and without remember-me, 401 for an unknown email and
/// a wrong password, and 429 with `Retry-After: 60` after five recorded failures
/// (`src/gobby/servers/routes/auth.py:124-179`).
#[test]
fn recorded_login_cases_replay_natively() {
    let cases = login_cases();
    assert_eq!(cases.len(), RECORDED_CASES, "the recorded login cases");
    let Some(run) = ready_database() else {
        return;
    };
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash) \
             VALUES ($1::text::uuid, $2, 'Corpus', $3)",
            &[&USER, &EMAIL, &stand_in_hash(PASSWORD)],
        )
        .expect("insert the corpus user");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let verdicts = runtime.block_on(async {
        let pool = Arc::new(
            Pool::build(
                run.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-auth-login-replay".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .expect("a run database pool"),
        );
        let mut verdicts = Vec::new();
        for (raw, case) in &cases {
            let first = family(&pool);
            run_seeds(raw, case, first).await;
            let recorded = case.response.clone().expect("a recorded response");
            let target = case_target(case, &recorded).await;
            let home = tempfile::tempdir().expect("home");
            let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [first];

            // The native leg alone first, to check the token it sets.
            let (tripwire, reached, tripwire_task) = stub_target_task().await;
            let native = run_leg(
                case,
                &families,
                RouteBackend::Native,
                tripwire,
                home.path(),
                Extras::default(),
            )
            .await
            .unwrap_or_else(|error| panic!("{}: native leg: {error}", case.name));
            tripwire_task.abort();
            assert!(
                reached.lock().expect("tripwire").is_empty(),
                "{}: the native leg reached Python",
                case.name
            );
            assert_eq!(
                native.response["status"], recorded["status"],
                "{}: {}",
                case.name, native.response
            );
            let mut masked = case.clone();
            if recorded.get(COOKIE_KEY).is_some() {
                let token = native.response[COOKIE_KEY]["value"]
                    .as_str()
                    .unwrap_or_else(|| panic!("{}: no session cookie", case.name));
                assert!(
                    token.len() == 64
                        && token
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
                    "{}: token {token:?}",
                    case.name
                );
                masked
                    .mask
                    .as_array_mut()
                    .expect("a mask list")
                    .push(json!(COOKIE_VALUE));
            }
            // The full differential, on a fresh family whose limiter holds the same seeds.
            let second = family(&pool);
            run_seeds(raw, case, second).await;
            let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [second];
            let verdict = run_differential(
                &masked,
                &families,
                target.addr,
                home.path(),
                &open_window(),
                Extras::default(),
                Extras::default(),
            )
            .await
            .unwrap_or_else(|error| panic!("{}: differential: {error}", case.name));
            verdicts.push((case.name.clone(), verdict));
            target.stop().await.expect("the recorded target closes");
        }
        verdicts
    });
    drop(runtime);
    let expected: Vec<(String, Verdict)> = cases
        .iter()
        .map(|(_, case)| (case.name.clone(), Verdict::Match))
        .collect();
    assert_eq!(verdicts, expected);
}
