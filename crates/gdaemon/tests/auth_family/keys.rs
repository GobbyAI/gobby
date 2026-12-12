//! `GET`, `POST` and `DELETE /api/auth/keys` against Python's `create_api_keys_router`
//! (`src/gobby/servers/routes/api_keys.py:155-187`).
//!
//! Each route resolves its principal in `_resolve_principal`'s order
//! (`src/gobby/servers/routes/api_keys.py:67-81`): no hub database answers 503 first
//! (`src/gobby/servers/routes/_database.py:20-26`); then the stamped key; then any
//! `Authorization` header, an empty one included, is `invalid_token`; then the `gobby_session`
//! cookie through `session_user_id`, which deletes nothing (`src/gobby/storage/auth.py:74-84`),
//! with this daemon's machine; then `missing_auth`. Break-glass is never read. Every 401 is the
//! hand-built `{"error":..., "code":...}` body of `key_principal_rejected_handler`
//! (`src/gobby/servers/exception_handlers.py:65-72`).
//!
//! Each test runs on its own migrated run database on the isolated test hub, with two users and
//! three machines: this daemon's and a second one owned by the user, and one owned by the other
//! user.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Response};
use gobby_core::api_key_format;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::auth_family::keys::{KeyRequest, KeyRoutes};
use gobby_daemon::front_door::auth::KeyIdentity;
use gobby_test_support::database::RunDatabase;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::runtime::Runtime;

use super::sessions::waiting_an_hour;
use crate::fixture_database::ready_database;

const USER: &str = "57000000-0000-4000-8000-000000000001";
const OTHER_USER: &str = "57000000-0000-4000-8000-000000000002";
/// This daemon's machine, owned by `USER`: a cookie principal's machine.
const LOCAL_MACHINE: &str = "57100000-0000-4000-8000-000000000001";
/// A second machine owned by `USER`, named only by a stamp.
const STAMP_MACHINE: &str = "57100000-0000-4000-8000-000000000002";
/// A machine owned by `OTHER_USER`.
const FOREIGN_MACHINE: &str = "57100000-0000-4000-8000-000000000003";
const STAMP_KEY_ID: &str = "57200000-0000-4000-8000-0000000000ff";

const LIVE_KEY: &str = "57200000-0000-4000-8000-000000000001";
const REVOKED_KEY: &str = "57200000-0000-4000-8000-000000000002";
const FOREIGN_KEY: &str = "57200000-0000-4000-8000-000000000003";
const ABSENT_KEY: &str = "57200000-0000-4000-8000-0000000000aa";

const LIVE_TOKEN: &str = "keys-test-live-token";
const EXPIRED_TOKEN: &str = "keys-test-expired-token";
const UNKNOWN_TOKEN: &str = "keys-test-unknown-token";
const BREAK_GLASS: &str = "keys-test-break-glass";

/// `require_hub_database`'s 503 (`src/gobby/servers/routes/_database.py:22-25`).
const NO_DATABASE_BODY: &str = r#"{"detail":"Database not available"}"#;
/// The global handler's pool-outage 503 (`src/gobby/servers/exception_handlers.py:107-119`).
const HUB_UNAVAILABLE_BODY: &str = r#"{"status":"error","message":"Hub temporarily unavailable"}"#;
/// Revoke's 404 (`src/gobby/servers/routes/api_keys.py:35`).
const NOT_FOUND_BODY: &str = r#"{"ok":false,"error":"API key not found"}"#;
const REVOKED_BODY: &str = r#"{"ok":true}"#;
/// Mint's 403 (`src/gobby/servers/routes/api_keys.py:164-167`).
const NOT_OWNED_BODY: &str =
    r#"{"error":"This machine is not owned by the caller","code":"machine_not_owned"}"#;
/// FastAPI's 422 for a JSON body cut short after `{` (`fastapi/routing.py:427-441`).
const MALFORMED_422_BODY: &str = r#"{"detail":[{"type":"json_invalid","loc":["body",1],"msg":"JSON decode error","input":{},"ctx":{"error":"Expecting property name enclosed in double quotes"}}]}"#;
/// pydantic's 422 for a body without `label` (`tests/contracts/v3/auth_keys_mint_missing_label_cookie.json`).
const MISSING_LABEL_422_BODY: &str =
    r#"{"detail":[{"type":"missing","loc":["body","label"],"msg":"Field required","input":{}}]}"#;

/// The three key routes, for tests that hold for each of them.
#[derive(Clone, Copy, Debug)]
enum Route {
    List,
    Mint,
    Revoke,
}

const ROUTES: [Route; 3] = [Route::List, Route::Mint, Route::Revoke];

