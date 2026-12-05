//! `GET /api/auth/status` and `POST /api/auth/logout` against Python's `auth_status` and
//! `logout` (`src/gobby/servers/routes/auth.py:181-198`).
//!
//! Status resolves the request's own credentials in the order of `AuthService.authenticate`
//! (`src/gobby/servers/auth_service.py:296-331`) and `_legacy_rejection` (`:461-480`): a
//! session selector beside break-glass, a stamped key or the exact machine bearer is refused;
//! then break-glass, the stamp, a bearer-scheme `Authorization`, the `gobby_session` cookie.
//! Any refusal reads as `{"authenticated":false}`. Logout reads only the cookie and deletes its
//! row whatever its expiry (`src/gobby/storage/auth.py:86-91`).
//!
//! Each test runs on its own migrated run database on the isolated test hub, with one user and
//! a temporary Gobby home holding an owner-only `break_glass` file and a bootstrap file whose
//! `api_key` is the machine key. A database error answers Python's global handler bodies
//! (`src/gobby/servers/exception_handlers.py:74-145`).

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::header::{CONTENT_TYPE, SET_COOKIE};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Response};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::session_credential::SESSION_SELECTOR_HEADERS;
use gobby_daemon::auth_family::status::{StatusRequest, StatusRoutes};
use gobby_test_support::database::RunDatabase;
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use time::{OffsetDateTime, PrimitiveDateTime};
use tokio::runtime::Runtime;

use crate::fixture_database::ready_database;

const USER: &str = "55000000-0000-4000-8000-000000000001";
const LOOPBACK: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const LAN_PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 20));

const BREAK_GLASS: &str = "status-test-break-glass";
const MACHINE_KEY: &str = "status-test-machine-key";
const LIVE_TOKEN: &str = "status-test-live-token";
const OTHER_TOKEN: &str = "status-test-other-token";
const EXPIRED_TOKEN: &str = "status-test-expired-token";
const UNKNOWN_TOKEN: &str = "status-test-unknown-token";

/// `{"authenticated": true}` and `false` as Python's `JSONResponse` renders them
/// (`src/gobby/servers/routes/auth.py:194-198`).
const TRUE_BODY: &str = r#"{"authenticated":true}"#;
const FALSE_BODY: &str = r#"{"authenticated":false}"#;
/// Logout's body (`src/gobby/servers/routes/auth.py:190`).
const LOGOUT_BODY: &str = r#"{"ok":true}"#;
/// The global handler's pool-outage 503 (`src/gobby/servers/exception_handlers.py:107-119`).
const HUB_UNAVAILABLE_BODY: &str = r#"{"status":"error","message":"Hub temporarily unavailable"}"#;
/// The global handler's 500 for any other error (`src/gobby/servers/exception_handlers.py:121-145`).
const INTERNAL_ERROR_BODY: &str =
    r#"{"status":"error","message":"Internal server error","error_logged":true}"#;

/// A run database with one user, a sync client for planting and reading rows, a pool, and a
/// Gobby home. Fields drop in order, the database last.
struct Fixture {
    pool: Arc<Pool>,
    client: postgres::Client,
    home: TempDir,
    runtime: Runtime,
    _run: RunDatabase,
}

impl Fixture {
    /// `None` after a skip line when `DATABASE_URL` is unset.
    fn open() -> Option<Self> {
        let run = ready_database()?;
        let mut client =
            connect_readwrite_without_grant(run.url()).expect("connect the run database");
        client
            .execute(
                "INSERT INTO users (id, email, name, password_hash) \
                 VALUES ($1::text::uuid, 'status@example.test', 'Fixture', 'unused')",
                &[&USER],
            )
            .expect("insert the user");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a tokio runtime");
        let pool = runtime.block_on(async { pool_for(run.url()) });
        let home = tempfile::tempdir().expect("a Gobby home");
        write_owner_only(&home.path().join("break_glass"), BREAK_GLASS);
        write_owner_only(
            &home.path().join("bootstrap.yaml"),
            &format!("api_key: {MACHINE_KEY}\n"),
        );
        Some(Self {
            pool: Arc::new(pool),
            client,
            home,
            runtime,
            _run: run,
        })
    }

