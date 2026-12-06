//! The class A `gobby_session` cookie verifier against Python's oracle.
//!
//! Cookie parsing follows Starlette's `request.cookies` (every `Cookie` header parsed in
//! order, the last value winning). The cookie is reached only where Python's legacy order
//! reaches it: after any `Authorization: Bearer` credential (`auth_service.py`
//! `_legacy_rejection`, pinned by `test_is_request_authenticated_precedence`). Verification
//! follows `AuthStore.validate_session`: the sha256 of the token names the row, an expired
//! row is deleted, and anything else that is not a live row is 401 `session_invalid`. The
//! database cases run against the isolated test hub, each on its own run database.
//! The class B cookie has its own module, [`class_b`], and its front door serving points
//! another, [`class_b_door`].

#[path = "admission_cookie/class_b.rs"]
mod class_b;
#[path = "admission_cookie/class_b_door.rs"]
mod class_b_door;

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::fixture_database::migrated_database;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use gobby_core::admission::{Admission, Caller, Refusal};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::admin_lifecycle::bindings::SessionCookies;
use gobby_daemon::admin_lifecycle::ports::{CookiePort, PortUnavailable};
use gobby_daemon::front_door::admission::cookie::{
    BROWSER_COOKIE_PREFIX, SessionCookieVerifier, class_a_candidate, session_cookie, token_hash,
};
use gobby_test_support::database::RunDatabase;
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use sha2::{Digest, Sha256};

pub(super) const USER: &str = "41000000-0000-4000-8000-000000000001";
const LIVE_TOKEN: &str = "5f1c2a7e9b3d4c6f8a0b1c2d3e4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d1e2f";
const EXPIRED_TOKEN: &str = "0e9d8c7b6a5f4e3d2c1b0a9f8e7d6c5b4a3f2e1d0c9b8a7f6e5d4c3b2a1f0e9d";
const AGENT_BEARER: &str = "Bearer gobby-agent-v1.eyJraW5kIjoic2Vzc2lvbiJ9.c2ln";
const API_KEY_BEARER: &str = "Bearer gobby_003aUlTJC7tjlCTQj2uNU3MFagCXG9LRKRcwGkBIDlf1Yo7hP";

fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.append(
            *name,
            HeaderValue::from_str(value).expect("a fixture header value"),
        );
    }
    map
}

fn session_invalid() -> Admission {
    Admission::Rejected(Refusal::new(
        StatusCode::UNAUTHORIZED,
        Some("session_invalid"),
    ))
}