/// A run database with two users and three machines, a sync client for planting and reading
/// rows, and a pool. Fields drop in order, the database last.
struct Fixture {
    pool: Arc<Pool>,
    client: postgres::Client,
    runtime: Runtime,
    run: RunDatabase,
}

impl Fixture {
    /// `None` after a skip line when `DATABASE_URL` is unset.
    fn open() -> Option<Self> {
        let run = ready_database()?;
        let mut client =
            connect_readwrite_without_grant(run.url()).expect("connect the run database");
        for (id, email) in [
            (USER, "keys@example.test"),
            (OTHER_USER, "keys-other@example.test"),
        ] {
            client
                .execute(
                    "INSERT INTO users (id, email, name, password_hash) \
                     VALUES ($1::text::uuid, $2, 'Fixture', 'unused')",
                    &[&id, &email],
                )
                .expect("insert a user");
        }
        for (id, owner) in [
            (LOCAL_MACHINE, USER),
            (STAMP_MACHINE, USER),
            (FOREIGN_MACHINE, OTHER_USER),
        ] {
            client
                .execute(
                    "INSERT INTO machines (id, owner_user_id) \
                     VALUES ($1::text::uuid, $2::text::uuid)",
                    &[&id, &owner],
                )
                .expect("insert a machine");
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a tokio runtime");
        let pool = runtime.block_on(async { pool_for(run.url()) });
        Some(Self {
            pool: Arc::new(pool),
            client,
            runtime,
            run,
        })
    }

    fn on<T>(&self, future: impl Future<Output = T>) -> T {
        self.runtime.block_on(future)
    }

    /// The routes over this database, naming this daemon's machine.
    fn routes(&self) -> KeyRoutes {
        KeyRoutes::new(Some(Arc::clone(&self.pool)), LOCAL_MACHINE.to_owned())
    }

    /// The routes over a pool whose hub never answers: nothing listens on its port.
    fn routes_without_hub(&self) -> KeyRoutes {
        let url = "postgresql://gobby_test:gobby_test@127.0.0.1:9/gobby_test";
        let pool = self.on(async { pool_for(url) });
        KeyRoutes::new(Some(Arc::new(pool)), LOCAL_MACHINE.to_owned())
    }

    /// Plant a session row for `token` that expires `seconds` from the database's `now()`.
    fn plant_session(&mut self, token: &str, seconds: f64) {
        let id = uuid::Uuid::new_v4().to_string();
        self.client
            .execute(
                "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at, remember_me) \
                 VALUES ($1::text::uuid, $2::text::uuid, $3, now() + make_interval(secs => $4), \
                 false)",
                &[&id, &USER, &sha256_hex(token), &seconds],
            )
            .expect("plant a session row");
    }

    fn has_session(&mut self, token: &str) -> bool {
        self.client
            .query_one(
                "SELECT count(*) FROM auth_sessions WHERE token_hash = $1",
                &[&sha256_hex(token)],
            )
            .expect("count the token's rows")
            .get::<_, i64>(0)
            == 1
    }

    /// Plant one `api_keys` row; the times are ISO 8601 text.
    fn plant_key(&mut self, key: PlantedKey<'_>) {
        self.client
            .execute(
                "INSERT INTO api_keys (id, user_id, machine_id, key_hash, key_hint, label, \
                 created_at, last_used_at, revoked_at) \
                 VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, $4, $5, $6, \
                 $7::text::timestamptz, $8::text::timestamptz, $9::text::timestamptz)",
                &[
                    &key.id,
                    &key.user_id,
                    &key.machine_id,
                    &sha256_hex(key.label),
                    &key.hint,
                    &key.label,
                    &key.created_at,
                    &key.last_used_at,
                    &key.revoked_at,
                ],
            )
            .expect("plant an API key");
    }

    /// The `revoked_at` of key `id` as epoch microseconds, or `None` while it is live.
    fn revoked_at(&mut self, id: &str) -> Option<i64> {
        self.client
            .query_one(
                "SELECT (extract(epoch FROM revoked_at) * 1000000)::bigint \
                 FROM api_keys WHERE id = $1::text::uuid",
                &[&id],
            )
            .expect("read a key's revocation")
            .get(0)
    }

    fn key_count(&mut self) -> i64 {
        self.client
            .query_one("SELECT count(*) FROM api_keys", &[])
            .expect("count keys")
            .get(0)
    }

    fn execute(&mut self, statement: &str) {
        self.client.execute(statement, &[]).expect(statement);
    }

    /// One answer from `route` through `routes`: mint sends `body`, revoke names `key_id`.
    fn call_through(
        &self,
        routes: &KeyRoutes,
        route: Route,
        headers: &HeaderMap,
        stamp: Option<&KeyIdentity>,
        body: &str,
        key_id: &str,
    ) -> Answer {
        self.on(send(routes, route, headers, stamp, body, key_id))
    }

    /// One answer from `route` over this database, with a valid mint body and an absent key.
    fn call(&self, route: Route, headers: &HeaderMap, stamp: Option<&KeyIdentity>) -> Answer {
        self.call_through(
            &self.routes(),
            route,
            &json_headers(headers),
            stamp,
            r#"{"label":"keys test"}"#,
            ABSENT_KEY,
        )
    }

    fn list(&self, headers: &HeaderMap, stamp: Option<&KeyIdentity>) -> Answer {
        self.call(Route::List, headers, stamp)
    }

    fn mint(&self, headers: &HeaderMap, stamp: Option<&KeyIdentity>, body: &str) -> Answer {
        self.call_through(
            &self.routes(),
            Route::Mint,
            &json_headers(headers),
            stamp,
            body,
            ABSENT_KEY,
        )
    }

    fn revoke(&self, headers: &HeaderMap, stamp: Option<&KeyIdentity>, key_id: &str) -> Answer {
        self.call_through(&self.routes(), Route::Revoke, headers, stamp, "", key_id)
    }
}

/// One `api_keys` row to plant.
struct PlantedKey<'a> {
    id: &'a str,
    user_id: &'a str,
    machine_id: &'a str,
    hint: &'a str,
    label: &'a str,
    created_at: &'a str,
    last_used_at: Option<&'a str>,
    revoked_at: Option<&'a str>,
}

