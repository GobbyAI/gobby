//! The recorded `POST /api/auth/keys/bootstrap` cases
//! (`tests/contracts/v3/auth_keys_bootstrap_*.json`) replayed through the front door against
//! native bootstrap, by the differential tripwire: the proxy leg answers the recording, the
//! native leg's proxy target is a tripwire, and a request that reaches it is a fall-through,
//! never a match.
//!
//! The auth route family is not registered yet, so each case is served by a test family named
//! `auth` that routes the one bootstrap path to native bootstrap over one run database, with a
//! limiter of its own per case. That database holds the recording's user, whose id the issued
//! body echoes, and the fixed id of the foreign-machine case's second user. The user's hash
//! verifies the corpus password literal `@test_user_password@` under a cheap stand-in
//! derivation, so no leg spends Argon2id time against the leg timeout. A case's SQL seeds run
//! as written, then its HTTP seed steps run through a native listener over the case's family.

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
use gobby_daemon::auth_family::bootstrap::Bootstrap;
use gobby_daemon::auth_family::limiter::{KeyConfig, LoginLimiter, MonotonicClock};
use gobby_daemon::auth_family::password::{DIGEST_LEN, PasswordKdf};
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::browser_testing::ObservedPeer;
use gobby_daemon::ui_serving::config::UiSettings;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;

use super::backend::{Backends, start_listener_task, stub_target_task};
use super::corpus::{Case, parse_case};
use super::differential::{Extras, Verdict, run_differential};
use super::platform_http::{case_target, send_case};
use super::{expanded, open_window};
use crate::fixture_database::ready_database;

const CASE_PREFIX: &str = "auth_keys_bootstrap_";
/// The five recorded bootstrap cases.
const RECORDED_CASES: usize = 5;
/// The recording's user, whose id the issued body echoes
/// (`tests/contracts/v3/auth_keys_bootstrap_password.json`), and its password literal
/// (`tests/contracts/recorder_v3_seeds.py:571`).
const HOLDER: &str = "20000000-0000-4000-8000-000000000001";
const EMAIL: &str = "test-user@gobby.local";
const PASSWORD: &str = "@test_user_password@";
/// The fixed id of the foreign-machine case's user principal labelled `other`
/// (`tests/contracts/v3/seeds/auth_keys_bootstrap_foreign_machine.sql`).
const OTHER_USER: &str = "a876cc10-0146-51f7-90dd-8f20afa2cdc9";
const SALT: &[u8] = b"gobby-replay-salt";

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

/// The test family: `auth`, serving `POST /api/auth/keys/bootstrap` natively and nothing else.
struct BootstrapFamily {
    bootstrap: Arc<Bootstrap<StandInKdf, FrozenClock>>,
    settings: Arc<UiSettings>,
}