    fn on<T>(&self, future: impl Future<Output = T>) -> T {
        self.runtime.block_on(future)
    }

    /// The routes over this database and home.
    fn routes(&self) -> StatusRoutes {
        self.routes_over(Arc::clone(&self.pool))
    }

    /// The routes over `pool`, with this fixture's home.
    fn routes_over(&self, pool: Arc<Pool>) -> StatusRoutes {
        StatusRoutes::new(
            Some(pool),
            Some(self.home.path().to_path_buf()),
            self.home.path().join("bootstrap.yaml"),
        )
    }

    /// The routes over a pool whose hub never answers: nothing listens on its port.
    fn routes_without_hub(&self) -> StatusRoutes {
        let url = "postgresql://gobby_test:gobby_test@127.0.0.1:9/gobby_test";
        let pool = self.on(async { pool_for(url) });
        self.routes_over(Arc::new(pool))
    }

    /// Plant a session row for `token` that expires `seconds` from the database's `now()`.
    fn plant(&mut self, token: &str, seconds: f64) {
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

    fn has_row(&mut self, token: &str) -> bool {
        self.client
            .query_one(
                "SELECT count(*) FROM auth_sessions WHERE token_hash = $1",
                &[&sha256_hex(token)],
            )
            .expect("count the token's rows")
            .get::<_, i64>(0)
            == 1
    }

    fn total_rows(&mut self) -> i64 {
        self.client
            .query_one("SELECT count(*) FROM auth_sessions", &[])
            .expect("count rows")
            .get(0)
    }

    fn execute(&mut self, statement: &str) {
        self.client.execute(statement, &[]).expect(statement);
    }

    /// One status answer from `peer`, stamped or not, through `routes`.
    fn status_through(
        &self,
        routes: &StatusRoutes,
        headers: &HeaderMap,
        peer: IpAddr,
        stamped: bool,
    ) -> Answer {
        self.on(async {
            answer(
                routes
                    .status(StatusRequest {
                        headers,
                        peer: Some(peer),
                        stamped,
                        class_b: false,
                    })
                    .await,
            )
            .await
        })
    }

    /// One status answer from `peer`, stamped or not.
    fn status_from(&self, headers: &HeaderMap, peer: IpAddr, stamped: bool) -> Answer {
        self.status_through(&self.routes(), headers, peer, stamped)
    }

    /// One unstamped status answer from loopback.
    fn status(&self, headers: &HeaderMap) -> Answer {
        self.status_from(headers, LOOPBACK, false)
    }

    fn logout_through(&self, routes: &StatusRoutes, headers: &HeaderMap) -> Answer {
        self.on(async { answer(routes.logout(headers, None).await).await })
    }

    fn logout(&self, headers: &HeaderMap) -> Answer {
        self.logout_through(&self.routes(), headers)
    }
}

fn pool_for(url: &str) -> Pool {
    Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-auth-status-test".into(),
            acquire_timeout: Duration::from_secs(2),
        },
    )
    .expect("a pool")
}

#[cfg(unix)]
fn write_owner_only(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(path, text).expect("write an owner-only file");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .expect("make it owner-only");
}

#[cfg(not(unix))]
fn write_owner_only(path: &Path, text: &str) {
    std::fs::write(path, text).expect("write an owner-only file");
}