fn sha256_hex(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[test]
fn cookie_value_is_parsed_as_starlette_parses_it() {
    let plain = headers(&[("cookie", "theme=dark; gobby_session = tok-123 ; lang=en")]);
    assert_eq!(session_cookie(&plain).as_deref(), Some("tok-123"));
    let quoted = headers(&[("cookie", r#"gobby_session="a\"b""#)]);
    assert_eq!(session_cookie(&quoted).as_deref(), Some(r#"a"b"#));
    let octal = headers(&[("cookie", r#"gobby_session="\101x""#)]);
    assert_eq!(session_cookie(&octal).as_deref(), Some("Ax"));
    let first_equals = headers(&[("cookie", "gobby_session=a=b=c")]);
    assert_eq!(session_cookie(&first_equals).as_deref(), Some("a=b=c"));
    let empty = headers(&[("cookie", "gobby_session=; other=1")]);
    assert_eq!(session_cookie(&empty).as_deref(), Some(""));
    let absent = headers(&[("cookie", "other=1; gobby_sessionx=2")]);
    assert_eq!(session_cookie(&absent), None);
    assert_eq!(session_cookie(&HeaderMap::new()), None);
}

#[test]
fn duplicate_session_cookie_last_value_wins() {
    let one_header = headers(&[("cookie", "gobby_session=first; gobby_session=second")]);
    assert_eq!(session_cookie(&one_header).as_deref(), Some("second"));
    let two_headers = headers(&[
        ("cookie", "gobby_session=first"),
        ("cookie", "other=1; gobby_session=second"),
    ]);
    assert_eq!(session_cookie(&two_headers).as_deref(), Some("second"));
    let class_b = format!("{BROWSER_COOKIE_PREFIX}x.y");
    let a_then_b = headers(&[(
        "cookie",
        &format!("gobby_session=class-a; gobby_session={class_b}"),
    )]);
    assert_eq!(session_cookie(&a_then_b).as_deref(), Some(class_b.as_str()));
    let b_then_a = headers(&[(
        "cookie",
        &format!("gobby_session={class_b}; gobby_session=class-a"),
    )]);
    assert_eq!(session_cookie(&b_then_a).as_deref(), Some("class-a"));
}

#[test]
fn token_hash_is_the_sha256_hex_of_the_utf8_token() {
    assert_eq!(
        token_hash("abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        token_hash("\u{e9}"),
        "4a99557e4033c3539de2eb65472017cad5f9557f7a0625a09f1c3f6e2ba69c4c"
    );
}

#[test]
fn class_a_cookie_decides_when_no_bearer_is_presented() {
    let cookie = "gobby_session=class-a-token";
    assert_eq!(
        class_a_candidate(&headers(&[("cookie", cookie)])).as_deref(),
        Some("class-a-token")
    );
    // A non-bearer scheme is not a bearer credential, so Python reaches the cookie.
    assert_eq!(
        class_a_candidate(&headers(&[
            ("cookie", cookie),
            ("authorization", "Basic dXNlcg==")
        ]))
        .as_deref(),
        Some("class-a-token")
    );
    // An empty value is still a presented cookie: Python answers session_invalid for it.
    assert_eq!(
        class_a_candidate(&headers(&[("cookie", "gobby_session=")])).as_deref(),
        Some("")
    );
    assert_eq!(class_a_candidate(&headers(&[("cookie", "other=1")])), None);
}

#[test]
fn a_bearer_decides_before_the_class_a_cookie() {
    let cookie = ("cookie", "gobby_session=class-a-token");
    assert_eq!(
        class_a_candidate(&headers(&[cookie])).as_deref(),
        Some("class-a-token")
    );
    for authorization in [
        "Bearer rejected-api-key-token",
        "bearer rejected-api-key-token",
        "BEARER rejected-api-key-token",
        "Bearer",
        AGENT_BEARER,
        API_KEY_BEARER,
    ] {
        assert_eq!(
            class_a_candidate(&headers(&[cookie, ("authorization", authorization)])),
            None,
            "{authorization}"
        );
    }
}

#[test]
fn a_class_b_cookie_is_never_a_class_a_candidate() {
    let class_b = format!("gobby_session={BROWSER_COOKIE_PREFIX}x.y");
    assert_eq!(
        class_a_candidate(&headers(&[(
            "cookie",
            &format!("{class_b}; gobby_session=class-a")
        )]))
        .as_deref(),
        Some("class-a")
    );
    assert_eq!(class_a_candidate(&headers(&[("cookie", &class_b)])), None);
    assert_eq!(
        class_a_candidate(&headers(&[(
            "cookie",
            &format!("gobby_session=class-a; {class_b}")
        )])),
        None
    );
}

#[test]
fn class_a_sits_under_the_selector_refusal_and_over_a_bare_selector() {
    let cookie = ("cookie", "gobby_session=class-a-token");
    let selector = ("x-gobby-session-id", "sess-1");
    // A selector alone is refused only beside a machine credential, so the cookie decides.
    assert_eq!(
        class_a_candidate(&headers(&[cookie, selector])).as_deref(),
        Some("class-a-token")
    );
    // Beside an API key the selector refusal answers first and the cookie is never read.
    assert_eq!(
        class_a_candidate(&headers(&[
            cookie,
            selector,
            ("authorization", API_KEY_BEARER)
        ])),
        None
    );
}

fn lazy_unreachable_pool() -> Arc<Pool> {
    Arc::new(
        Pool::build(
            "postgresql://test@127.0.0.1:1/test",
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-admission-cookie-test".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("lazy pool"),
    )
}

#[tokio::test]
async fn an_empty_token_is_session_invalid_without_a_lookup() {
    let verifier = SessionCookieVerifier::new(lazy_unreachable_pool());
    assert_eq!(verifier.verify("").await, session_invalid());
}

#[tokio::test]
async fn an_unreachable_hub_is_refused_with_a_503_and_never_admitted() {
    let verifier = SessionCookieVerifier::new(lazy_unreachable_pool());
    let Admission::Rejected(refusal) = verifier.verify(LIVE_TOKEN).await else {
        panic!("an unreachable hub must refuse the cookie");
    };
    assert_eq!(refusal.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(refusal.code, Some("key_resolver_unavailable"));
}

/// A fresh run database with the schema applied, or `None` after printing a skip line.
pub(super) fn run_database() -> Option<(RunDatabase, postgres::Client)> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => {
            eprintln!("skipped: DATABASE_URL is not set");
            return None;
        }
        Err(error) => panic!("{error}"),
    };
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
        .expect("DATABASE_URL names the isolated test hub");
    let run = migrated_database(&guard).expect("start a migrated run database");
    let mut client = connect_readwrite_without_grant(run.url()).expect("connect the run database");
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash) \
             VALUES ($1::text::uuid, 'cookie@example.test', 'Fixture', 'fixture')",
            &[&USER],
        )
        .expect("insert the user");
    Some((run, client))
}

/// Insert a session row for `token` that expires `offset` from now, as Python stores it.
pub(super) fn insert_session(client: &mut postgres::Client, token: &str, offset: &str) {
    client
        .execute(
            "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at) \
             VALUES (gen_random_uuid(), $1::text::uuid, $2, now() + $3::text::interval)",
            &[&USER, &sha256_hex(token), &offset],
        )
        .expect("insert the session row");
}

fn session_rows(client: &mut postgres::Client, token: &str) -> i64 {
    client
        .query_one(
            "SELECT count(*) FROM auth_sessions WHERE token_hash = $1",
            &[&sha256_hex(token)],
        )
        .expect("count session rows")
        .get(0)
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime")
}

/// A verifier on the run database's pool. Built inside a runtime.
fn run_verifier(run: &RunDatabase) -> SessionCookieVerifier {
    SessionCookieVerifier::new(run_pool(run))
}

/// The run database's pool. Built inside a runtime.
fn run_pool(run: &RunDatabase) -> Arc<Pool> {
    let pool = Pool::build(
        run.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-admission-cookie-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("a run database pool");
    Arc::new(pool)
}

/// Run each token through a verifier on the run database's pool, in order.
fn verify_all(run: &RunDatabase, tokens: &[&str]) -> Vec<Admission> {
    runtime().block_on(async {
        let verifier = run_verifier(run);
        let mut admissions = Vec::new();
        for token in tokens {
            admissions.push(verifier.verify(token).await);
        }
        admissions
    })
}

#[test]
fn a_live_session_admits_its_user_and_keeps_its_row() {
    let Some((run, mut client)) = run_database() else {
        return;
    };
    insert_session(&mut client, LIVE_TOKEN, "1 hour");
    assert_eq!(
        verify_all(&run, &[LIVE_TOKEN]),
        [Admission::Admitted(Caller::Browser {
            user_id: USER.to_owned()
        })]
    );
    assert_eq!(session_rows(&mut client, LIVE_TOKEN), 1);
}

/// The five code-index reads the web UI calls, and global prune, are served to a live class
/// A cookie. A refused credential is answered by the front door and never forwarded. Once
/// the native registry owns class B, its session reads its own project only and cannot
/// prune. The symbol path read keeps its own admission and forwards every cookie.
#[cfg(unix)]
#[test]
fn code_index_reads_require_verified_cookie_and_confine_class_b() {
    use crate::admission_local::BREAK_GLASS;
    use crate::front_door::code_index::{Answers, Callers, FORWARDED, NATIVE};
    use axum::http::Method;
    use gobby_daemon::front_door::FrontDoorState;
    use gobby_daemon::front_door::admission::browser::{
        BrowserTestingOwner, BrowserTestingRegistry,
    };

    const GRAPH: &str = "503 Code graph not available";
    let reads = [
        ("/api/code-index/graph?project_id=proj-a", GRAPH),
        (
            "/api/code-index/graph/file/src/lib.rs?project_id=proj-a",
            GRAPH,
        ),
        (
            "/api/code-index/graph/symbol/symbol-1/neighbors?project_id=proj-a",
            GRAPH,
        ),
        (
            "/api/code-index/graph/blast-radius?project_id=proj-a&symbol_id=symbol-1",
            GRAPH,
        ),
        (
            "/api/code-index/graph/search?project_id=proj-a&q=symbol",
            "503 Code indexer not available",
        ),
    ];
    let prune = "/api/code-index/prune";
    let symbol_path = "/api/code-index/graph/path?project_id=proj-a&from=a&to=b";

    let Some((run, mut client)) = run_database() else {
        return;
    };
    insert_session(&mut client, LIVE_TOKEN, "1 hour");
    // Verifying an expired session deletes its row, so every route presents its own.
    let expired_token = |path: &str| sha256_hex(path);
    for path in reads.iter().map(|(path, _)| *path).chain([prune]) {
        insert_session(&mut client, &expired_token(path), "-1 hour");
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime");
    runtime.block_on(async {
        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-admission-cookie-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )
        .expect("a run database pool");
        let verifier = Arc::new(SessionCookieVerifier::new(Arc::new(pool)));
        let registry = Arc::new(BrowserTestingRegistry::with_clock(Arc::new(|| {
            class_b::NOW
        })));
        let class_b_cookie = format!(
            "gobby_session={}",
            registry.mint(class_b::USER, &class_b::claims())
        );
        let (target, dials) =
            super::common::recording_listener("127.0.0.1:0".parse().expect("loopback")).await;
        let callers = Callers::new();
        let verified = |state: FrontDoorState| state.with_session_cookies(Arc::clone(&verifier));
        let native = callers.door(target, NATIVE, verified);
        let proxied = callers.door(target, &[], verified);
        let confining = callers.door(target, NATIVE, |state| {
            verified(state).with_browser_testing(
                BrowserTestingOwner::Native,
                Arc::clone(&registry),
                Arc::new(class_b::Liveness::new(true)),
            )
        });

        let live = format!("gobby_session={LIVE_TOKEN}");
        let mut answers = Answers::default();
        let routes = reads
            .iter()
            .map(|(path, served)| (Method::GET, *path, *served))
            .chain([(Method::POST, prune, "503 Code index pruner not available")]);
        for (method, path, served) in routes {
            let route = (&method, path);
            let expired = format!("gobby_session={}", expired_token(path));
            let rows: [(&str, &[(&'static str, &str)], &str); 10] = [
                ("API key", &[("authorization", API_KEY_BEARER)], served),
                (
                    "break-glass",
                    &[("x-gobby-break-glass", BREAK_GLASS)],
                    served,
                ),
                ("live cookie", &[("cookie", &live)], served),
                (
                    "expired cookie",
                    &[("cookie", &expired)],
                    "401 session_invalid",
                ),
                (
                    "unknown cookie",
                    &[("cookie", "gobby_session=unknown")],
                    "401 session_invalid",
                ),
                ("no credential", &[], "401 missing_auth"),
                (
                    "bearer scheme alone",
                    &[("authorization", "Bearer")],
                    "401 missing_auth",
                ),
                (
                    "bearer scheme alone beside a live cookie",
                    &[("authorization", "Bearer"), ("cookie", &live)],
                    "401 missing_auth",
                ),
                (
                    "agent beside a live cookie",
                    &[("authorization", &callers.agent), ("cookie", &live)],
                    "401 route_not_permitted",
                ),
                (
                    "class B under the Python owner",
                    &[("cookie", &class_b_cookie)],
                    FORWARDED,
                ),
            ];
            for (caller, headers, answer) in rows {
                answers.ask(&native, caller, route, headers, answer).await;
            }
            let cookie = [("cookie", live.as_str())];
            answers
                .ask(&proxied, "live cookie, proxied", route, &cookie, FORWARDED)
                .await;
            let own = if method == Method::GET {
                served
            } else {
                "403 browser_authority_refused"
            };
            let cookie = [("cookie", class_b_cookie.as_str())];
            answers
                .ask(&confining, "class B", route, &cookie, own)
                .await;
        }

        let cookie = [("cookie", class_b_cookie.as_str())];
        for path in reads.iter().map(|(path, _)| *path).chain([symbol_path]) {
            let other = path.replace("proj-a", "proj-b");
            answers
                .ask(
                    &confining,
                    "class B, other project",
                    (&Method::GET, &other),
                    &cookie,
                    "403 Browser project mismatch",
                )
                .await;
        }

        let symbol_path = (&Method::GET, symbol_path);
        answers
            .ask(&confining, "class B", symbol_path, &cookie, FORWARDED)
            .await;
        for (caller, cookie) in [
            ("live cookie", live.as_str()),
            ("unknown cookie", "gobby_session=unknown"),
        ] {
            let cookie = [("cookie", cookie)];
            answers
                .ask(&native, caller, symbol_path, &cookie, FORWARDED)
                .await;
        }
        answers.check(&dials);
    });
}

#[test]
fn an_expired_session_is_refused_and_only_its_row_is_deleted() {
    let Some((run, mut client)) = run_database() else {
        return;
    };
    insert_session(&mut client, EXPIRED_TOKEN, "-1 hour");
    insert_session(&mut client, LIVE_TOKEN, "1 hour");
    assert_eq!(verify_all(&run, &[EXPIRED_TOKEN]), [session_invalid()]);
    assert_eq!(session_rows(&mut client, EXPIRED_TOKEN), 0);
    assert_eq!(session_rows(&mut client, LIVE_TOKEN), 1);
}

#[test]
fn a_revoked_session_is_refused_on_the_next_request() {
    let Some((run, mut client)) = run_database() else {
        return;
    };
    insert_session(&mut client, LIVE_TOKEN, "1 hour");
    assert_eq!(
        verify_all(&run, &[LIVE_TOKEN]),
        [Admission::Admitted(Caller::Browser {
            user_id: USER.to_owned()
        })]
    );
    // Logout deletes the row by its hash (AuthStore.delete_session).
    client
        .execute(
            "DELETE FROM auth_sessions WHERE token_hash = $1",
            &[&sha256_hex(LIVE_TOKEN)],
        )
        .expect("revoke the session");
    assert_eq!(verify_all(&run, &[LIVE_TOKEN]), [session_invalid()]);
}

#[test]
fn unknown_and_malformed_tokens_are_session_invalid() {
    let Some((run, mut client)) = run_database() else {
        return;
    };
    insert_session(&mut client, LIVE_TOKEN, "1 hour");
    let stored_hash = sha256_hex(LIVE_TOKEN);
    assert_eq!(
        verify_all(
            &run,
            &[
                "wrong-session",
                "not hex \u{2713} at all",
                "",
                // The stored hash is not itself a credential.
                &stored_hash,
            ]
        ),
        [
            session_invalid(),
            session_invalid(),
            session_invalid(),
            session_invalid()
        ]
    );
    assert_eq!(session_rows(&mut client, LIVE_TOKEN), 1);
}

/// 2030-01-01T00:00:00Z, a session expiry far ahead of the hub's clock.
const FUTURE_EXPIRY: &str = "2030-01-01 00:00:00+00";
const FUTURE_EXPIRY_UNIX: u64 = 1_893_456_000;
/// 2020-01-01T00:00:00Z, a session expiry long behind the hub's clock.
const PAST_EXPIRY: &str = "2020-01-01 00:00:00+00";
const PAST_EXPIRY_UNIX: u64 = 1_577_836_800;

/// Insert a session row for `token` that expires at the fixed instant `expires_at`.
fn insert_session_expiring_at(client: &mut postgres::Client, token: &str, expires_at: &str) {
    client
        .execute(
            "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at) \
             VALUES (gen_random_uuid(), $1::text::uuid, $2, $3::text::timestamptz)",
            &[&USER, &sha256_hex(token), &expires_at],
        )
        .expect("insert the session row");
}

/// Verify `token` with the host clock reading `now`.
fn verify_with_host_clock(run: &RunDatabase, token: &str, now: SystemTime) -> Admission {
    runtime().block_on(async {
        SessionCookieVerifier::with_clock(run_pool(run), Arc::new(move || now))
            .verify(token)
            .await
    })
}

/// Python's `utc_now() > expires_at` reads the daemon host's clock, so a session whose expiry
/// the host clock has passed is refused and deleted while the hub's clock is still before it.
#[test]
fn a_session_past_expiry_on_the_host_clock_is_refused_and_deleted() {
    let Some((run, mut client)) = run_database() else {
        return;
    };
    insert_session_expiring_at(&mut client, EXPIRED_TOKEN, FUTURE_EXPIRY);
    let just_past = UNIX_EPOCH + Duration::from_secs(FUTURE_EXPIRY_UNIX) + Duration::from_micros(1);
    assert_eq!(
        verify_with_host_clock(&run, EXPIRED_TOKEN, just_past),
        session_invalid()
    );
    assert_eq!(session_rows(&mut client, EXPIRED_TOKEN), 0);
}

/// The comparison is strict and on the host clock: a session is live at its expiry instant,
/// and live while the host clock is before an expiry the hub's clock has passed.
#[test]
fn a_session_is_live_until_the_host_clock_passes_its_expiry() {
    let Some((run, mut client)) = run_database() else {
        return;
    };
    insert_session_expiring_at(&mut client, LIVE_TOKEN, FUTURE_EXPIRY);
    insert_session_expiring_at(&mut client, EXPIRED_TOKEN, PAST_EXPIRY);
    let at_expiry = UNIX_EPOCH + Duration::from_secs(FUTURE_EXPIRY_UNIX);
    let before_expiry = UNIX_EPOCH + Duration::from_secs(PAST_EXPIRY_UNIX - 1);
    let admitted = Admission::Admitted(Caller::Browser {
        user_id: USER.to_owned(),
    });
    assert_eq!(
        [
            verify_with_host_clock(&run, LIVE_TOKEN, at_expiry),
            verify_with_host_clock(&run, EXPIRED_TOKEN, before_expiry),
        ],
        [admitted.clone(), admitted]
    );
    assert_eq!(session_rows(&mut client, EXPIRED_TOKEN), 1);
}

/// The admin lifecycle cookie port reads the front door's own verifier: a live row is
/// admitted, and an unknown, expired or malformed one is not.
#[test]
fn admin_cookie_binding_answers_the_front_door_verifier() {
    let Some((run, mut client)) = run_database() else {
        return;
    };
    insert_session(&mut client, LIVE_TOKEN, "1 hour");
    insert_session(&mut client, EXPIRED_TOKEN, "-1 hour");
    let answers = runtime().block_on(async {
        let port = SessionCookies::new(Some(Arc::new(run_verifier(&run))));
        let mut answers = Vec::new();
        for cookie in [LIVE_TOKEN, "wrong-session", EXPIRED_TOKEN, ""] {
            answers.push(port.session_live(cookie).await);
        }
        answers
    });
    assert_eq!(answers, [Ok(true), Ok(false), Ok(false), Ok(false)]);
    assert_eq!(session_rows(&mut client, LIVE_TOKEN), 1);
}

/// The lookup fails once its table is gone, although the same verifier admitted the cookie.
#[test]
fn admin_cookie_binding_is_unavailable_after_a_failed_lookup() {
    let Some((run, mut client)) = run_database() else {
        return;
    };
    insert_session(&mut client, LIVE_TOKEN, "1 hour");
    let runtime = runtime();
    let port = runtime.block_on(async { SessionCookies::new(Some(Arc::new(run_verifier(&run)))) });
    let live = runtime.block_on(port.session_live(LIVE_TOKEN));
    client
        .execute(
            "ALTER TABLE auth_sessions RENAME TO auth_sessions_gone",
            &[],
        )
        .expect("hide the sessions table");
    let failed = runtime.block_on(port.session_live(LIVE_TOKEN));
    assert_eq!((live, failed), (Ok(true), Err(PortUnavailable)));
}

/// With no verifier, or a hub that cannot be reached, the port is unavailable for a cookie a
/// verifier admits.
#[test]
fn admin_cookie_binding_is_unavailable_without_a_verifier_or_a_hub() {
    let Some((run, mut client)) = run_database() else {
        return;
    };
    insert_session(&mut client, LIVE_TOKEN, "1 hour");
    let answers = runtime().block_on(async {
        let unreachable = SessionCookieVerifier::new(lazy_unreachable_pool());
        [
            SessionCookies::new(Some(Arc::new(run_verifier(&run))))
                .session_live(LIVE_TOKEN)
                .await,
            SessionCookies::new(None).session_live(LIVE_TOKEN).await,
            SessionCookies::new(Some(Arc::new(unreachable)))
                .session_live(LIVE_TOKEN)
                .await,
        ]
    });
    assert_eq!(
        answers,
        [Ok(true), Err(PortUnavailable), Err(PortUnavailable)]
    );
}