/// A live key of `user` on `machine`.
fn live_key<'a>(id: &'a str, user_id: &'a str, machine_id: &'a str) -> PlantedKey<'a> {
    PlantedKey {
        id,
        user_id,
        machine_id,
        hint: "abcd",
        label: id,
        created_at: "2026-01-01T00:00:00Z",
        last_used_at: None,
        revoked_at: None,
    }
}

fn pool_for(url: &str) -> Pool {
    Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-auth-keys-test".into(),
            acquire_timeout: Duration::from_secs(2),
        },
    )
    .expect("a pool")
}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Request headers from `(name, value)` pairs, in order.
fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in pairs {
        map.append(
            HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
            HeaderValue::from_str(value).expect("a header value"),
        );
    }
    map
}

/// `headers` with `Content-Type: application/json` added, as a JSON client sends a mint.
fn json_headers(headers: &HeaderMap) -> HeaderMap {
    let mut map = headers.clone();
    map.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    map
}

fn cookie(token: &str) -> String {
    format!("gobby_session={token}")
}

fn stamp(user_id: &str, machine_id: &str) -> KeyIdentity {
    KeyIdentity {
        user_id: user_id.to_owned(),
        machine_id: machine_id.to_owned(),
        key_id: STAMP_KEY_ID.to_owned(),
    }
}

/// What a test compares of an answer: status, content type, `Cache-Control`, body.
#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    status: u16,
    content_type: Option<String>,
    cache_control: Option<String>,
    body: String,
}

/// A JSON answer without `Cache-Control`.
fn json_answer(status: u16, body: &str) -> Outcome {
    Outcome {
        status,
        content_type: Some("application/json".to_owned()),
        cache_control: None,
        body: body.to_owned(),
    }
}

/// `key_principal_rejected_handler`'s 401 for `code` (`src/gobby/servers/routes/api_keys.py:34`).
fn rejected(code: &str) -> Outcome {
    json_answer(
        401,
        &format!(
            r#"{{"error":"Authentication required. Use an API key through gdaemon or log in.","code":"{code}"}}"#
        ),
    )
}

/// One answer as the tests read it.
struct Answer {
    status: u16,
    headers: HeaderMap,
    body: String,
}

impl Answer {
    fn header(&self, name: HeaderName) -> Option<String> {
        self.headers
            .get(name)
            .map(|value| value.to_str().expect("an ASCII header").to_owned())
    }

    fn outcome(&self) -> Outcome {
        Outcome {
            status: self.status,
            content_type: self.header(CONTENT_TYPE),
            cache_control: self.header(CACHE_CONTROL),
            body: self.body.clone(),
        }
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|error| panic!("a JSON body ({error}): {:?}", self.body))
    }
}

/// One answer from `route` through `routes`: mint sends `body`, revoke names `key_id`.
async fn send(
    routes: &KeyRoutes,
    route: Route,
    headers: &HeaderMap,
    stamp: Option<&KeyIdentity>,
    body: &str,
    key_id: &str,
) -> Answer {
    let request = KeyRequest { headers, stamp };
    let response = match route {
        Route::List => routes.list(request).await,
        Route::Mint => routes.mint(request, Body::from(body.to_owned())).await,
        Route::Revoke => routes.revoke(request, key_id).await,
    };
    answer(response).await
}