fn sha256_hex(token: &str) -> String {
    Sha256::digest(token.as_bytes())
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

fn cookie(token: &str) -> String {
    format!("gobby_session={token}")
}

/// What a test compares of an answer: status, content type, how many cookies it sets, body.
#[derive(Debug, PartialEq, Eq)]
struct Outcome {
    status: u16,
    content_type: Option<String>,
    set_cookies: usize,
    body: String,
}

/// Status's 200 `{"authenticated": <value>}`, which sets no cookie.
fn authenticated(value: bool) -> Outcome {
    Outcome {
        status: 200,
        content_type: Some("application/json".to_owned()),
        set_cookies: 0,
        body: if value { TRUE_BODY } else { FALSE_BODY }.to_owned(),
    }
}

/// A global handler answer, which sets no cookie: the exception escapes before the route
/// builds its response.
fn handler_error(status: u16, body: &str) -> Outcome {
    Outcome {
        status,
        content_type: Some("application/json".to_owned()),
        set_cookies: 0,
        body: body.to_owned(),
    }
}

/// Logout's 200 `{"ok": true}` with its one cleared cookie.
fn logged_out() -> Outcome {
    Outcome {
        status: 200,
        content_type: Some("application/json".to_owned()),
        set_cookies: 1,
        body: LOGOUT_BODY.to_owned(),
    }
}

/// One answer as the tests read it.
struct Answer {
    status: u16,
    headers: HeaderMap,
    body: String,
}

impl Answer {
    fn set_cookies(&self) -> Vec<&str> {
        self.headers
            .get_all(SET_COOKIE)
            .iter()
            .map(|value| value.to_str().expect("an ASCII Set-Cookie"))
            .collect()
    }

    fn outcome(&self) -> Outcome {
        Outcome {
            status: self.status,
            content_type: self
                .headers
                .get(CONTENT_TYPE)
                .map(|value| value.to_str().expect("an ASCII header").to_owned()),
            set_cookies: self.set_cookies().len(),
            body: self.body.clone(),
        }
    }

    /// The one Set-Cookie line split as Starlette's `delete_cookie` writes it:
    /// `gobby_session=""; expires=<now>; Max-Age=0; Path=/; SameSite=lax`
    /// (`src/gobby/servers/routes/auth.py:190-191`). Returns the value before `expires`, how
    /// far `expires` is from now in seconds, and the attributes after it.
    fn cleared_cookie(&self) -> (String, i64, String) {
        let cookies = self.set_cookies();
        let line = cookies.first().copied().unwrap_or_default();
        let Some((value, rest)) = line.split_once("; expires=") else {
            return (line.to_owned(), i64::MAX, String::new());
        };
        let (date, attributes) = rest.split_once("; ").unwrap_or((rest, ""));
        let format = time::format_description::parse(
            "[weekday repr:short], [day] [month repr:short] [year] [hour]:[minute]:[second] GMT",
        )
        .expect("the IMF-fixdate format");
        let skew = PrimitiveDateTime::parse(date, &format).map_or(i64::MAX, |expires| {
            (OffsetDateTime::now_utc() - expires.assume_utc())
                .whole_seconds()
                .abs()
        });
        (value.to_owned(), skew, attributes.to_owned())
    }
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

/// A session selector beside break-glass, a stamped key or a bearer that is exactly the
/// machine key is refused before any of them is read, so status is false
/// (`src/gobby/servers/auth_service.py:324-331`, `:537-569`). Break-glass alone and the stamp
/// alone are true, and a selector beside a cookie alone is not refused.
#[test]
fn selector_beside_unbound_credential_false() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant(LIVE_TOKEN, 3600.0);
    let live = cookie(LIVE_TOKEN);
    let machine_bearer = format!("Bearer {MACHINE_KEY}");
    for selector in SESSION_SELECTOR_HEADERS {
        let reply = fx.status(&headers(&[
            (selector, "7b000000-0000-4000-8000-000000000001"),
            ("X-Gobby-Break-Glass", BREAK_GLASS),
        ]));
        assert_eq!(
            reply.outcome(),
            authenticated(false),
            "{selector} beside break-glass"
        );

        let reply = fx.status_from(&headers(&[(selector, "")]), LOOPBACK, true);
        assert_eq!(
            reply.outcome(),
            authenticated(false),
            "{selector} beside the stamp"
        );

        let reply = fx.status(&headers(&[
            (selector, "x"),
            ("Authorization", &machine_bearer),
            ("Cookie", &live),
        ]));
        assert_eq!(
            reply.outcome(),
            authenticated(false),
            "{selector} beside the machine bearer and a live cookie"
        );

        let reply = fx.status(&headers(&[(selector, "x"), ("Cookie", &live)]));
        assert_eq!(
            reply.outcome(),
            authenticated(true),
            "{selector} beside a live cookie alone"
        );
    }
    let reply = fx.status(&headers(&[("X-Gobby-Break-Glass", BREAK_GLASS)]));
    assert_eq!(reply.outcome(), authenticated(true), "break-glass alone");
    let reply = fx.status_from(&HeaderMap::new(), LOOPBACK, true);
    assert_eq!(reply.outcome(), authenticated(true), "the stamp alone");
}

/// Break-glass is read before a bearer and before the cookie, so a garbage bearer or an
/// unknown cookie beside it does not refuse it (`src/gobby/servers/auth_service.py:461-464`).
#[test]
fn break_glass_beats_bearer_and_cookie_true() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let unknown = cookie(UNKNOWN_TOKEN);
    for (label, extra) in [
        (
            "garbage bearer",
            ("Authorization", "Bearer status-test-garbage"),
        ),
        ("bare bearer", ("Authorization", "Bearer")),
        ("unknown cookie", ("Cookie", unknown.as_str())),
    ] {
        let reply = fx.status(&headers(&[("X-Gobby-Break-Glass", BREAK_GLASS), extra]));
        assert_eq!(reply.outcome(), authenticated(true), "{label}");
    }
}