impl RouteFamily<FrontDoorState> for BootstrapFamily {
    fn name(&self) -> &'static str {
        "auth"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/auth"]
    }

    fn router(&self) -> Router<FrontDoorState> {
        let bootstrap = Arc::clone(&self.bootstrap);
        let settings = Arc::clone(&self.settings);
        Router::new().route(
            "/api/auth/keys/bootstrap",
            post(
                move |Extension(ObservedPeer(peer)): Extension<ObservedPeer>,
                      headers: HeaderMap,
                      body: Body| {
                    let bootstrap = Arc::clone(&bootstrap);
                    let settings = Arc::clone(&settings);
                    async move {
                        let config = KeyConfig {
                            settings: &settings,
                            bind_host: "127.0.0.1",
                        };
                        bootstrap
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

/// Every recorded bootstrap case, as written and as loaded, by name.
fn bootstrap_cases() -> Vec<(Value, Case)> {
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
            let text = std::fs::read_to_string(&path).expect("read a bootstrap case");
            let raw: Value = serde_json::from_str(&text).expect("a JSON case");
            let case = parse_case(&raw).expect("the bootstrap case loads");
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
fn family(pool: &Arc<Pool>) -> &'static BootstrapFamily {
    Box::leak(Box::new(BootstrapFamily {
        bootstrap: Arc::new(Bootstrap::new(
            Some(Arc::clone(pool)),
            Arc::new(Semaphore::new(MIN_EXECUTOR_WORKERS as usize)),
            Arc::new(LoginLimiter::with_clock(FrozenClock(Instant::now()))),
            Arc::new(StandInKdf),
        )),
        settings: Arc::new(UiSettings::from_values(&Map::new())),
    }))
}

/// Run each SQL seed of `raw` as written.
fn run_sql_seeds(client: &mut postgres::Client, raw: &Value) {
    for seed in raw["seed"].as_array().into_iter().flatten() {
        if let Some(file) = seed["sql"].as_str() {
            let sql =
                std::fs::read_to_string(v3_dir().join("seeds").join(file)).expect("read a seed");
            client.batch_execute(&sql).expect("run a seed");
        }
    }
}

/// Run each HTTP seed step of `raw` through a native listener over `family`, with a tripwire
/// as the proxy target: each step whose status differs from its recorded one, or a step that
/// reached Python, as one line.
async fn run_http_seeds(raw: &Value, case: &Case, family: &'static BootstrapFamily) -> Vec<String> {
    let steps: Vec<&Value> = raw["seed"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|seed| seed.get("http"))
        .collect();
    let mut problems = Vec::new();
    if steps.is_empty() {
        return problems;
    }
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
    for (index, step) in steps.into_iter().enumerate() {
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
        if observed["status"] != step["expected_status"] {
            problems.push(format!(
                "seed {index}: status {} for recorded {}",
                observed["status"], step["expected_status"]
            ));
        }
    }
    listener.abort();
    tripwire_task.abort();
    if !reached.lock().expect("tripwire").is_empty() {
        problems.push("a seed step reached Python".to_owned());
    }
    problems
}

/// The owner of the case's machine and the keys bound to it after the case.
fn machine_state(client: &mut postgres::Client, raw: &Value) -> (Option<String>, i64) {
    let machine = raw["request"]["body"]["machine_id"]
        .as_str()
        .expect("a recorded machine id");
    let owner = client
        .query_opt(
            "SELECT owner_user_id::text FROM machines WHERE id = $1::text::uuid",
            &[&machine],
        )
        .expect("read the case's machine")
        .map(|row| row.get(0));
    let keys = client
        .query_one(
            "SELECT count(*) FROM api_keys WHERE machine_id = $1::text::uuid",
            &[&machine],
        )
        .expect("count the case's keys")
        .get(0);
    (owner, keys)
}

/// What each case leaves on its machine: the issued case claims it for the holder with one key,
/// the foreign case leaves the second user's machine keyless, and the refused cases write no
/// machine row.
fn expected_state(name: &str) -> (Option<String>, i64) {
    match name {
        "auth_keys_bootstrap_password" => (Some(HOLDER.to_owned()), 1),
        "auth_keys_bootstrap_foreign_machine" => (Some(OTHER_USER.to_owned()), 0),
        _ => (None, 0),
    }
}

/// The recorded bootstrap cases replay through native bootstrap with no request reaching
/// Python: 200 with the issued key for the holder, 401 for a wrong password, 403 for a machine
/// the second user owns, 422 for a missing label, and 429 with `Retry-After: 60` after five
/// recorded failures (`src/gobby/servers/routes/api_keys.py:120-153`). Each case leaves its
/// machine as its outcome implies.
#[test]
fn recorded_bootstrap_cases_replay_natively() {
    let cases = bootstrap_cases();
    assert_eq!(cases.len(), RECORDED_CASES, "the recorded bootstrap cases");
    let Some(run) = ready_database() else {
        return;
    };
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    for (id, email, hash) in [
        (HOLDER, EMAIL, stand_in_hash(PASSWORD)),
        (
            OTHER_USER,
            "replay-bootstrap-other@example.test",
            "unused".to_owned(),
        ),
    ] {
        client
            .execute(
                "INSERT INTO users (id, email, name, password_hash) \
                 VALUES ($1::text::uuid, $2, 'Corpus', $3)",
                &[&id, &email, &hash],
            )
            .expect("insert a corpus user");
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let home = tempfile::tempdir().expect("home");
    let pool = Arc::new(runtime.block_on(async {
        Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-auth-bootstrap-replay".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a run database pool")
    }));

    let mut outcomes = Vec::new();
    let mut expected = Vec::new();
    for (raw, case) in &cases {
        run_sql_seeds(&mut client, raw);
        let case_family = family(&pool);
        let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [case_family];
        // The proxy leg serves the recording with each normalized token, such as the issued
        // key's `@uuid:1@`, re-expanded to a raw value its normalizer reads back.
        let window = open_window();
        let recorded = expanded(case.response.clone().expect("a recorded response"), &window);
        let outcome = runtime.block_on(async {
            let problems = run_http_seeds(raw, case, case_family).await;
            if !problems.is_empty() {
                return format!("seeds: {problems:?}");
            }
            let target = case_target(case, &recorded).await;
            let verdict = run_differential(
                case,
                &families,
                target.addr,
                home.path(),
                &window,
                Extras::default(),
                Extras::default(),
            )
            .await;
            target.stop().await.expect("the recorded target closes");
            match verdict {
                Ok(verdict) => format!("{verdict:?}"),
                Err(error) => format!("error: {error:?}"),
            }
        });
        outcomes.push((case.name.clone(), outcome, machine_state(&mut client, raw)));
        expected.push((
            case.name.clone(),
            format!("{:?}", Verdict::Match),
            expected_state(&case.name),
        ));
    }
    drop(runtime);
    assert_eq!(outcomes, expected);
}