async fn answer(response: Response<Body>) -> Answer {
    let (parts, body) = response.into_parts();
    let bytes = body.collect().await.expect("read the body").to_bytes();
    Answer {
        status: parts.status.as_u16(),
        headers: parts.headers,
        body: String::from_utf8(bytes.to_vec()).expect("a UTF-8 body"),
    }
}

/// With no hub database every route answers `require_hub_database`'s 503
/// `{"detail":"Database not available"}` (`src/gobby/servers/routes/_database.py:20-26`) before
/// any principal is read, whatever the credentials, and before a mint body's schema is checked
/// (`src/gobby/servers/routes/api_keys.py:113-118`). The body is still decoded first, so a
/// malformed mint body answers its 422.
#[test]
fn keys_no_database_503_detail() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let routes = KeyRoutes::new(None, LOCAL_MACHINE.to_owned());
    let live = cookie(LIVE_TOKEN);
    let user_stamp = stamp(USER, STAMP_MACHINE);
    for route in ROUTES {
        for (label, request_headers, stamped) in [
            ("no credential", headers(&[]), None),
            ("a cookie", headers(&[("Cookie", &live)]), None),
            (
                "a garbage bearer",
                headers(&[("Authorization", "Bearer keys-test-garbage")]),
                None,
            ),
            ("the stamp", headers(&[]), Some(&user_stamp)),
        ] {
            let reply = fx.call_through(
                &routes,
                route,
                &json_headers(&request_headers),
                stamped,
                r#"{"label":"keys test"}"#,
                ABSENT_KEY,
            );
            assert_eq!(
                reply.outcome(),
                json_answer(503, NO_DATABASE_BODY),
                "{route:?} with {label}"
            );
        }
    }
    let reply = fx.call_through(
        &routes,
        Route::Mint,
        &json_headers(&headers(&[])),
        None,
        "{}",
        ABSENT_KEY,
    );
    assert_eq!(
        reply.outcome(),
        json_answer(503, NO_DATABASE_BODY),
        "a mint body without a label"
    );
    let reply = fx.call_through(
        &routes,
        Route::Mint,
        &json_headers(&headers(&[])),
        None,
        "{",
        ABSENT_KEY,
    );
    assert_eq!(
        reply.outcome(),
        json_answer(422, MALFORMED_422_BODY),
        "a malformed mint body"
    );
}

/// A hub pool outage on the first statement answers the global handler's 503
/// `{"status":"error","message":"Hub temporarily unavailable"}`
/// (`src/gobby/servers/exception_handlers.py:107-119`): the cookie lookup for a cookie
/// principal, the route's own statement for a stamped one. A request refused before any
/// statement still answers its 401.
#[test]
fn keys_pool_unavailable_503() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let routes = fx.routes_without_hub();
    let live = cookie(LIVE_TOKEN);
    let user_stamp = stamp(USER, STAMP_MACHINE);
    for route in ROUTES {
        for (label, request_headers, stamped) in [
            ("a cookie", headers(&[("Cookie", &live)]), None),
            ("the stamp", headers(&[]), Some(&user_stamp)),
        ] {
            let reply = fx.call_through(
                &routes,
                route,
                &json_headers(&request_headers),
                stamped,
                r#"{"label":"keys test"}"#,
                LIVE_KEY,
            );
            assert_eq!(
                reply.outcome(),
                json_answer(503, HUB_UNAVAILABLE_BODY),
                "{route:?} with {label}"
            );
        }
        let reply = fx.call_through(
            &routes,
            route,
            &json_headers(&headers(&[])),
            None,
            r#"{"label":"keys test"}"#,
            LIVE_KEY,
        );
        assert_eq!(
            reply.outcome(),
            rejected("missing_auth"),
            "{route:?} with no credential"
        );
    }
}

#[test]
fn stale_authority_refuses_key_mint() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let keys_before = fx.key_count();
    fx.pool.revoke_fence();

    let reply = fx.mint(
        &HeaderMap::new(),
        Some(&stamp(USER, STAMP_MACHINE)),
        r#"{"label":"stale authority"}"#,
    );

    assert_eq!((reply.status, fx.key_count()), (500, keys_before));
    assert_eq!(
        reply.outcome(),
        json_answer(
            500,
            r#"{"status":"error","message":"Internal server error","error_logged":true}"#,
        )
    );
}