/// A stamped key is read before a bearer and before the cookie, so a garbage bearer or an
/// unknown cookie beside it does not refuse it (`src/gobby/servers/auth_service.py:465-466`).
#[test]
fn stamp_beats_bearer_and_cookie_true() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let unknown = cookie(UNKNOWN_TOKEN);
    for (label, extra) in [
        (
            "garbage bearer",
            ("Authorization", "Bearer status-test-garbage"),
        ),
        ("bare bearer", ("Authorization", "Bearer")),
        ("unknown cookie", ("Cookie", unknown.as_str())),
    ] {
        let reply = fx.status_from(&headers(&[extra]), LOOPBACK, true);
        assert_eq!(reply.outcome(), authenticated(true), "{label}");
    }
}

/// A bearer-scheme `Authorization` that is not a key decides before the cookie: a bare
/// `Bearer` is `missing_auth`, and any other token, a capability-shaped one or the machine key
/// unstamped included, is refused by classification (`src/gobby/servers/auth_service.py:467-474`,
/// `:652-672`). The scheme is matched case-insensitively. The live cookie beside it is never
/// read, so its row stays.
#[test]
fn non_key_bearer_false_before_cookie() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant(LIVE_TOKEN, 3600.0);
    let live = cookie(LIVE_TOKEN);
    let machine_bearer = format!("Bearer {MACHINE_KEY}");
    for authorization in [
        "Bearer",
        "bearer status-test-garbage",
        "BEARER   status-test-garbage",
        "Bearer gobby-agent-v1.status-test-unsigned-body",
        machine_bearer.as_str(),
    ] {
        let reply = fx.status(&headers(&[
            ("Authorization", authorization),
            ("Cookie", &live),
        ]));
        assert_eq!(reply.outcome(), authenticated(false), "{authorization}");
    }
    assert!(fx.has_row(LIVE_TOKEN), "the cookie's row is untouched");
}

