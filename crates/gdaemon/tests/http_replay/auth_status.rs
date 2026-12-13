//! The recorded `GET /api/auth/status` and `POST /api/auth/logout` cases
//! (`tests/contracts/v3/auth_status_*.json`, `auth_logout_*.json`) replayed through the front
//! door against native status and logout, by the differential tripwire: the proxy leg answers
//! the recording, the native leg's proxy target is a tripwire, and a request that reaches it is a
//! fall-through, never a match.
//!
//! The auth route family is not registered yet, so each case is served by a test family named
//! `auth` that routes the two paths to native status and logout over a run database. The corpus
//! requests carry no credential headers; each case's `credential` names the recipe, which this
//! file applies to both legs: a live session row for `cookie:holder`, a cookie whose row a
//! logout removed for `cookie_revoked:holder`, a cookie no row ever named for
//! `invalid:cookie_unknown`, and `Authorization: Bearer callers-replay-garbage` for
//! `invalid:bearer_garbage`. No case presents a stamped key, so the family passes none.
//!
//! `auth_status_browser` presents a class B cookie. Under the default class B owner the front
//! door declines it to Python before any family runs, so it is replayed with the class B owner
//! tests through real dispatch, not here.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::Extension;
use axum::http::HeaderMap;
use axum::routing::{get, post};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::route_family::RouteFamily;
use gobby_daemon::auth_family::status::{StatusRequest, StatusRoutes};
use gobby_daemon::front_door::FrontDoorState;
use gobby_daemon::front_door::browser_testing::ObservedPeer;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::corpus::{Case, parse_case};
use super::differential::{Extras, Verdict, run_differential};
use super::open_window;
use super::platform_http::case_target;
use crate::fixture_database::ready_database;

/// The recorded status and logout cases, the class B one included.
const RECORDED_CASES: usize = 8;
/// The class B case, replayed with the class B owner tests instead.
const CLASS_B_CASE: &str = "auth_status_browser";
const USER: &str = "56000000-0000-4000-8000-000000000001";
/// The garbage bearer the recorder sent (`crates/gdaemon/tests/callers_replay.rs`).
const GARBAGE_BEARER: &str = "Bearer callers-replay-garbage";

/// The test family: `auth`, serving status and logout natively and nothing else.
struct StatusFamily {
    routes: Arc<StatusRoutes>,
}

impl RouteFamily<FrontDoorState> for StatusFamily {
    fn name(&self) -> &'static str {
        "auth"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/auth"]
    }

    fn router(&self) -> Router<FrontDoorState> {
        let status = Arc::clone(&self.routes);
        let logout = Arc::clone(&self.routes);
        Router::new()
            .route(
                "/api/auth/status",
                get(
                    move |Extension(ObservedPeer(peer)): Extension<ObservedPeer>,
                          headers: HeaderMap| {
                        let routes = Arc::clone(&status);
                        async move {
                            routes
                                .status(StatusRequest {
                                    headers: &headers,
                                    peer: Some(peer.ip()),
                                    stamped: false,
                                    class_b: false,
                                })
                                .await
                        }
                    },
                ),
            )
            .route(
                "/api/auth/logout",
                post(move |headers: HeaderMap| {
                    let routes = Arc::clone(&logout);
                    async move { routes.logout(&headers, None).await }
                }),
            )
    }
}

fn v3_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/contracts/v3")
}

/// Every recorded status and logout case, by name.
fn recorded_cases() -> Vec<Case> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(v3_dir())
        .expect("read the v3 corpus")
        .map(|entry| entry.expect("a corpus entry").path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    (name.starts_with("auth_status_") || name.starts_with("auth_logout_"))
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
            parse_case(&raw).expect("the case loads")
        })
        .collect()
}

fn sha256_hex(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The credential recorded for `case`, read from its file.
fn credential(case: &Case) -> String {
    let path = v3_dir().join(format!("{}.json", case.name));
    let raw: Value =
        serde_json::from_str(&std::fs::read_to_string(path).expect("read the case")).expect("JSON");
    raw["credential"]
        .as_str()
        .expect("a recorded credential")
        .to_owned()
}

/// The recorded status and logout cases replay through native status and logout with no
/// request reaching Python: status true for a live cookie and false for a revoked cookie, a
/// garbage bearer and no credential; logout 200 with the cleared cookie for a live, an unknown
/// and no cookie (`src/gobby/servers/routes/auth.py:181-198`). Logout deletes the live cookie's
/// row; status keeps it.
#[test]
fn recorded_status_and_logout_cases_replay_natively() {
    let cases = recorded_cases();
    assert_eq!(cases.len(), RECORDED_CASES, "the recorded cases");
    let Some(run) = ready_database() else {
        return;
    };
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash) \
             VALUES ($1::text::uuid, 'replay-status@example.test', 'Corpus', 'unused')",
            &[&USER],
        )
        .expect("insert the corpus user");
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
                application_name: "gobby-gdaemon-auth-status-replay".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a run database pool")
    });
    let family: &'static StatusFamily = Box::leak(Box::new(StatusFamily {
        routes: Arc::new(StatusRoutes::new(
            Some(Arc::new(pool)),
            None,
            home.path().join("bootstrap.yaml"),
        )),
    }));
    let families: [&'static dyn RouteFamily<FrontDoorState>; 1] = [family];

    let mut outcomes = Vec::new();
    let mut expected = Vec::new();
    for (index, case) in cases.iter().enumerate() {
        if case.name == CLASS_B_CASE {
            continue;
        }
        let credential = credential(case);
        let token = format!("status-replay-cookie-{index}");
        let header = match credential.as_str() {
            "none" => None,
            "cookie:holder" => {
                let id = uuid::Uuid::new_v4().to_string();
                client
                    .execute(
                        "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at, \
                         remember_me) VALUES ($1::text::uuid, $2::text::uuid, $3, \
                         now() + interval '1 hour', false)",
                        &[&id, &USER, &sha256_hex(&token)],
                    )
                    .expect("plant the holder's session");
                Some(("cookie", format!("gobby_session={token}")))
            }
            "cookie_revoked:holder" | "invalid:cookie_unknown" => {
                Some(("cookie", format!("gobby_session={token}")))
            }
            "invalid:bearer_garbage" => Some(("authorization", GARBAGE_BEARER.to_owned())),
            other => panic!("{}: no recipe for credential {other}", case.name),
        };
        let mut case = case.clone();
        if let Some((name, value)) = header {
            case.request.as_mut().expect("a request")["headers"][name] = json!(value);
        }
        let recorded = case.response.clone().expect("a recorded response");
        let outcome = runtime.block_on(async {
            let target = case_target(&case, &recorded).await;
            let verdict = run_differential(
                &case,
                &families,
                target.addr,
                home.path(),
                &open_window(),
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
        let remaining: i64 = client
            .query_one(
                "SELECT count(*) FROM auth_sessions WHERE token_hash = $1",
                &[&sha256_hex(&token)],
            )
            .expect("count the case's rows")
            .get(0);
        let kept =
            i64::from(credential == "cookie:holder" && case.name.starts_with("auth_status_"));
        outcomes.push((case.name.clone(), outcome, remaining));
        expected.push((case.name.clone(), format!("{:?}", Verdict::Match), kept));
    }
    drop(runtime);
    assert_eq!(outcomes, expected);
}