/// A stamped key is the principal before any header is read, so a garbage bearer and an
/// unknown cookie beside it are ignored (`src/gobby/servers/routes/api_keys.py:68-70`). The
/// stamp's own machine is the principal's machine, so a mint binds the key to it.
#[test]
fn stamp_beats_authorization() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant_key(live_key(LIVE_KEY, USER, LOCAL_MACHINE));
    let user_stamp = stamp(USER, STAMP_MACHINE);
    let noisy = headers(&[
        ("Authorization", "Bearer keys-test-garbage"),
        ("Cookie", &cookie(UNKNOWN_TOKEN)),
    ]);

    let reply = fx.list(&noisy, Some(&user_stamp));
    assert_eq!(reply.status, 200, "list: {}", reply.body);
    let listed: Vec<Value> = reply.json()["keys"]
        .as_array()
        .map(|keys| keys.iter().map(|key| key["id"].clone()).collect())
        .unwrap_or_default();
    assert_eq!(listed, [json!(LIVE_KEY)], "the stamped user's keys");

    let reply = fx.mint(&noisy, Some(&user_stamp), r#"{"label":"stamped"}"#);
    assert_eq!(reply.status, 200, "mint: {}", reply.body);
    let minted = reply.json();
    assert_eq!(
        (minted["user_id"].clone(), minted["machine_id"].clone()),
        (json!(USER), json!(STAMP_MACHINE)),
        "the stamp's user and machine"
    );

    let reply = fx.revoke(&noisy, Some(&user_stamp), LIVE_KEY);
    assert_eq!(reply.outcome(), json_answer(200, REVOKED_BODY), "revoke");
    assert!(fx.revoked_at(LIVE_KEY).is_some(), "the key is revoked");
}

/// Without a stamp, any `Authorization` header refuses with `invalid_token` before the cookie is
/// read, whatever its scheme and an empty value included, because Python tests only that the
/// header is present (`src/gobby/servers/routes/api_keys.py:71-73`).
#[test]
fn empty_authorization_401_invalid_token() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant_session(LIVE_TOKEN, 3600.0);
    let live = cookie(LIVE_TOKEN);
    for route in ROUTES {
        for value in ["", "Bearer", "Basic a2V5czp0ZXN0", "keys-test-token"] {
            let reply = fx.call(
                route,
                &headers(&[("Authorization", value), ("Cookie", &live)]),
                None,
            );
            assert_eq!(
                reply.outcome(),
                rejected("invalid_token"),
                "{route:?} with Authorization {value:?}"
            );
        }
    }
}

/// An unstamped bearer, a well-formed key included, is refused with `invalid_token` even beside a
/// live cookie: raw bearers cannot resolve a user here (`src/gobby/servers/routes/api_keys.py:71-73`).
/// The cookie is never looked up, so its row stays.
#[test]
fn unstamped_bearer_with_valid_cookie_401() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant_session(LIVE_TOKEN, 3600.0);
    let live = cookie(LIVE_TOKEN);
    let well_formed = format!("Bearer {}", api_key_format::generate());
    for route in ROUTES {
        for bearer in ["Bearer keys-test-garbage", well_formed.as_str()] {
            let reply = fx.call(
                route,
                &headers(&[("Authorization", bearer), ("Cookie", &live)]),
                None,
            );
            assert_eq!(
                reply.outcome(),
                rejected("invalid_token"),
                "{route:?} with {bearer:?}"
            );
        }
    }
    assert!(fx.has_session(LIVE_TOKEN), "the live session stays");
    assert_eq!(fx.key_count(), 0, "no key was minted");
}

/// A cookie naming an expired row, no row, or nothing at all is `session_invalid`. The keys
/// routes read the cookie through `session_user_id`, which deletes nothing, so the expired row
/// stays (`src/gobby/storage/auth.py:74-84`); status's `validate_session` would delete it.
#[test]
fn expired_cookie_401_session_invalid_row_kept() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant_session(EXPIRED_TOKEN, -60.0);
    let expired = cookie(EXPIRED_TOKEN);
    let unknown = cookie(UNKNOWN_TOKEN);
    for route in ROUTES {
        for (label, value) in [
            ("an expired cookie", expired.as_str()),
            ("an unknown cookie", unknown.as_str()),
            ("an empty cookie", "gobby_session="),
        ] {
            let reply = fx.call(route, &headers(&[("Cookie", value)]), None);
            assert_eq!(
                reply.outcome(),
                rejected("session_invalid"),
                "{route:?} with {label}"
            );
        }
    }
    assert!(fx.has_session(EXPIRED_TOKEN), "the expired row stays");
}

/// A request with no stamp, no `Authorization` and no `gobby_session` cookie is `missing_auth`
/// (`src/gobby/servers/routes/api_keys.py:75-77`), an unrelated cookie included.
#[test]
fn missing_auth_401() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    for route in ROUTES {
        for (label, request_headers) in [
            ("no headers", headers(&[])),
            ("another cookie", headers(&[("Cookie", "theme=dark")])),
        ] {
            let reply = fx.call(route, &request_headers, None);
            assert_eq!(
                reply.outcome(),
                rejected("missing_auth"),
                "{route:?} with {label}"
            );
        }
    }
}