/// With no break-glass, stamp or bearer, the `gobby_session` cookie decides through
/// `validate_session`: a live row is true, a cookie no row names is false, and an
/// `Authorization` that is not the bearer scheme does not stop the cookie being read
/// (`src/gobby/servers/auth_service.py:467-478`, `src/gobby/storage/auth.py:55-72`). An empty
/// cookie value is false without a query, so it stays false with the table gone.
#[test]
fn cookie_decides_after_bearer() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant(LIVE_TOKEN, 3600.0);
    let live = cookie(LIVE_TOKEN);
    let unknown = cookie(UNKNOWN_TOKEN);
    let reply = fx.status(&headers(&[("Cookie", &live)]));
    assert_eq!(reply.outcome(), authenticated(true), "a live cookie");
    let reply = fx.status(&headers(&[("Cookie", &unknown)]));
    assert_eq!(reply.outcome(), authenticated(false), "an unknown cookie");
    let reply = fx.status(&headers(&[
        ("Authorization", "Basic c3RhdHVzOnRlc3Q="),
        ("Cookie", &live),
    ]));
    assert_eq!(
        reply.outcome(),
        authenticated(true),
        "a basic scheme beside a live cookie"
    );
    let reply = fx.status(&headers(&[("Cookie", &format!("other=1; {live}"))]));
    assert_eq!(
        reply.outcome(),
        authenticated(true),
        "the session cookie among others"
    );
    assert!(fx.has_row(LIVE_TOKEN), "a live row is kept");

    fx.execute("ALTER TABLE auth_sessions RENAME TO auth_sessions_moved");
    let reply = fx.status(&headers(&[("Cookie", "gobby_session=")]));
    fx.execute("ALTER TABLE auth_sessions_moved RENAME TO auth_sessions");
    assert_eq!(
        reply.outcome(),
        authenticated(false),
        "an empty cookie value"
    );
}

/// A request with no credential at all is false (`src/gobby/servers/auth_service.py:480`).
#[test]
fn no_credentials_false() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let reply = fx.status(&HeaderMap::new());
    assert_eq!(reply.outcome(), authenticated(false), "no headers");
    let reply = fx.status(&headers(&[
        ("Origin", "http://localhost:5173"),
        ("Cookie", "other=1"),
        ("X-Gobby-Break-Glass", "status-test-wrong"),
    ]));
    assert_eq!(
        reply.outcome(),
        authenticated(false),
        "no credential among other headers"
    );
}

/// A valid cookie beside `Authorization: Bearer garbage` is false: the bearer is refused and
/// the cookie is never read (`src/gobby/servers/auth_service.py:467-474`). This is the recorded
/// `auth_status_invalid_bearer_garbage` answer.
#[test]
fn valid_cookie_with_garbage_bearer_false() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant(LIVE_TOKEN, 3600.0);
    let reply = fx.status(&headers(&[("Cookie", &cookie(LIVE_TOKEN))]));
    assert_eq!(reply.outcome(), authenticated(true), "the cookie alone");
    let reply = fx.status(&headers(&[
        ("Authorization", "Bearer callers-replay-garbage"),
        ("Cookie", &cookie(LIVE_TOKEN)),
    ]));
    assert_eq!(
        reply.outcome(),
        authenticated(false),
        "the cookie beside a garbage bearer"
    );
    assert!(fx.has_row(LIVE_TOKEN));
}

/// An expired cookie is false, and `validate_session` deletes its row on the read; other rows
/// stay (`src/gobby/storage/auth.py:68-70`).
#[test]
fn expired_cookie_deleted() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant(EXPIRED_TOKEN, -60.0);
    fx.plant(OTHER_TOKEN, 3600.0);
    let reply = fx.status(&headers(&[("Cookie", &cookie(EXPIRED_TOKEN))]));
    assert_eq!(reply.outcome(), authenticated(false), "an expired cookie");
    assert!(!fx.has_row(EXPIRED_TOKEN), "the expired row is deleted");
    assert!(fx.has_row(OTHER_TOKEN), "the live row is kept");
    assert_eq!(fx.total_rows(), 1);
}

#[test]
fn stale_authority_keeps_expired_cookie_unauthenticated() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant(EXPIRED_TOKEN, -60.0);
    fx.pool.revoke_fence();

    let reply = fx.status(&headers(&[("Cookie", &cookie(EXPIRED_TOKEN))]));

    assert_eq!(
        (reply.outcome(), fx.has_row(EXPIRED_TOKEN)),
        (authenticated(false), true)
    );
}

