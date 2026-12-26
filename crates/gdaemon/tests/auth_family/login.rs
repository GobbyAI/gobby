//! `POST /api/auth/login` against Python's `login` (`src/gobby/servers/routes/auth.py:137-179`).
//!
//! Each test runs on its own migrated run database on the isolated test hub, with one user
//! planted as Python's `LocalUserManager.create` stores it. Most tests verify passwords
//! through a cheap stand-in derivation over the canonical hash format, so they spend no
//! Argon2id time; `row_hash_matches_cookie` verifies a Python-minted Argon2id hash.

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::header::{CONTENT_TYPE, RETRY_AFTER, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use gobby_core::database_concurrency::MIN_EXECUTOR_WORKERS;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::auth_family::limiter::{KeyConfig, LoginLimiter, MonotonicClock};
use gobby_daemon::auth_family::login::Login;
use gobby_daemon::auth_family::password::{Argon2idKdf, DIGEST_LEN, PasswordKdf};
use gobby_daemon::ui_serving::config::UiSettings;
use gobby_test_support::database::RunDatabase;
use http_body_util::BodyExt;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::runtime::Runtime;
use tokio::sync::Semaphore;

use super::sessions::waiting_an_hour;
use crate::fixture_database::ready_database;

const USER: &str = "53000000-0000-4000-8000-000000000001";
const EMAIL: &str = "login@example.test";
const PASSWORD: &str = "fixture-password";
const PEER: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

/// Minted by Python's `hash_password("python-minted-password", salt=b"gobby-py-salt-16")`
/// (`src/gobby/identity.py:74-86`).
const PYTHON_HASH: &str = "$argon2id$v=19$m=65536,t=3,p=4$Z29iYnktcHktc2FsdC0xNg$TmyNJi5L+Dwrgm17YnAmQcCyNaSvnM4YRiwicE50Nqg";
const PYTHON_PASSWORD: &str = "python-minted-password";

/// The salt of `DUMMY_PASSWORD_HASH` (`src/gobby/identity.py:26-29`).
const DUMMY_SALT: &[u8] = b"gobby-dummy-salt";
/// The salt of every stand-in hash the fixture plants.
const FIXTURE_SALT: &[u8] = b"gobby-login-salt";

/// `{"ok": false, "error": "Invalid email or password"}` as Python's `JSONResponse` renders it
/// (`src/gobby/servers/routes/auth.py:149-152`).
const INVALID_BODY: &str = r#"{"ok":false,"error":"Invalid email or password"}"#;
/// The 429 body (`src/gobby/servers/routes/auth.py:124-129`).
const LOCKOUT_BODY: &str = r#"{"ok":false,"error":"Too many failed login attempts"}"#;

/// A cheap derivation standing in for Argon2id: sha256 over the salt and the password. It
/// records every salt it derives under, so a test can tell which stored hash was checked.
#[derive(Default)]
struct StandInKdf {
    salts: Mutex<Vec<Vec<u8>>>,
}

impl StandInKdf {
    fn salts(&self) -> Vec<Vec<u8>> {
        self.salts.lock().expect("salts").clone()
    }
}

pub(super) fn stand_in_digest(password: &[u8], salt: &[u8]) -> [u8; DIGEST_LEN] {
    let mut digest = Sha256::new();
    digest.update(salt);
    digest.update(password);
    digest.finalize().into()
}

impl PasswordKdf for StandInKdf {
    fn derive(&self, password: &[u8], salt: &[u8]) -> [u8; DIGEST_LEN] {
        self.salts.lock().expect("salts").push(salt.to_vec());
        stand_in_digest(password, salt)
    }
}

/// The canonical Argon2id encoding of `password` under the stand-in derivation.
pub(super) fn stand_in_hash(password: &str) -> String {
    format!(
        "$argon2id$v=19$m=65536,t=3,p=4${}${}",
        STANDARD_NO_PAD.encode(FIXTURE_SALT),
        STANDARD_NO_PAD.encode(stand_in_digest(password.as_bytes(), FIXTURE_SALT))
    )
}

/// A monotonic clock that moves only when a test advances it.
#[derive(Clone)]
struct TestClock(Arc<Mutex<Instant>>);

impl TestClock {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    fn advance(&self, by: Duration) {
        *self.0.lock().expect("clock") += by;
    }
}

impl MonotonicClock for TestClock {
    fn now(&self) -> Instant {
        *self.0.lock().expect("clock")
    }
}

/// A run database with one user, a sync client for reading rows, and a pool for login.
/// Fields drop in order, the database last.
struct Fixture {
    pool: Arc<Pool>,
    client: postgres::Client,
    runtime: Runtime,
    run: RunDatabase,
}

impl Fixture {
    /// `None` after a skip line when `DATABASE_URL` is unset.
    fn open(password_hash: &str) -> Option<Self> {
        let run = ready_database()?;
        let mut client =
            connect_readwrite_without_grant(run.url()).expect("connect the run database");
        client
            .execute(
                "INSERT INTO users (id, email, name, password_hash) \
                 VALUES ($1::text::uuid, $2, 'Fixture', $3)",
                &[&USER, &EMAIL, &password_hash],
            )
            .expect("insert the user");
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

    /// Login over this database with `kdf`, the smallest executor the resolver admits, and a
    /// limiter on `clock`.
    fn login<K: PasswordKdf + Send + Sync + 'static>(
        &self,
        kdf: Arc<K>,
        clock: TestClock,
    ) -> Login<K, TestClock> {
        Login::new(
            Some(Arc::clone(&self.pool)),
            Arc::new(Semaphore::new(MIN_EXECUTOR_WORKERS as usize)),
            Arc::new(LoginLimiter::with_clock(clock)),
            kdf,
        )
    }

    /// The user, expiry offset from the database's `now()` in seconds, and remember-me flag
    /// of the row whose `token_hash` is `hash`.
    fn row(&mut self, hash: &str) -> Option<(String, f64, bool)> {
        self.client
            .query_opt(
                "SELECT user_id::text, extract(epoch FROM expires_at - now())::float8, \
                 remember_me FROM auth_sessions WHERE token_hash = $1",
                &[&hash],
            )
            .expect("read the session row")
            .map(|row| (row.get(0), row.get(1), row.get(2)))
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
}

fn pool_for(url: &str) -> Pool {
    Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-auth-login-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("a pool")
}

/// Collects formatted log output.
#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("logs").extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Logs {
    /// The auth family's records since the last call, each cut before its `error` field.
    fn take(&self) -> Vec<String> {
        let bytes = std::mem::take(&mut *self.0.lock().expect("logs"));
        String::from_utf8(bytes)
            .expect("UTF-8 logs")
            .lines()
            .filter(|line| line.contains(" gobby_daemon::auth_family::"))
            .map(|line| {
                let record = line.split(" error=").next().unwrap_or(line);
                record.trim_start().to_owned()
            })
            .collect()
    }
}

/// One answer as the tests read it.
struct Answer {
    status: u16,
    headers: HeaderMap,
    body: String,
}

impl Answer {
    fn header(&self, name: impl axum::http::header::AsHeaderName) -> Option<&str> {
        self.headers
            .get(name)
            .map(|value| value.to_str().expect("an ASCII header"))
    }

    fn set_cookies(&self) -> Vec<&str> {
        self.headers
            .get_all(SET_COOKIE)
            .iter()
            .map(|value| value.to_str().expect("an ASCII Set-Cookie"))
            .collect()
    }

    /// The `gobby_session` token the one Set-Cookie line carries, with its attributes.
    fn session_cookie(&self) -> (String, String) {
        let cookies = self.set_cookies();
        assert_eq!(cookies.len(), 1, "one Set-Cookie line: {cookies:?}");
        let (pair, attributes) = cookies[0].split_once("; ").expect("attributes follow");
        let token = pair
            .strip_prefix("gobby_session=")
            .expect("the gobby_session cookie");
        (token.to_owned(), attributes.to_owned())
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

fn json_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers
}

fn credentials(email: &str, password: &str, remember_me: bool) -> Body {
    Body::from(
        json!({"email": email, "password": password, "remember_me": remember_me}).to_string(),
    )
}

/// Send one login with Python's default configuration (`ui_exposure.mode` off, loopback
/// `bind_host`).
async fn post<K, C>(login: &Login<K, C>, body: Body) -> Answer
where
    K: PasswordKdf + Send + Sync + 'static,
    C: MonotonicClock + 'static,
{
    let settings = UiSettings::from_values(&Map::new());
    let config = KeyConfig {
        settings: &settings,
        bind_host: "127.0.0.1",
    };
    answer(
        login
            .serve(Some(PEER), Some(config), &json_headers(), body)
            .await,
    )
    .await
}

fn sha256_hex(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn is_session_token(token: &str) -> bool {
    token.len() == 64
        && token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// A successful login answers 200 `{"ok": true}` and sets `gobby_session` to a fresh
/// `os.urandom(32).hex()` token whose sha256 hex is the new row's `token_hash`, owned by the
/// user (`src/gobby/servers/routes/auth.py:162-179`, `src/gobby/storage/auth.py:28-53`). The
/// cookie line is Starlette's: `HttpOnly; Path=/; SameSite=lax`, no `Max-Age` without
/// remember-me and no `Secure`. The password is checked against a Python-minted Argon2id hash
/// through the production derivation, and the email matches case-insensitively after
/// Python's strip (`src/gobby/storage/users.py:113-119`).
#[test]
fn row_hash_matches_cookie() {
    let Some(mut fx) = Fixture::open(PYTHON_HASH) else {
        return;
    };
    let login = fx.login(Arc::new(Argon2idKdf), TestClock::new());
    let reply = fx.on(post(
        &login,
        credentials(" LOGIN@Example.TEST ", PYTHON_PASSWORD, false),
    ));
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.body, r#"{"ok":true}"#);
    assert_eq!(reply.header(CONTENT_TYPE), Some("application/json"));
    let (token, attributes) = reply.session_cookie();
    assert!(is_session_token(&token), "token {token:?}");
    assert_eq!(attributes, "HttpOnly; Path=/; SameSite=lax");
    let (user, _, remember_me) = fx.row(&sha256_hex(&token)).expect("the token's row");
    assert_eq!(user, USER);
    assert!(!remember_me);
    assert_eq!(fx.total_rows(), 1, "only the hash is stored, in one row");

    // A second login opens a second session with another token.
    let again = fx.on(post(&login, credentials(EMAIL, PYTHON_PASSWORD, false)));
    let (second, _) = again.session_cookie();
    assert_ne!(second, token);
    assert_eq!(fx.total_rows(), 2);
}

/// The row expires 12 hours out, or 30 days with remember-me, and only remember-me adds
/// `Max-Age=2592000` to the cookie (`src/gobby/servers/routes/auth.py:174-175`,
/// `src/gobby/storage/auth.py:14-15`). The expiry is read against the database's clock to
/// within 5 seconds.
#[test]
fn ttl_12h_and_30d_within_5s() {
    let Some(mut fx) = Fixture::open(&stand_in_hash(PASSWORD)) else {
        return;
    };
    let login = fx.login(Arc::new(StandInKdf::default()), TestClock::new());
    for (remember_me, ttl, attributes) in [
        (false, 12.0 * 3600.0, "HttpOnly; Path=/; SameSite=lax"),
        (
            true,
            30.0 * 24.0 * 3600.0,
            "HttpOnly; Max-Age=2592000; Path=/; SameSite=lax",
        ),
    ] {
        let reply = fx.on(post(&login, credentials(EMAIL, PASSWORD, remember_me)));
        assert_eq!(
            reply.status, 200,
            "remember_me={remember_me}: {}",
            reply.body
        );
        let (token, cookie_attributes) = reply.session_cookie();
        assert_eq!(cookie_attributes, attributes, "remember_me={remember_me}");
        let (user, remaining, stored_remember_me) =
            fx.row(&sha256_hex(&token)).expect("the token's row");
        assert_eq!(user, USER);
        assert_eq!(stored_remember_me, remember_me);
        assert!(
            (remaining - ttl).abs() <= 5.0,
            "remember_me={remember_me}: expires {remaining} s out, expected {ttl}"
        );
    }
}

/// An unknown email, and an email Python's `normalize_user_email` refuses, are verified
/// against the dummy hash, so they cost the same derivation as a wrong password, and all
/// three answer the same 401 (`src/gobby/servers/auth_service.py:739-747`,
/// `src/gobby/identity.py:40-47`). A known email with a wrong password is verified against
/// the user's own hash. Each failure is counted.
#[test]
fn unknown_user_runs_dummy_hash() {
    let Some(fx) = Fixture::open(&stand_in_hash(PASSWORD)) else {
        return;
    };
    for (email, salt) in [
        ("nobody@example.test", DUMMY_SALT),
        ("not-an-email", DUMMY_SALT),
        ("   ", DUMMY_SALT),
        ("a b@example.test", DUMMY_SALT),
        (EMAIL, FIXTURE_SALT),
    ] {
        let kdf = Arc::new(StandInKdf::default());
        let login = fx.login(Arc::clone(&kdf), TestClock::new());
        let reply = fx.on(post(&login, credentials(email, "wrong-password", false)));
        assert_eq!(reply.status, 401, "{email:?}: {}", reply.body);
        assert_eq!(reply.body, INVALID_BODY, "{email:?}");
        assert_eq!(reply.header(CONTENT_TYPE), Some("application/json"));
        assert!(reply.set_cookies().is_empty(), "{email:?} sets no cookie");
        assert_eq!(kdf.salts(), vec![salt.to_vec()], "{email:?}");
    }
}

/// Failures one to five answer 401 and the fifth sets the lock; from the sixth request on
/// the limiter answers 429 with `Retry-After` before any verification, even for the right
/// password, and a 429 does not extend the lock. A body that fails validation still answers
/// FastAPI's 422, because the body is validated before the handler runs. Once the lock
/// expires the right password logs in and resets the count
/// (`src/gobby/servers/routes/auth.py:46-83`, `:137-160`).
#[test]
fn fifth_failure_401_sixth_429_retry_after() {
    let Some(mut fx) = Fixture::open(&stand_in_hash(PASSWORD)) else {
        return;
    };
    let kdf = Arc::new(StandInKdf::default());
    let clock = TestClock::new();
    let login = fx.login(Arc::clone(&kdf), clock.clone());
    for attempt in 1..=5 {
        let reply = fx.on(post(&login, credentials(EMAIL, "wrong-password", false)));
        assert_eq!(reply.status, 401, "failure {attempt}: {}", reply.body);
        assert_eq!(reply.body, INVALID_BODY);
    }
    assert_eq!(kdf.salts().len(), 5);

    let locked = fx.on(post(&login, credentials(EMAIL, PASSWORD, false)));
    assert_eq!(locked.status, 429, "{}", locked.body);
    assert_eq!(locked.body, LOCKOUT_BODY);
    assert_eq!(locked.header(RETRY_AFTER), Some("60"));
    assert!(locked.set_cookies().is_empty());
    assert_eq!(kdf.salts().len(), 5, "a locked client is not verified");

    let unvalidated = fx.on(post(&login, Body::from(r#"{"email":"x"}"#)));
    assert_eq!(unvalidated.status, 422, "{}", unvalidated.body);

    clock.advance(Duration::from_millis(30_500));
    let later = fx.on(post(&login, credentials(EMAIL, "wrong-password", false)));
    assert_eq!(later.status, 429);
    assert_eq!(later.header(RETRY_AFTER), Some("30"), "ceil of 29.5 s");

    clock.advance(Duration::from_millis(29_500));
    let after = fx.on(post(&login, credentials(EMAIL, PASSWORD, false)));
    assert_eq!(after.status, 200, "{}", after.body);
    assert_eq!(fx.total_rows(), 1);

    // The success reset the count: four failures stay under the lock.
    for attempt in 1..=4 {
        let reply = fx.on(post(&login, credentials(EMAIL, "wrong-password", false)));
        assert_eq!(reply.status, 401, "failure {attempt} after the reset");
    }
    let open = fx.on(post(&login, credentials(EMAIL, PASSWORD, false)));
    assert_eq!(open.status, 200, "{}", open.body);
}

/// A lone surrogate in the email or password passes validation, and the request fails only
/// where Python encodes the string:
/// - a locked client is answered 429 first (`src/gobby/servers/routes/auth.py:140-143`);
/// - an email with one never matches `normalize_user_email`, so the dummy hash is checked, the
///   answer is 401 and the failure is counted (`src/gobby/servers/auth_service.py:739-747`);
/// - a password with one is encoded for the derivation, after the user lookup, and the
///   uncaught `UnicodeEncodeError` is the global handler's 500, which counts no failure;
/// - a stored hash that is not canonical runs no derivation, so nothing is encoded and the
///   answer is a counted 401 (`src/gobby/identity.py:94-123`).
#[test]
fn lone_surrogate_fails_where_encoded() {
    const INTERNAL_BODY: &str =
        r#"{"status":"error","message":"Internal server error","error_logged":true}"#;
    const SURROGATE_EMAIL: &str = r#"{"email":"login\ud800@example.test","password":"p"}"#;
    const SURROGATE_PASSWORD: &str = r#"{"email":"login@example.test","password":"\ud800"}"#;
    const UNKNOWN_USER: &str = r#"{"email":"nobody@example.test","password":"\ud800"}"#;
    let Some(mut fx) = Fixture::open(&stand_in_hash(PASSWORD)) else {
        return;
    };
    let kdf = Arc::new(StandInKdf::default());

    let login = fx.login(Arc::clone(&kdf), TestClock::new());
    for attempt in 1..=5 {
        let reply = fx.on(post(&login, Body::from(SURROGATE_EMAIL)));
        assert_eq!(
            (reply.status, reply.body.as_str()),
            (401, INVALID_BODY),
            "surrogate email {attempt}"
        );
    }
    assert_eq!(kdf.salts(), vec![DUMMY_SALT.to_vec(); 5]);
    for body in [SURROGATE_EMAIL, SURROGATE_PASSWORD] {
        let reply = fx.on(post(&login, Body::from(body)));
        assert_eq!(
            (reply.status, reply.body.as_str()),
            (429, LOCKOUT_BODY),
            "{body}"
        );
    }

    let kdf = Arc::new(StandInKdf::default());
    let login = fx.login(Arc::clone(&kdf), TestClock::new());
    for body in [SURROGATE_PASSWORD, UNKNOWN_USER].repeat(3) {
        let reply = fx.on(post(&login, Body::from(body)));
        assert_eq!(
            (reply.status, reply.body.as_str()),
            (500, INTERNAL_BODY),
            "{body}"
        );
        assert_eq!(reply.header(CONTENT_TYPE), Some("application/json"));
        assert!(reply.set_cookies().is_empty());
    }
    assert_eq!(kdf.salts().len(), 0, "nothing was derived");
    fx.execute("ALTER TABLE users RENAME TO users_moved");
    let reply = fx.on(post(&login, Body::from(SURROGATE_PASSWORD)));
    fx.execute("ALTER TABLE users_moved RENAME TO users");
    assert_eq!(reply.status, 503, "the lookup fails first: {}", reply.body);

    fx.execute("UPDATE users SET password_hash = 'not-canonical'");
    for attempt in 1..=5 {
        let reply = fx.on(post(&login, Body::from(SURROGATE_PASSWORD)));
        assert_eq!(
            (reply.status, reply.body.as_str()),
            (401, INVALID_BODY),
            "malformed stored hash {attempt}"
        );
    }
    let reply = fx.on(post(&login, Body::from(SURROGATE_PASSWORD)));
    assert_eq!(reply.status, 429, "each of those failures was counted");
    assert_eq!(fx.total_rows(), 0);
}

/// A database error answers 503 `key_resolver_unavailable` in the front door's form and sets
/// no cookie. This is a deliberate difference from Python, whose global handler answers 500
/// (`src/gobby/servers/exception_handlers.py:135-145`). The limiter moves as Python's does
/// around the failing call (`src/gobby/servers/routes/auth.py:145-160`): a failed user lookup
/// raises before `record_failure`, so it counts nothing, while a failed session insert comes
/// after `reset`, so the count it follows is cleared.
#[test]
fn db_error_503() {
    let Some(mut fx) = Fixture::open(&stand_in_hash(PASSWORD)) else {
        return;
    };
    let unavailable = json!({
        "error": "API key resolver unavailable",
        "code": "key_resolver_unavailable",
    });

    // The user lookup fails: six attempts all answer 503, none is locked out.
    fx.execute("ALTER TABLE users RENAME TO users_moved");
    let login = fx.login(Arc::new(StandInKdf::default()), TestClock::new());
    for attempt in 1..=6 {
        let reply = fx.on(post(&login, credentials(EMAIL, "wrong-password", false)));
        assert_eq!(
            reply.status, 503,
            "lookup attempt {attempt}: {}",
            reply.body
        );
        let body: Value = serde_json::from_str(&reply.body).expect("a JSON body");
        assert_eq!(body, unavailable);
        assert_eq!(reply.header(CONTENT_TYPE), Some("application/json"));
        assert!(reply.set_cookies().is_empty());
    }
    fx.execute("ALTER TABLE users_moved RENAME TO users");

    // The session insert fails after verification and reset.
    let login = fx.login(Arc::new(StandInKdf::default()), TestClock::new());
    for _ in 1..=4 {
        let reply = fx.on(post(&login, credentials(EMAIL, "wrong-password", false)));
        assert_eq!(reply.status, 401);
    }
    fx.execute("ALTER TABLE auth_sessions RENAME TO auth_sessions_moved");
    let reply = fx.on(post(&login, credentials(EMAIL, PASSWORD, false)));
    assert_eq!(reply.status, 503, "insert: {}", reply.body);
    let body: Value = serde_json::from_str(&reply.body).expect("a JSON body");
    assert_eq!(body, unavailable);
    assert!(reply.set_cookies().is_empty());
    fx.execute("ALTER TABLE auth_sessions_moved RENAME TO auth_sessions");
    assert_eq!(fx.total_rows(), 0);

    // Without the reset the second failure here would be the sixth request after five
    // failures, and answer 429.
    for attempt in 1..=2 {
        let reply = fx.on(post(&login, credentials(EMAIL, "wrong-password", false)));
        assert_eq!(
            reply.status, 401,
            "failure {attempt} after the insert error"
        );
    }
}

/// Login catches no database error in Python, so the global handler logs it once: an error
/// record for a failed statement, a warning for a hub pool outage
/// (`src/gobby/servers/routes/auth.py:145-160`, `src/gobby/servers/exception_handlers.py:107-132`).
/// The front door answers with 503 and adds a fixed error class to the log record.
#[test]
fn db_errors_are_logged_with_fixed_error_classes() {
    const UNHANDLED: &str = "ERROR gobby_daemon::auth_family::status: \
         Unhandled exception in HTTP server method=\"POST\" path=\"/api/auth/login\"";
    const OUTAGE: &str = "WARN gobby_daemon::auth_family::status: \
         Hub temporarily unavailable for HTTP request method=\"POST\" path=\"/api/auth/login\" \
         error_class=\"pool\"";
    let Some(mut fx) = Fixture::open(&stand_in_hash(PASSWORD)) else {
        return;
    };
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(move || writer.clone())
        .finish();
    let _subscriber = tracing::subscriber::set_default(subscriber);

    let login = fx.login(Arc::new(StandInKdf::default()), TestClock::new());
    for (table, class) in [("users", "database"), ("auth_sessions", "statement")] {
        fx.execute(&format!("ALTER TABLE {table} RENAME TO {table}_moved"));
        let reply = fx.on(post(&login, credentials(EMAIL, PASSWORD, false)));
        fx.execute(&format!("ALTER TABLE {table}_moved RENAME TO {table}"));
        assert_eq!(reply.status, 503, "no {table}: {}", reply.body);
        assert_eq!(
            logs.take(),
            [format!("{UNHANDLED} error_class=\"{class}\"")],
            "no {table}"
        );
    }

    // Nothing listens on this port.
    let url = "postgresql://gobby_test:gobby_test@127.0.0.1:9/gobby_test";
    fx.pool = Arc::new(fx.on(async { pool_for(url) }));
    let login = fx.login(Arc::new(StandInKdf::default()), TestClock::new());
    let reply = fx.on(post(&login, credentials(EMAIL, PASSWORD, false)));
    assert_eq!(reply.status, 503, "no hub: {}", reply.body);
    assert_eq!(logs.take(), [OUTAGE], "no hub");
}

/// The user lookup is an ordinary `fetchone` (`src/gobby/servers/auth_service.py:739-747`,
/// `src/gobby/storage/users.py:113-119`). The hub bounds a statement only under an active
/// operation deadline (`src/gobby/storage/hub/postgres_pool.py:405-425`), and login opens none
/// (`src/gobby/servers/routes/auth.py:137-179`), so a lookup that waits for a lock waits as long
/// as the lock is held, then the login succeeds.
#[test]
fn user_lookup_waits_for_a_lock_without_a_bound() {
    let Some(mut fx) = Fixture::open(&stand_in_hash(PASSWORD)) else {
        return;
    };
    let login = fx.login(Arc::new(StandInKdf::default()), TestClock::new());
    let reply = fx.on(waiting_an_hour(
        fx.run.url(),
        "LOCK TABLE users IN ACCESS EXCLUSIVE MODE",
        post(&login, credentials(EMAIL, PASSWORD, false)),
    ));
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(fx.total_rows(), 1);
}