/// Break-glass is never consulted by the key routes (`src/gobby/servers/routes/api_keys.py:67-81`):
/// alone it is `missing_auth`, and beside a live cookie the cookie decides.
#[test]
fn break_glass_alone_401() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant_session(LIVE_TOKEN, 3600.0);
    for route in ROUTES {
        let reply = fx.call(
            route,
            &headers(&[("X-Gobby-Break-Glass", BREAK_GLASS)]),
            None,
        );
        assert_eq!(
            reply.outcome(),
            rejected("missing_auth"),
            "{route:?} with break-glass alone"
        );
    }
    let reply = fx.list(
        &headers(&[
            ("X-Gobby-Break-Glass", BREAK_GLASS),
            ("Cookie", &cookie(LIVE_TOKEN)),
        ]),
        None,
    );
    assert_eq!(
        reply.outcome(),
        json_answer(200, r#"{"keys":[]}"#),
        "break-glass beside a live cookie"
    );
}

/// The list holds the principal's keys only, revoked ones included, ordered by `created_at` then
/// `id`, each rendered by `_key_summary` with `isoformat()` times
/// (`src/gobby/servers/routes/api_keys.py:97-106`, `:173-177`,
/// `src/gobby/storage/api_keys.py:93-98`). The other user's key on the same machine is absent.
#[test]
fn list_scoped_by_user_includes_revoked() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant_session(LIVE_TOKEN, 3600.0);
    fx.plant_key(PlantedKey {
        id: REVOKED_KEY,
        user_id: USER,
        machine_id: STAMP_MACHINE,
        hint: "rvd1",
        label: "Revoked key",
        created_at: "2026-01-01T00:00:00Z",
        last_used_at: Some("2026-01-03T04:05:06.000007Z"),
        revoked_at: Some("2026-01-04T00:00:00.5Z"),
    });
    fx.plant_key(PlantedKey {
        id: LIVE_KEY,
        user_id: USER,
        machine_id: LOCAL_MACHINE,
        hint: "liv1",
        label: "Live key",
        created_at: "2026-01-01T00:00:00Z",
        last_used_at: None,
        revoked_at: None,
    });
    fx.plant_key(PlantedKey {
        id: FOREIGN_KEY,
        user_id: OTHER_USER,
        machine_id: LOCAL_MACHINE,
        hint: "frn1",
        label: "Other user's key",
        created_at: "2025-12-31T00:00:00Z",
        last_used_at: None,
        revoked_at: None,
    });
    let expected = concat!(
        r#"{"keys":["#,
        r#"{"id":"57200000-0000-4000-8000-000000000001","hint":"liv1","label":"Live key","#,
        r#""machine_id":"57100000-0000-4000-8000-000000000001","#,
        r#""created_at":"2026-01-01T00:00:00+00:00","last_used_at":null,"revoked_at":null},"#,
        r#"{"id":"57200000-0000-4000-8000-000000000002","hint":"rvd1","label":"Revoked key","#,
        r#""machine_id":"57100000-0000-4000-8000-000000000002","#,
        r#""created_at":"2026-01-01T00:00:00+00:00","#,
        r#""last_used_at":"2026-01-03T04:05:06.000007+00:00","#,
        r#""revoked_at":"2026-01-04T00:00:00.500000+00:00"}"#,
        r#"]}"#,
    );
    let reply = fx.list(&headers(&[("Cookie", &cookie(LIVE_TOKEN))]), None);
    assert_eq!(reply.outcome(), json_answer(200, expected));
}

/// A key id that is not a UUID is not found without a statement (`_uuid_or_none`,
/// `src/gobby/storage/api_keys.py:58-62`, `:100-104`): with `api_keys` gone it still answers
/// 404 rather than the global handler's 500.
#[test]
fn delete_non_uuid_404_no_query() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant_session(LIVE_TOKEN, 3600.0);
    fx.execute("ALTER TABLE api_keys RENAME TO api_keys_moved");
    let live = headers(&[("Cookie", &cookie(LIVE_TOKEN))]);
    let replies: Vec<(&str, Outcome)> = ["not-a-uuid", "", "57200000-0000-4000-8000"]
        .into_iter()
        .map(|key_id| (key_id, fx.revoke(&live, None, key_id).outcome()))
        .collect();
    fx.execute("ALTER TABLE api_keys_moved RENAME TO api_keys");
    for (key_id, outcome) in replies {
        assert_eq!(
            outcome,
            json_answer(404, NOT_FOUND_BODY),
            "key id {key_id:?}"
        );
    }
}