/// Break-glass alone is true: a loopback peer whose first `X-Gobby-Break-Glass` value matches
/// the owner-only `break_glass` file (`src/gobby/servers/auth_service.py:591-600`). A wrong
/// value, or the right value from a LAN peer, is no credential, so false.
#[test]
fn break_glass_alone_true() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let reply = fx.status(&headers(&[("X-Gobby-Break-Glass", BREAK_GLASS)]));
    assert_eq!(
        reply.outcome(),
        authenticated(true),
        "break-glass from loopback"
    );
    let reply = fx.status(&headers(&[("X-Gobby-Break-Glass", "status-test-wrong")]));
    assert_eq!(
        reply.outcome(),
        authenticated(false),
        "a wrong break-glass value"
    );
    let reply = fx.status_from(
        &headers(&[("X-Gobby-Break-Glass", BREAK_GLASS)]),
        LAN_PEER,
        false,
    );
    assert_eq!(
        reply.outcome(),
        authenticated(false),
        "break-glass from a LAN peer"
    );
}

/// A hub pool outage on the cookie lookup answers the global handler's 503
/// `{"status":"error","message":"Hub temporarily unavailable"}`
/// (`src/gobby/servers/exception_handlers.py:107-119`). Status raises from `validate_session`,
/// with no handler of its own (`src/gobby/servers/routes/auth.py:194-198`). A request that
/// reaches no lookup still answers.
#[test]
fn status_pool_unavailable_503_hub_body() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let routes = fx.routes_without_hub();
    let reply = fx.status_through(
        &routes,
        &headers(&[("Cookie", &cookie(LIVE_TOKEN))]),
        LOOPBACK,
        false,
    );
    assert_eq!(
        reply.outcome(),
        handler_error(503, HUB_UNAVAILABLE_BODY),
        "a cookie with no hub"
    );
    let reply = fx.status_through(&routes, &HeaderMap::new(), LOOPBACK, false);
    assert_eq!(
        reply.outcome(),
        authenticated(false),
        "no credential with no hub"
    );
    let reply = fx.status_through(
        &routes,
        &headers(&[("X-Gobby-Break-Glass", BREAK_GLASS)]),
        LOOPBACK,
        false,
    );
    assert_eq!(
        reply.outcome(),
        authenticated(true),
        "break-glass with no hub"
    );
}

/// Any other database error on the cookie lookup answers the global handler's 500
/// `{"status":"error","message":"Internal server error","error_logged":true}`
/// (`src/gobby/servers/exception_handlers.py:121-145`).
#[test]
fn status_other_db_error_500() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.execute("ALTER TABLE auth_sessions RENAME TO auth_sessions_moved");
    let missing = fx.status(&headers(&[("Cookie", &cookie(LIVE_TOKEN))]));
    let break_glass = fx.status(&headers(&[("X-Gobby-Break-Glass", BREAK_GLASS)]));
    fx.execute("ALTER TABLE auth_sessions_moved RENAME TO auth_sessions");
    assert_eq!(
        missing.outcome(),
        handler_error(500, INTERNAL_ERROR_BODY),
        "a missing table"
    );
    assert_eq!(
        break_glass.outcome(),
        authenticated(true),
        "break-glass reads no table"
    );
}

/// Logout deletes the row its cookie names whatever its expiry, live or expired, and leaves
/// every other row (`src/gobby/servers/routes/auth.py:181-192`, `src/gobby/storage/auth.py:86-91`).
/// The answer clears the cookie as Starlette's `delete_cookie` does: an empty quoted value,
/// `expires` now, `Max-Age=0; Path=/; SameSite=lax`.
#[test]
fn deletes_whatever_expiry() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant(LIVE_TOKEN, 3600.0);
    fx.plant(EXPIRED_TOKEN, -60.0);
    fx.plant(OTHER_TOKEN, 3600.0);
    let reply = fx.logout(&headers(&[("Cookie", &cookie(LIVE_TOKEN))]));
    assert_eq!(reply.outcome(), logged_out(), "a live cookie");
    let (value, skew, attributes) = reply.cleared_cookie();
    assert_eq!(value, "gobby_session=\"\"");
    assert!(skew <= 5, "expires is now, {skew} s off");
    assert_eq!(attributes, "Max-Age=0; Path=/; SameSite=lax");
    assert!(!fx.has_row(LIVE_TOKEN), "the live row is deleted");

    let reply = fx.logout(&headers(&[("Cookie", &cookie(EXPIRED_TOKEN))]));
    assert_eq!(reply.outcome(), logged_out(), "an expired cookie");
    assert!(!fx.has_row(EXPIRED_TOKEN), "the expired row is deleted");
    assert!(fx.has_row(OTHER_TOKEN), "another session's row is kept");
    assert_eq!(fx.total_rows(), 1);
}

