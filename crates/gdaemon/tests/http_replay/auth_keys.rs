//! The recorded `GET`, `POST` and `DELETE /api/auth/keys` cases
//! (`tests/contracts/v3/auth_keys_list_*.json`, `auth_keys_mint_*.json`,
//! `auth_keys_revoke_*.json`) replayed through the front door against the native key routes, by
//! the differential tripwire: the proxy leg answers the recording, the native leg's proxy target
//! is a tripwire, and a request that reaches it is a fall-through, never a match.
//!
//! The auth route family is not registered yet, so each case is served by a test family named
//! `auth` that routes the three key paths to the native key routes over one run database. That
//! database holds the recording's users and machine: the holder, the machine it owns, the
//! holder's `local daemon` key, and the fixed ids of each case's second user. Before each case
//! every other key is removed and the machine returns to the holder; the case's SQL seeds then
//! run as written. The corpus requests carry no credential headers; each case's `credential`
//! names the recipe, applied to both legs: a live session row for `cookie:holder`, a cookie no
//! row names for `cookie_revoked:holder`, `Authorization: Bearer callers-replay-garbage` for
//! `invalid:bearer_garbage`. No case presents a stamped key, so the family passes none.
//!
//! `auth_keys_revoke_browser` presents a class B cookie. Under the default class B owner the
//! front door declines it to Python before any family runs, so it is replayed with the class B
//! owner tests through real dispatch, not here.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Path;
use axum::http::HeaderMap;
use axum::routing::{delete, get};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_daemon::auth_family::keys::{KeyRequest, KeyRoutes};
use gobby_daemon::front_door::FrontDoorState;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::corpus::{Case, parse_case};
use super::differential::{Extras, Verdict, run_differential};
use super::platform_http::case_target;
use super::{expanded, open_window};
use crate::fixture_database::ready_database;

/// The recorded list, mint and revoke cases, the class B one included.
const RECORDED_CASES: usize = 13;
/// The class B case, replayed with the class B owner tests instead.
const CLASS_B_CASE: &str = "auth_keys_revoke_browser";
/// The recording's signed-in user and its machine (`tests/contracts/v3/auth_keys_mint_cookie.json`).
const HOLDER: &str = "20000000-0000-4000-8000-000000000001";
const MACHINE: &str = "21000000-0000-4000-8000-000000000002";
/// The fixed ids of the second users the seeds name
/// (`tests/contracts/v3/seeds/auth_keys_revoke_foreign_user_cookie.sql`,
/// `auth_keys_mint_foreign_machine_cookie.sql`).
const OTHER_USERS: [&str; 2] = [
    "0e0875f6-b842-5518-911b-ba465da71c08",
    "90b59702-7151-5a43-b72c-1bf19ebe4358",
];
/// The garbage bearer the recorder sent (`crates/gdaemon/tests/callers_replay.rs`).
const GARBAGE_BEARER: &str = "Bearer callers-replay-garbage";
const LOCAL_DAEMON_KEY: &str = "21200000-0000-4000-8000-000000000001";

/// The test family: `auth`, serving the three key routes natively and nothing else.
struct KeysFamily {
    routes: Arc<KeyRoutes>,
}

impl RouteFamily<FrontDoorState> for KeysFamily {
    fn name(&self) -> &'static str {
        "auth"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/auth"]
    }

    fn router(&self) -> Router<FrontDoorState> {
        let list = Arc::clone(&self.routes);
        let mint = Arc::clone(&self.routes);
        let revoke = Arc::clone(&self.routes);
        Router::new()
            .route(
                "/api/auth/keys",
                get(move |headers: HeaderMap| {
                    let routes = Arc::clone(&list);
                    async move {
                        routes
                            .list(KeyRequest {
                                headers: &headers,
                                stamp: None,
                            })
                            .await
                    }
                })
                .post(move |headers: HeaderMap, body: Body| {
                    let routes = Arc::clone(&mint);
                    async move {
                        routes
                            .mint(
                                KeyRequest {
                                    headers: &headers,
                                    stamp: None,
                                },
                                body,
                            )
                            .await
                    }
                }),
            )
            .route(
                "/api/auth/keys/{key_id}",
                delete(move |Path(key_id): Path<String>, headers: HeaderMap| {
                    let routes = Arc::clone(&revoke);
                    async move {
                        routes
                            .revoke(
                                KeyRequest {
                                    headers: &headers,
                                    stamp: None,
                                },
                                &key_id,
                            )
                            .await
                    }
                }),
            )
    }
}

fn v3_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/v3")
}

/// Every recorded list, mint and revoke case, as written and as loaded, by name.
fn recorded_cases() -> Vec<(Value, Case)> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(v3_dir())
        .expect("read the v3 corpus")
        .map(|entry| entry.expect("a corpus entry").path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    ["auth_keys_list_", "auth_keys_mint_", "auth_keys_revoke_"]
                        .iter()
                        .any(|prefix| name.starts_with(prefix))
                        && name.ends_with(".json")
                })
        })
        .collect();
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let text = std::fs::read_to_string(&path).expect("read a case");
            let raw: Value = serde_json::from_str(&text).expect("a JSON case");
            let case = parse_case(&raw).expect("the case loads");
            (raw, case)
        })
        .collect()
}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The recording's users, machine and `local daemon` key.
fn plant_recording(client: &mut postgres::Client) {
    for (index, id) in std::iter::once(HOLDER).chain(OTHER_USERS).enumerate() {
        client
            .execute(
                "INSERT INTO users (id, email, name, password_hash) \
                 VALUES ($1::text::uuid, $2, 'Corpus', 'unused')",
                &[&id, &format!("replay-keys-{index}@example.test")],
            )
            .expect("insert a corpus user");
    }
    client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1::text::uuid, $2::text::uuid)",
            &[&MACHINE, &HOLDER],
        )
        .expect("insert the corpus machine");
    client
        .execute(
            "INSERT INTO api_keys (id, user_id, machine_id, key_hash, key_hint, label, \
             last_used_at) VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, $4, 'lcl1', \
             'local daemon', now())",
            &[
                &LOCAL_DAEMON_KEY,
                &HOLDER,
                &MACHINE,
                &sha256_hex("local daemon"),
            ],
        )
        .expect("insert the local daemon key");
}