/// Revoke updates only a key of the principal's user (`src/gobby/storage/api_keys.py:105-113`):
/// another user's key and an absent one are both 404, and the other user's row stays live.
#[test]
fn delete_foreign_404_row_unchanged() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant_session(LIVE_TOKEN, 3600.0);
    fx.plant_key(live_key(FOREIGN_KEY, OTHER_USER, FOREIGN_MACHINE));
    let live = headers(&[("Cookie", &cookie(LIVE_TOKEN))]);
    for key_id in [FOREIGN_KEY, ABSENT_KEY] {
        let reply = fx.revoke(&live, None, key_id);
        assert_eq!(
            reply.outcome(),
            json_answer(404, NOT_FOUND_BODY),
            "key {key_id}"
        );
    }
    assert_eq!(
        fx.revoked_at(FOREIGN_KEY),
        None,
        "the foreign key stays live"
    );
}

/// Revoking a key already revoked answers 200 and keeps its first revocation time
/// (`COALESCE(revoked_at, now())`, `src/gobby/storage/api_keys.py:105-113`). A padded or
/// upper-case id names the same key, as `uuid.UUID(key_id.strip())` reads it.
#[test]
fn delete_revoked_200() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant_session(LIVE_TOKEN, 3600.0);
    fx.plant_key(PlantedKey {
        revoked_at: Some("2026-01-02T00:00:00Z"),
        ..live_key(REVOKED_KEY, USER, LOCAL_MACHINE)
    });
    fx.plant_key(live_key(LIVE_KEY, USER, LOCAL_MACHINE));
    let first = fx.revoked_at(REVOKED_KEY);
    let live = headers(&[("Cookie", &cookie(LIVE_TOKEN))]);

    let reply = fx.revoke(&live, None, REVOKED_KEY);
    assert_eq!(
        reply.outcome(),
        json_answer(200, REVOKED_BODY),
        "revoked key"
    );
    assert_eq!(
        fx.revoked_at(REVOKED_KEY),
        first,
        "the first revocation stays"
    );

    let padded = format!(" {} ", LIVE_KEY.to_uppercase());
    let reply = fx.revoke(&live, None, &padded);
    assert_eq!(reply.outcome(), json_answer(200, REVOKED_BODY), "padded id");
    assert!(fx.revoked_at(LIVE_KEY).is_some(), "the live key is revoked");
}

/// A cookie principal mints only on this daemon's machine when its user owns it
/// (`src/gobby/servers/routes/api_keys.py:161-168`): a machine owned by the other user, and a
/// machine with no row, are 403 `machine_not_owned` and insert nothing.
#[test]
fn mint_foreign_machine_403() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant_session(LIVE_TOKEN, 3600.0);
    let live = headers(&[("Cookie", &cookie(LIVE_TOKEN))]);
    let body = r#"{"label":"foreign"}"#;
    let foreign = KeyRoutes::new(Some(Arc::clone(&fx.pool)), FOREIGN_MACHINE.to_owned());
    let absent = KeyRoutes::new(
        Some(Arc::clone(&fx.pool)),
        "57100000-0000-4000-8000-0000000000aa".to_owned(),
    );
    for (label, routes) in [("a foreign machine", &foreign), ("no machine row", &absent)] {
        let reply = fx.call_through(routes, Route::Mint, &json_headers(&live), None, body, "");
        assert_eq!(reply.outcome(), json_answer(403, NOT_OWNED_BODY), "{label}");
    }
    let user_stamp = stamp(USER, FOREIGN_MACHINE);
    let reply = fx.mint(&headers(&[]), Some(&user_stamp), body);
    assert_eq!(
        reply.outcome(),
        json_answer(403, NOT_OWNED_BODY),
        "a stamp naming a foreign machine"
    );
    assert_eq!(fx.key_count(), 0, "no key was minted");
}