/// A cookie no row names is still a 200 that clears the cookie and deletes nothing. An absent
/// or empty cookie makes no database call at all (`if token:`,
/// `src/gobby/servers/routes/auth.py:184-188`), so it answers the same with the table gone.
#[test]
fn wrong_cookie_200_noop() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant(OTHER_TOKEN, 3600.0);
    let reply = fx.logout(&headers(&[("Cookie", &cookie(UNKNOWN_TOKEN))]));
    assert_eq!(reply.outcome(), logged_out(), "an unknown cookie");
    assert_eq!(fx.total_rows(), 1, "nothing is deleted");

    fx.execute("ALTER TABLE auth_sessions RENAME TO auth_sessions_moved");
    let absent = fx.logout(&HeaderMap::new());
    let empty = fx.logout(&headers(&[("Cookie", "gobby_session=")]));
    fx.execute("ALTER TABLE auth_sessions_moved RENAME TO auth_sessions");
    assert_eq!(
        absent.outcome(),
        logged_out(),
        "no cookie with the table gone"
    );
    assert_eq!(
        empty.outcome(),
        logged_out(),
        "an empty cookie with the table gone"
    );
    assert_eq!(fx.total_rows(), 1);
}

/// Logout reads the `gobby_session` cookie alone: a bearer beside it does not stop the delete,
/// as it stops status reading the cookie, and break-glass or a bearer without a cookie deletes
/// nothing (`src/gobby/servers/routes/auth.py:181-192`).
#[test]
fn ignores_authorization_and_break_glass() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant(LIVE_TOKEN, 3600.0);
    fx.plant(OTHER_TOKEN, 3600.0);
    let reply = fx.logout(&headers(&[
        ("Authorization", "Bearer status-test-garbage"),
        ("X-Gobby-Break-Glass", BREAK_GLASS),
        ("Cookie", &cookie(LIVE_TOKEN)),
    ]));
    assert_eq!(
        reply.outcome(),
        logged_out(),
        "a cookie beside a bearer and break-glass"
    );
    assert!(!fx.has_row(LIVE_TOKEN), "the cookie's row is deleted");

    let reply = fx.logout(&headers(&[
        ("Authorization", &format!("Bearer {MACHINE_KEY}")),
        ("X-Gobby-Break-Glass", BREAK_GLASS),
    ]));
    assert_eq!(
        reply.outcome(),
        logged_out(),
        "a bearer and break-glass without a cookie"
    );
    assert!(fx.has_row(OTHER_TOKEN), "no other row is deleted");
    assert_eq!(fx.total_rows(), 1);
}

/// A database error on the delete answers the global handler's 500, and a hub pool outage its
/// 503, with no cookie cleared: the exception escapes before the response is built
/// (`src/gobby/servers/routes/auth.py:186-191`, `src/gobby/servers/exception_handlers.py:107-145`).
#[test]
fn logout_db_error_500() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant(LIVE_TOKEN, 3600.0);
    fx.execute("ALTER TABLE auth_sessions RENAME TO auth_sessions_moved");
    let reply = fx.logout(&headers(&[("Cookie", &cookie(LIVE_TOKEN))]));
    fx.execute("ALTER TABLE auth_sessions_moved RENAME TO auth_sessions");
    assert_eq!(
        reply.outcome(),
        handler_error(500, INTERNAL_ERROR_BODY),
        "a missing table"
    );
    assert!(fx.has_row(LIVE_TOKEN), "the row is kept");

    let routes = fx.routes_without_hub();
    let reply = fx.logout_through(&routes, &headers(&[("Cookie", &cookie(LIVE_TOKEN))]));
    assert_eq!(
        reply.outcome(),
        handler_error(503, HUB_UNAVAILABLE_BODY),
        "no hub"
    );
}