/// Return the database to the recording before a case, then run the case's SQL seeds.
fn seed_case(client: &mut postgres::Client, raw: &Value) {
    client
        .execute(
            "DELETE FROM api_keys WHERE id <> $1::text::uuid",
            &[&LOCAL_DAEMON_KEY],
        )
        .expect("remove the earlier cases' keys");
    client
        .execute(
            "UPDATE machines SET owner_user_id = $2::text::uuid WHERE id = $1::text::uuid",
            &[&MACHINE, &HOLDER],
        )
        .expect("return the machine to the holder");
    for seed in raw["seed"].as_array().into_iter().flatten() {
        if let Some(file) = seed["sql"].as_str() {
            let sql =
                std::fs::read_to_string(v3_dir().join("seeds").join(file)).expect("read a seed");
            client.batch_execute(&sql).expect("run a seed");
        }
    }
}

/// `(live, total)` key rows after a case.
fn key_counts(client: &mut postgres::Client) -> (i64, i64) {
    let row = client
        .query_one(
            "SELECT count(*) FILTER (WHERE revoked_at IS NULL), count(*) FROM api_keys",
            &[],
        )
        .expect("count keys");
    (row.get(0), row.get(1))
}

/// The `(live, total)` key rows each case leaves: the `local daemon` key, the case's seeded
/// keys, a minted key for the one successful mint, and one revocation for the one successful
/// revoke. The foreign user's key stays live.
fn expected_counts(name: &str) -> (i64, i64) {
    match name {
        "auth_keys_list_cookie" => (2, 3),
        "auth_keys_mint_cookie" => (2, 2),
        "auth_keys_revoke_cookie" => (1, 2),
        "auth_keys_revoke_foreign_user_cookie" => (2, 2),
        _ => (1, 1),
    }
}

/// The recorded key cases replay through the native key routes with no request reaching
/// Python: the holder's list with its revoked key, a mint bound to its machine, a foreign
/// machine's 403, the missing label's 422, the owner's revoke, 404 for an absent or foreign key,
/// and 401 `session_invalid`, `invalid_token` and `missing_auth`
/// (`src/gobby/servers/routes/api_keys.py:67-81`, `:155-187`). Each case leaves the key rows its
/// outcome implies, and the foreign user's key stays live.
#[test]
fn recorded_key_cases_replay_natively() {
    let cases = recorded_cases();
    assert_eq!(cases.len(), RECORDED_CASES, "the recorded cases");
    let Some(run) = ready_database() else {
        return;
    };
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    plant_recording(&mut client);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("a tokio runtime");
    let home = tempfile::tempdir().expect("home");
    let pool = runtime.block_on(async {
        Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-auth-keys-replay".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a run database pool")
    });
    let family: &'static KeysFamily = Box::leak(Box::new(KeysFamily {
        routes: Arc::new(KeyRoutes::new(Some(Arc::new(pool)), MACHINE.to_owned())),
    }));
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [family];

    let mut outcomes = Vec::new();
    let mut expected = Vec::new();
    for (index, (raw, case)) in cases.iter().enumerate() {
        if case.name == CLASS_B_CASE {
            continue;
        }
        seed_case(&mut client, raw);
        let token = format!("keys-replay-cookie-{index}");
        let header = match raw["credential"].as_str().expect("a recorded credential") {
            "none" => None,
            "cookie:holder" => {
                let id = uuid::Uuid::new_v4().to_string();
                client
                    .execute(
                        "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at, \
                         remember_me) VALUES ($1::text::uuid, $2::text::uuid, $3, \
                         now() + interval '1 hour', false)",
                        &[&id, &HOLDER, &sha256_hex(&token)],
                    )
                    .expect("plant the holder's session");
                Some(("cookie", format!("gobby_session={token}")))
            }
            "cookie_revoked:holder" => Some(("cookie", format!("gobby_session={token}"))),
            "invalid:bearer_garbage" => Some(("authorization", GARBAGE_BEARER.to_owned())),
            other => panic!("{}: no recipe for credential {other}", case.name),
        };
        let mut case = case.clone();
        if let Some((name, value)) = header {
            case.request.as_mut().expect("a request")["headers"][name] = json!(value);
        }
        // The proxy leg serves the recording with each normalized token, such as a minted
        // key's `@uuid:1@`, re-expanded to a raw value its normalizer reads back.
        let window = open_window();
        let recorded = expanded(case.response.clone().expect("a recorded response"), &window);
        let outcome = runtime.block_on(async {
            let target = case_target(&case, &recorded).await;
            let verdict = run_differential(
                &case,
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
        outcomes.push((case.name.clone(), outcome, key_counts(&mut client)));
        expected.push((
            case.name.clone(),
            format!("{:?}", Verdict::Match),
            expected_counts(&case.name),
        ));
    }
    drop(runtime);
    assert_eq!(outcomes, expected);
}