/// A mint on an owned machine answers `_issued_response` with `Cache-Control: no-store`
/// (`src/gobby/servers/routes/api_keys.py:84-94`) and stores only the key's sha256 and hint
/// (`src/gobby/storage/api_keys.py:71-91`): the plaintext is a well-formed key returned once.
#[test]
fn mint_owned_machine_returns_key_once() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant_session(LIVE_TOKEN, 3600.0);
    let reply = fx.mint(
        &headers(&[("Cookie", &cookie(LIVE_TOKEN))]),
        None,
        r#"{"label":"Laptop key"}"#,
    );
    assert_eq!(
        (reply.status, reply.header(CACHE_CONTROL)),
        (200, Some("no-store".to_owned())),
        "{}",
        reply.body
    );
    let minted = reply.json();
    let key = minted["key"].as_str().unwrap_or_default().to_owned();
    assert!(
        api_key_format::parse(&key).is_some(),
        "a well-formed key: {key:?}"
    );
    let key_id = minted["key_id"].as_str().unwrap_or_default().to_owned();
    assert_eq!(
        minted,
        json!({
            "key": key,
            "key_id": key_id,
            "hint": api_key_format::hint(&key),
            "user_id": USER,
            "machine_id": LOCAL_MACHINE,
        })
    );
    let row = fx
        .client
        .query_one(
            "SELECT key_hash, key_hint, label, user_id::text, machine_id::text, \
             revoked_at IS NULL FROM api_keys WHERE id = $1::text::uuid",
            &[&key_id],
        )
        .expect("the minted row");
    let stored: (String, String, String, String, String, bool) = (
        row.get(0),
        row.get(1),
        row.get(2),
        row.get(3),
        row.get(4),
        row.get(5),
    );
    assert_eq!(
        stored,
        (
            api_key_format::hash(&key),
            api_key_format::hint(&key).to_owned(),
            "Laptop key".to_owned(),
            USER.to_owned(),
            LOCAL_MACHINE.to_owned(),
            true,
        )
    );
}

/// FastAPI decodes the body before any dependency runs, so a malformed mint body answers its
/// 422 before the principal is read: with no credential, with a garbage bearer and with a live
/// cookie alike (`fastapi/routing.py:427-441`).
#[test]
fn malformed_json_422_before_principal() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant_session(LIVE_TOKEN, 3600.0);
    for (label, request_headers) in [
        ("no credential", headers(&[])),
        (
            "a garbage bearer",
            headers(&[("Authorization", "Bearer keys-test-garbage")]),
        ),
        ("a live cookie", headers(&[("Cookie", &cookie(LIVE_TOKEN))])),
    ] {
        let reply = fx.mint(&request_headers, None, "{");
        assert_eq!(
            reply.outcome(),
            json_answer(422, MALFORMED_422_BODY),
            "{label}"
        );
    }
    assert_eq!(fx.key_count(), 0, "no key was minted");
}

/// A body that decodes but fails `MintKeyRequest` answers its 422 only after the principal
/// dependency has run: without a credential it is `missing_auth`, with a live cookie the 422
/// (`src/gobby/servers/routes/api_keys.py:63-64`, `:155-158`).
#[test]
fn schema_422_after_principal() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant_session(LIVE_TOKEN, 3600.0);
    let reply = fx.mint(&headers(&[]), None, "{}");
    assert_eq!(reply.outcome(), rejected("missing_auth"), "no credential");
    let reply = fx.mint(
        &headers(&[("Authorization", "Bearer keys-test-garbage")]),
        None,
        "{}",
    );
    assert_eq!(
        reply.outcome(),
        rejected("invalid_token"),
        "a garbage bearer"
    );
    let reply = fx.mint(&headers(&[("Cookie", &cookie(LIVE_TOKEN))]), None, "{}");
    assert_eq!(
        reply.outcome(),
        json_answer(422, MISSING_LABEL_422_BODY),
        "a live cookie"
    );
    assert_eq!(fx.key_count(), 0, "no key was minted");
}

/// The key routes run ordinary hub operations (`src/gobby/servers/routes/api_keys.py:155-187`).
/// The hub bounds a statement only under an active operation deadline
/// (`src/gobby/storage/hub/postgres_pool.py:405-425`), and no key route opens one, so each
/// statement that waits for a lock waits as long as the lock is held, then the route succeeds.
#[test]
fn statements_wait_for_locks_without_a_bound() {
    const API_KEYS: &str = "LOCK TABLE api_keys IN ACCESS EXCLUSIVE MODE";
    const MACHINES: &str = "LOCK TABLE machines IN ACCESS EXCLUSIVE MODE";
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant_key(live_key(LIVE_KEY, USER, LOCAL_MACHINE));
    let routes = fx.routes();
    let no_credential = json_headers(&headers(&[]));
    let principal = stamp(USER, LOCAL_MACHINE);
    for (route, lock) in [
        (Route::List, API_KEYS),
        (Route::Mint, MACHINES),
        (Route::Mint, API_KEYS),
        (Route::Revoke, API_KEYS),
    ] {
        let reply = fx.on(waiting_an_hour(
            fx.run.url(),
            lock,
            send(
                &routes,
                route,
                &no_credential,
                Some(&principal),
                r#"{"label":"waiting"}"#,
                LIVE_KEY,
            ),
        ));
        assert_eq!(reply.status, 200, "{route:?}, {lock}: {}", reply.body);
    }
    assert_eq!(fx.key_count(), 3, "both mints stored a key");
    assert!(fx.revoked_at(LIVE_KEY).is_some(), "the key is revoked");
}
