//! `POST /api/auth/keys/bootstrap` against Python's `bootstrap_key`
//! (`src/gobby/servers/routes/api_keys.py:120-153`).
//!
//! The route reads no cookie and no `Authorization`. FastAPI validates `BootstrapKeyRequest`
//! (`src/gobby/servers/routes/api_keys.py:54-60`) before the handler runs; the handler then asks
//! the failed-login limiter it shares with login, verifies the password, resets the limiter, and
//! runs `_bind_and_mint`: `LocalMachineManager.upsert_seen`
//! (`src/gobby/storage/machines.py:115-196`), then `ApiKeyManager.mint`
//! (`src/gobby/storage/api_keys.py:71-91`). Each of the upsert, the node-ref allocation and the
//! mint commits on its own (`src/gobby/storage/hub/postgres.py:358-367`), so a later failure
//! leaves the earlier commits in place.
//!
//! Each test runs on its own migrated run database on the isolated test hub, with two users and
//! a machine owned by the second. Passwords verify through a cheap stand-in derivation over the
//! canonical hash format, so no test spends Argon2id time.

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, RETRY_AFTER};
use axum::http::{HeaderMap, HeaderValue, Response};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use gobby_core::api_key_format;
use gobby_core::database_concurrency::MIN_EXECUTOR_WORKERS;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::auth_family::bootstrap::Bootstrap;
use gobby_daemon::auth_family::limiter::{KeyConfig, LoginLimiter, MonotonicClock};
use gobby_daemon::auth_family::login::Login;
use gobby_daemon::auth_family::password::{DIGEST_LEN, PasswordKdf};
use gobby_daemon::ui_serving::config::UiSettings;
use gobby_test_support::database::RunDatabase;
use http_body_util::BodyExt;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::runtime::Runtime;
use tokio::sync::Semaphore;

use super::sessions::waiting_an_hour;
use crate::fixture_database::ready_database;

const USER: &str = "58000000-0000-4000-8000-000000000001";
const EMAIL: &str = "bootstrap@example.test";
const PASSWORD: &str = "fixture-password";
const OTHER_USER: &str = "58000000-0000-4000-8000-000000000002";
const OTHER_EMAIL: &str = "bootstrap-other@example.test";
const OTHER_PASSWORD: &str = "other-fixture-password";

/// A machine no row names until a bootstrap claims it. Its hex letters give it an upper-case
/// spelling, so a claim sent in upper case shows the issued body carries Python's lower-case
/// `str(req.machine_id)` (`src/gobby/servers/routes/api_keys.py:138-140`).
const MACHINE: &str = "58100000-0000-4000-8000-00000000abcd";
/// A second unclaimed machine.
const SECOND_MACHINE: &str = "58100000-0000-4000-8000-000000000002";
/// A machine `OTHER_USER` owns from the start.
const FOREIGN_MACHINE: &str = "58100000-0000-4000-8000-000000000003";

const PEER: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const OTHER_PEER: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7));

/// The salt of every stand-in hash the fixture plants.
const FIXTURE_SALT: &[u8] = b"gobby-bootstrap-salt";

/// The 401 for a failed verification (`src/gobby/servers/routes/api_keys.py:128-132`).
const INVALID_BODY: &str = r#"{"ok":false,"error":"Invalid email or password"}"#;
/// The 429 (`src/gobby/servers/routes/auth.py:124-129`).
const LOCKOUT_BODY: &str = r#"{"ok":false,"error":"Too many failed login attempts"}"#;
/// The 403 for a machine another user owns (`src/gobby/servers/routes/api_keys.py:144-152`).
const NOT_OWNED_BODY: &str =
    r#"{"ok":false,"error":"Machine is owned by another user","code":"machine_not_owned"}"#;
/// The global handler's 500 (`src/gobby/servers/exception_handlers.py:121-145`).
const INTERNAL_BODY: &str =
    r#"{"status":"error","message":"Internal server error","error_logged":true}"#;
/// The global handler's pool-outage 503 (`src/gobby/servers/exception_handlers.py:107-119`).
const HUB_UNAVAILABLE_BODY: &str = r#"{"status":"error","message":"Hub temporarily unavailable"}"#;

/// A cheap derivation standing in for Argon2id: sha256 over the salt and the password. It
/// counts every derivation, so a test can tell whether a password was verified.
#[derive(Default)]
struct StandInKdf {
    derivations: Mutex<usize>,
}

impl StandInKdf {
    fn derivations(&self) -> usize {
        *self.derivations.lock().expect("derivations")
    }
}

fn stand_in_digest(password: &[u8], salt: &[u8]) -> [u8; DIGEST_LEN] {
    let mut digest = Sha256::new();
    digest.update(salt);
    digest.update(password);
    digest.finalize().into()
}

impl PasswordKdf for StandInKdf {
    fn derive(&self, password: &[u8], salt: &[u8]) -> [u8; DIGEST_LEN] {
        *self.derivations.lock().expect("derivations") += 1;
        stand_in_digest(password, salt)
    }
}

/// The canonical Argon2id encoding of `password` under the stand-in derivation.
fn stand_in_hash(password: &str) -> String {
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

/// The columns of one `machines` row a test compares.
#[derive(Debug, PartialEq, Eq)]
struct MachineRow {
    owner: String,
    hostname: Option<String>,
    os: Option<String>,
    label: Option<String>,
    node_ref: Option<i32>,
}

/// The columns of one `api_keys` row a test compares.
#[derive(Debug, PartialEq, Eq)]
struct KeyRow {
    id: String,
    user_id: String,
    label: Option<String>,
    key_hash: String,
    key_hint: Option<String>,
}

/// A run database with two users and `OTHER_USER`'s machine, a sync client for planting and
/// reading rows, a pool, and the verification permits bootstrap and login share, sized as the
/// smallest executor the resolver admits. Fields drop in order, the database last.
struct Fixture {
    pool: Arc<Pool>,
    verifications: Arc<Semaphore>,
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
        for (id, email, password) in [
            (USER, EMAIL, PASSWORD),
            (OTHER_USER, OTHER_EMAIL, OTHER_PASSWORD),
        ] {
            client
                .execute(
                    "INSERT INTO users (id, email, name, password_hash) \
                     VALUES ($1::text::uuid, $2, 'Fixture', $3)",
                    &[&id, &email, &stand_in_hash(password)],
                )
                .expect("insert a user");
        }
        client
            .execute(
                "INSERT INTO machines (id, owner_user_id, hostname, os) \
                 VALUES ($1::text::uuid, $2::text::uuid, 'foreign-host', 'linux')",
                &[&FOREIGN_MACHINE, &OTHER_USER],
            )
            .expect("insert the foreign machine");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a tokio runtime");
        let pool = runtime.block_on(async { pool_for(run.url()) });
        Some(Self {
            pool: Arc::new(pool),
            verifications: Arc::new(Semaphore::new(MIN_EXECUTOR_WORKERS as usize)),
            client,
            runtime,
            run,
        })
    }

    fn on<T>(&self, future: impl Future<Output = T>) -> T {
        self.runtime.block_on(future)
    }

    /// Bootstrap over this database with `kdf`, counting failures in `limiter`.
    fn bootstrap(
        &self,
        kdf: &Arc<StandInKdf>,
        limiter: &Arc<LoginLimiter<TestClock>>,
    ) -> Bootstrap<StandInKdf, TestClock> {
        Bootstrap::new(
            Some(Arc::clone(&self.pool)),
            Arc::clone(&self.verifications),
            Arc::clone(limiter),
            Arc::clone(kdf),
        )
    }

    /// Login over this database, sharing the verification permits and `limiter`.
    fn login(
        &self,
        kdf: &Arc<StandInKdf>,
        limiter: &Arc<LoginLimiter<TestClock>>,
    ) -> Login<StandInKdf, TestClock> {
        Login::new(
            Some(Arc::clone(&self.pool)),
            Arc::clone(&self.verifications),
            Arc::clone(limiter),
            Arc::clone(kdf),
        )
    }

    /// Bootstrap over a pool whose hub never answers: nothing listens on its port.
    fn bootstrap_over_unreachable_hub(&self) -> Bootstrap<StandInKdf, TestClock> {
        let url = "postgresql://gobby_test:gobby_test@127.0.0.1:9/gobby_test";
        let pool = self.on(async { pool_for(url) });
        Bootstrap::new(
            Some(Arc::new(pool)),
            Arc::clone(&self.verifications),
            Arc::new(LoginLimiter::with_clock(TestClock::new())),
            Arc::new(StandInKdf::default()),
        )
    }

    fn machine(&mut self, id: &str) -> Option<MachineRow> {
        self.client
            .query_opt(
                "SELECT owner_user_id::text, hostname, os, label, ref \
                 FROM machines WHERE id = $1::text::uuid",
                &[&id],
            )
            .expect("read a machine")
            .map(|row| MachineRow {
                owner: row.get(0),
                hostname: row.get(1),
                os: row.get(2),
                label: row.get(3),
                node_ref: row.get(4),
            })
    }

    /// The keys bound to machine `id`, oldest first.
    fn keys_for(&mut self, id: &str) -> Vec<KeyRow> {
        self.client
            .query(
                "SELECT id::text, user_id::text, label, key_hash, key_hint FROM api_keys \
                 WHERE machine_id = $1::text::uuid ORDER BY created_at, id",
                &[&id],
            )
            .expect("read a machine's keys")
            .iter()
            .map(|row| KeyRow {
                id: row.get(0),
                user_id: row.get(1),
                label: row.get(2),
                key_hash: row.get(3),
                key_hint: row.get(4),
            })
            .collect()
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
}

fn pool_for(url: &str) -> Pool {
    Pool::build(
        url,
        PoolSettings {
            max_size: 4,
            application_name: "gobby-gdaemon-auth-bootstrap-test".into(),
            acquire_timeout: Duration::from_secs(2),
        },
    )
    .expect("a pool")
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

    /// Status, content type and body.
    fn outcome(&self) -> (u16, Option<&str>, &str) {
        (self.status, self.header(CONTENT_TYPE), self.body.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|error| panic!("a JSON body ({error}): {:?}", self.body))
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

/// A bootstrap body claiming `machine` for `email`, as `gobby auth login` sends it.
fn claim(email: &str, password: &str, machine: &str) -> Value {
    json!({
        "email": email,
        "password": password,
        "machine_id": machine,
        "hostname": "host-a",
        "os": "linux",
        "label": "bootstrap test",
    })
}

/// Send one bootstrap from `peer` with Python's default configuration (`ui_exposure.mode`
/// off, loopback `bind_host`).
async fn post(bootstrap: &Bootstrap<StandInKdf, TestClock>, peer: IpAddr, body: &Value) -> Answer {
    post_text(bootstrap, peer, body.to_string()).await
}

/// [`post`] with the body's JSON text, which can spell strings `Value` cannot hold.
async fn post_text(
    bootstrap: &Bootstrap<StandInKdf, TestClock>,
    peer: IpAddr,
    body: String,
) -> Answer {
    let settings = UiSettings::from_values(&Map::new());
    let config = KeyConfig {
        settings: &settings,
        bind_host: "127.0.0.1",
    };
    answer(
        bootstrap
            .serve(Some(peer), Some(config), &json_headers(), Body::from(body))
            .await,
    )
    .await
}

/// Send one login from `peer` with the same configuration.
async fn post_login(login: &Login<StandInKdf, TestClock>, peer: IpAddr, password: &str) -> Answer {
    let settings = UiSettings::from_values(&Map::new());
    let config = KeyConfig {
        settings: &settings,
        bind_host: "127.0.0.1",
    };
    let body = json!({"email": EMAIL, "password": password}).to_string();
    answer(
        login
            .serve(Some(peer), Some(config), &json_headers(), Body::from(body))
            .await,
    )
    .await
}

fn new_limiter(clock: &TestClock) -> Arc<LoginLimiter<TestClock>> {
    Arc::new(LoginLimiter::with_clock(clock.clone()))
}

/// The bootstrap handler's order (`src/gobby/servers/routes/api_keys.py:120-153`):
/// - the body is validated before the handler, so a locked client still gets FastAPI's 422 for a
///   missing label or a machine id that is not a UUID, and no password is verified;
/// - the limiter answers 429 with `Retry-After` before verification, even for the right
///   password, and nothing is written;
/// - a wrong password answers 401, counts a failure and writes nothing;
/// - the limiter is reset before the machine is bound, so a 403 for a foreign machine still
///   clears the failure count;
/// - `upsert_seen` stores Python-stripped `hostname` and `os` (blank becomes NULL,
///   `src/gobby/storage/machines.py:36-38`), no machine label, and the owner's lowest free node
///   ref, 0 for a first machine (`src/gobby/storage/machines.py:47-53`, `:282-296`);
/// - mint stores only the key's sha256 and hint under the request's label, and the 200 is
///   `_issued_response` (`src/gobby/servers/routes/api_keys.py:84-94`): five fields in Python's
///   order, `Cache-Control: no-store`, and `str(req.machine_id)`, lower case.
#[test]
fn order_body_limiter_password_reset_upsert_mint() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let kdf = Arc::new(StandInKdf::default());
    let clock = TestClock::new();
    let limiter = new_limiter(&clock);
    let bootstrap = fx.bootstrap(&kdf, &limiter);

    for attempt in 1..=5 {
        let reply = fx.on(post(&bootstrap, PEER, &claim(EMAIL, "wrong", MACHINE)));
        assert_eq!(
            reply.outcome(),
            (401, Some("application/json"), INVALID_BODY),
            "failure {attempt}"
        );
    }
    assert_eq!(kdf.derivations(), 5, "each failure was verified");
    assert_eq!(fx.machine(MACHINE), None, "a failure binds no machine");

    let mut no_label = claim(EMAIL, PASSWORD, MACHINE);
    no_label.as_object_mut().expect("an object").remove("label");
    let reply = fx.on(post(&bootstrap, PEER, &no_label));
    assert_eq!(
        reply.status, 422,
        "missing label while locked: {}",
        reply.body
    );
    assert_eq!(
        (
            reply.json()["detail"][0]["type"].clone(),
            reply.json()["detail"][0]["loc"].clone()
        ),
        (json!("missing"), json!(["body", "label"])),
        "{}",
        reply.body
    );
    let reply = fx.on(post(
        &bootstrap,
        PEER,
        &claim(EMAIL, PASSWORD, "not-a-uuid"),
    ));
    assert_eq!(
        reply.status, 422,
        "bad machine id while locked: {}",
        reply.body
    );
    assert_eq!(
        reply.json()["detail"][0]["type"],
        json!("uuid_parsing"),
        "{}",
        reply.body
    );

    let locked = fx.on(post(&bootstrap, PEER, &claim(EMAIL, PASSWORD, MACHINE)));
    assert_eq!(
        locked.outcome(),
        (429, Some("application/json"), LOCKOUT_BODY)
    );
    assert_eq!(locked.header(RETRY_AFTER), Some("60"));
    assert_eq!(kdf.derivations(), 5, "neither a 422 nor a 429 verifies");
    assert_eq!(fx.machine(MACHINE), None, "a 429 binds no machine");

    clock.advance(Duration::from_secs(60));
    let mut padded = claim(EMAIL, PASSWORD, &MACHINE.to_uppercase());
    padded["hostname"] = json!("  host-a\t");
    padded["os"] = json!("   ");
    let reply = fx.on(post(&bootstrap, PEER, &padded));
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.header(CONTENT_TYPE), Some("application/json"));
    assert_eq!(reply.header(CACHE_CONTROL), Some("no-store"));
    let issued = reply.json();
    let key = issued["key"]
        .as_str()
        .expect("the plaintext key")
        .to_owned();
    let key_id = issued["key_id"].as_str().expect("the key id").to_owned();
    assert_eq!(
        reply.body,
        format!(
            r#"{{"key":"{key}","key_id":"{key_id}","hint":"{}","user_id":"{USER}","machine_id":"{MACHINE}"}}"#,
            api_key_format::hint(&key)
        ),
        "the issued body in Python's field order"
    );
    assert_eq!(
        fx.machine(MACHINE),
        Some(MachineRow {
            owner: USER.to_owned(),
            hostname: Some("host-a".to_owned()),
            os: None,
            label: None,
            node_ref: Some(0),
        })
    );
    assert_eq!(
        fx.keys_for(MACHINE),
        [KeyRow {
            id: key_id,
            user_id: USER.to_owned(),
            label: Some("bootstrap test".to_owned()),
            key_hash: api_key_format::hash(&key),
            key_hint: Some(api_key_format::hint(&key).to_owned()),
        }],
        "only the key's hash and hint are stored"
    );

    // The reset precedes the bind: four failures, a 403, then four more failures all answer
    // 401. Without the reset the fifth of these would set the lock and the sixth answer 429.
    for attempt in 1..=4 {
        let reply = fx.on(post(&bootstrap, PEER, &claim(EMAIL, "wrong", MACHINE)));
        assert_eq!(reply.status, 401, "failure {attempt} before the 403");
    }
    let refused = fx.on(post(
        &bootstrap,
        PEER,
        &claim(EMAIL, PASSWORD, FOREIGN_MACHINE),
    ));
    assert_eq!(
        refused.outcome(),
        (403, Some("application/json"), NOT_OWNED_BODY)
    );
    for attempt in 1..=4 {
        let reply = fx.on(post(&bootstrap, PEER, &claim(EMAIL, "wrong", MACHINE)));
        assert_eq!(reply.status, 401, "failure {attempt} after the 403");
    }
    let reply = fx.on(post(&bootstrap, PEER, &claim(EMAIL, PASSWORD, MACHINE)));
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(
        fx.keys_for(MACHINE).len(),
        2,
        "a second key for the owned machine"
    );
}

/// Login and bootstrap share one limiter (`create_api_keys_router(server, login_rate_limiter)`,
/// `src/gobby/servers/routes/api_keys.py:109`), keyed by peer (`_login_client_id`,
/// `src/gobby/servers/routes/auth.py:99-121`): five failed logins lock bootstrap for that peer
/// and not for another, five failed bootstraps lock login, and a successful bootstrap resets the
/// count login sees.
#[test]
fn shared_lockout_with_login() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let kdf = Arc::new(StandInKdf::default());
    let clock = TestClock::new();

    let limiter = new_limiter(&clock);
    let login = fx.login(&kdf, &limiter);
    let bootstrap = fx.bootstrap(&kdf, &limiter);
    for attempt in 1..=5 {
        let reply = fx.on(post_login(&login, PEER, "wrong"));
        assert_eq!(reply.status, 401, "login failure {attempt}");
    }
    let locked = fx.on(post(&bootstrap, PEER, &claim(EMAIL, PASSWORD, MACHINE)));
    assert_eq!(
        locked.outcome(),
        (429, Some("application/json"), LOCKOUT_BODY),
        "bootstrap after five failed logins"
    );
    assert_eq!(locked.header(RETRY_AFTER), Some("60"));
    assert_eq!(fx.machine(MACHINE), None);
    let elsewhere = fx.on(post(
        &bootstrap,
        OTHER_PEER,
        &claim(EMAIL, PASSWORD, MACHINE),
    ));
    assert_eq!(elsewhere.status, 200, "another peer: {}", elsewhere.body);

    let limiter = new_limiter(&clock);
    let login = fx.login(&kdf, &limiter);
    let bootstrap = fx.bootstrap(&kdf, &limiter);
    for attempt in 1..=5 {
        let reply = fx.on(post(&bootstrap, PEER, &claim(EMAIL, "wrong", MACHINE)));
        assert_eq!(reply.status, 401, "bootstrap failure {attempt}");
    }
    let locked = fx.on(post_login(&login, PEER, PASSWORD));
    assert_eq!(
        locked.outcome(),
        (429, Some("application/json"), LOCKOUT_BODY),
        "login after five failed bootstraps"
    );

    let limiter = new_limiter(&clock);
    let login = fx.login(&kdf, &limiter);
    let bootstrap = fx.bootstrap(&kdf, &limiter);
    for attempt in 1..=4 {
        let reply = fx.on(post_login(&login, PEER, "wrong"));
        assert_eq!(
            reply.status, 401,
            "login failure {attempt} before the bootstrap"
        );
    }
    let reply = fx.on(post(&bootstrap, PEER, &claim(EMAIL, PASSWORD, MACHINE)));
    assert_eq!(reply.status, 200, "{}", reply.body);
    for attempt in 1..=4 {
        let reply = fx.on(post_login(&login, PEER, "wrong"));
        assert_eq!(
            reply.status, 401,
            "login failure {attempt} after the bootstrap"
        );
    }
    let reply = fx.on(post_login(&login, PEER, PASSWORD));
    assert_eq!(reply.status, 200, "{}", reply.body);
}

/// Two users bootstrapping one unclaimed machine at once: `upsert_seen` is one statement whose
/// INSERT branch only the first claimant takes, and whose conflict branch matches no row for a
/// different owner (`src/gobby/storage/machines.py:133-195`). Each round has exactly one 200 and
/// one 403, the winner owns the machine, and only the winner's key exists.
#[test]
fn first_claimant_wins_concurrent() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let kdf = Arc::new(StandInKdf::default());
    let limiter = new_limiter(&TestClock::new());
    let bootstrap = fx.bootstrap(&kdf, &limiter);
    for round in 0..8 {
        let machine = format!("58200000-0000-4000-8000-{round:012}");
        let mine = claim(EMAIL, PASSWORD, &machine);
        let theirs = claim(OTHER_EMAIL, OTHER_PASSWORD, &machine);
        let (first, second) = fx.on(async {
            tokio::join!(
                post(&bootstrap, PEER, &mine),
                post(&bootstrap, PEER, &theirs),
            )
        });
        let (winner, loser) = match (first.status, second.status) {
            (200, _) => (first, second),
            (_, 200) => (second, first),
            (one, two) => panic!("round {round}: no claimant won: {one} and {two}"),
        };
        assert_eq!(
            loser.outcome(),
            (403, Some("application/json"), NOT_OWNED_BODY),
            "round {round}: the second claimant"
        );
        let owner = winner.json()["user_id"]
            .as_str()
            .expect("the winner's user")
            .to_owned();
        assert_eq!(
            fx.machine(&machine).map(|row| row.owner),
            Some(owner.clone()),
            "round {round}: the winner owns the machine"
        );
        let holders: Vec<String> = fx
            .keys_for(&machine)
            .into_iter()
            .map(|key| key.user_id)
            .collect();
        assert_eq!(holders, [owner], "round {round}: only the winner's key");
    }
}

/// A machine its owner claimed refuses another user's bootstrap with 403 `machine_not_owned`
/// (`src/gobby/servers/routes/api_keys.py:144-152`): the row keeps its owner, hostname and os,
/// and no key is minted. The password was verified and the limiter reset first, so repeated
/// 403s never lock the client. The owner's own repeat bootstrap refreshes nothing it need not,
/// keeps its node ref, and mints a second key (`src/gobby/storage/machines.py:163-175`).
#[test]
fn second_claimant_403() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let kdf = Arc::new(StandInKdf::default());
    let limiter = new_limiter(&TestClock::new());
    let bootstrap = fx.bootstrap(&kdf, &limiter);
    let reply = fx.on(post(&bootstrap, PEER, &claim(EMAIL, PASSWORD, MACHINE)));
    assert_eq!(reply.status, 200, "{}", reply.body);

    let mut intruder = claim(OTHER_EMAIL, OTHER_PASSWORD, MACHINE);
    intruder["hostname"] = json!("host-b");
    intruder["os"] = json!("darwin");
    for attempt in 1..=6 {
        let reply = fx.on(post(&bootstrap, PEER, &intruder));
        assert_eq!(
            reply.outcome(),
            (403, Some("application/json"), NOT_OWNED_BODY),
            "second claimant, attempt {attempt}"
        );
        assert_eq!(reply.header(CACHE_CONTROL), None);
    }
    assert_eq!(
        fx.machine(MACHINE),
        Some(MachineRow {
            owner: USER.to_owned(),
            hostname: Some("host-a".to_owned()),
            os: Some("linux".to_owned()),
            label: None,
            node_ref: Some(0),
        })
    );
    let holders: Vec<String> = fx
        .keys_for(MACHINE)
        .into_iter()
        .map(|key| key.user_id)
        .collect();
    assert_eq!(holders, [USER], "the second claimant got no key");

    let reply = fx.on(post(&bootstrap, PEER, &claim(EMAIL, PASSWORD, MACHINE)));
    assert_eq!(reply.status, 200, "the owner again: {}", reply.body);
    assert_eq!(fx.keys_for(MACHINE).len(), 2);
    assert_eq!(fx.machine(MACHINE).and_then(|row| row.node_ref), Some(0));
}

#[test]
fn stale_authority_refuses_node_bootstrap() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let keys_before = fx.key_count();
    fx.pool.revoke_fence();
    let kdf = Arc::new(StandInKdf::default());
    let limiter = new_limiter(&TestClock::new());
    let bootstrap = fx.bootstrap(&kdf, &limiter);

    let reply = fx.on(post(&bootstrap, PEER, &claim(EMAIL, PASSWORD, MACHINE)));

    assert_eq!(
        (reply.status, fx.machine(MACHINE).is_some(), fx.key_count()),
        (500, false, keys_before)
    );
    assert_eq!(
        reply.outcome(),
        (500, Some("application/json"), INTERNAL_BODY)
    );
}

/// The upsert, the node-ref allocation and the mint commit separately
/// (`src/gobby/storage/hub/postgres.py:358-367`, `src/gobby/storage/machines.py:133-190`,
/// `src/gobby/storage/api_keys.py:71-91`), and each failure answers the global handler's 500:
/// - a failed mint leaves the machine claimed with its node ref and no key;
/// - a failed ref allocation leaves the machine claimed with no ref and no key.
///
/// A retry by the owner completes either: it allocates the missing ref and mints.
#[test]
fn partial_failure_after_upsert() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let kdf = Arc::new(StandInKdf::default());
    let limiter = new_limiter(&TestClock::new());
    let bootstrap = fx.bootstrap(&kdf, &limiter);

    fx.execute("ALTER TABLE api_keys RENAME TO api_keys_moved");
    let reply = fx.on(post(&bootstrap, PEER, &claim(EMAIL, PASSWORD, MACHINE)));
    fx.execute("ALTER TABLE api_keys_moved RENAME TO api_keys");
    assert_eq!(
        reply.outcome(),
        (500, Some("application/json"), INTERNAL_BODY),
        "a failed mint"
    );
    assert_eq!(
        fx.machine(MACHINE).map(|row| (row.owner, row.node_ref)),
        Some((USER.to_owned(), Some(0))),
        "the upsert and the ref allocation committed before the mint"
    );
    assert_eq!(fx.key_count(), 0, "no key");
    let reply = fx.on(post(&bootstrap, PEER, &claim(EMAIL, PASSWORD, MACHINE)));
    assert_eq!(reply.status, 200, "the retry: {}", reply.body);
    assert_eq!(fx.keys_for(MACHINE).len(), 1);
    assert_eq!(fx.machine(MACHINE).and_then(|row| row.node_ref), Some(0));

    // Any node ref written now violates this check; existing rows are not rechecked.
    fx.execute(
        "ALTER TABLE machines ADD CONSTRAINT bootstrap_test_no_ref CHECK (ref IS NULL) NOT VALID",
    );
    let reply = fx.on(post(
        &bootstrap,
        PEER,
        &claim(EMAIL, PASSWORD, SECOND_MACHINE),
    ));
    fx.execute("ALTER TABLE machines DROP CONSTRAINT bootstrap_test_no_ref");
    assert_eq!(
        reply.outcome(),
        (500, Some("application/json"), INTERNAL_BODY),
        "a failed ref allocation"
    );
    assert_eq!(
        fx.machine(SECOND_MACHINE)
            .map(|row| (row.owner, row.node_ref)),
        Some((USER.to_owned(), None)),
        "the upsert committed before the ref allocation"
    );
    assert_eq!(fx.keys_for(SECOND_MACHINE).len(), 0, "no key");
    let reply = fx.on(post(
        &bootstrap,
        PEER,
        &claim(EMAIL, PASSWORD, SECOND_MACHINE),
    ));
    assert_eq!(reply.status, 200, "the retry: {}", reply.body);
    assert_eq!(
        fx.machine(SECOND_MACHINE).and_then(|row| row.node_ref),
        Some(1),
        "the owner's lowest free ref"
    );
    assert_eq!(fx.keys_for(SECOND_MACHINE).len(), 1);
}

/// A lone surrogate in the email, password, hostname or os passes validation, and the request
/// fails only where Python encodes the string, with the global handler's 500:
/// - a locked client is answered 429 first (`src/gobby/servers/routes/api_keys.py:123-126`);
/// - an email with one is a counted 401, and a password with one fails in `verify_password`,
///   counting nothing (`src/gobby/servers/auth_service.py:739-747`);
/// - a hostname or os with one fails as the upsert's parameter, after the limiter's reset, and
///   writes nothing (`src/gobby/storage/machines.py:133-181`).
///
/// A label is read as text during validation, so one there is a 500 even for a locked client.
#[test]
fn lone_surrogate_fails_where_encoded() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let kdf = Arc::new(StandInKdf::default());
    let limiter = new_limiter(&TestClock::new());
    let bootstrap = fx.bootstrap(&kdf, &limiter);
    // `claim` with one member's value replaced by JSON text holding a lone surrogate.
    let with_surrogate = |member: &str| {
        let mut body = claim(EMAIL, PASSWORD, MACHINE);
        body[member] = json!("@surrogate@");
        body.to_string().replace("@surrogate@", r"x\ud800")
    };
    let internal = (500, Some("application/json"), INTERNAL_BODY);

    let reply = fx.on(post_text(&bootstrap, PEER, with_surrogate("password")));
    assert_eq!(reply.outcome(), internal, "password");
    assert_eq!(kdf.derivations(), 0, "nothing was derived");

    // Four failures, the failed upsert and four more failures never lock: the reset came
    // before the upsert.
    for member in ["hostname", "os"] {
        for attempt in 1..=4 {
            let reply = fx.on(post_text(&bootstrap, PEER, with_surrogate("email")));
            assert_eq!(
                reply.outcome(),
                (401, Some("application/json"), INVALID_BODY),
                "email, attempt {attempt} before {member}"
            );
        }
        let reply = fx.on(post_text(&bootstrap, PEER, with_surrogate(member)));
        assert_eq!(reply.outcome(), internal, "{member}");
        assert_eq!(fx.machine(MACHINE), None, "{member} binds no machine");
    }

    for attempt in 1..=5 {
        let reply = fx.on(post_text(&bootstrap, PEER, with_surrogate("email")));
        assert_eq!(reply.status, 401, "email, attempt {attempt}");
    }
    for member in ["email", "password", "hostname", "os"] {
        let reply = fx.on(post_text(&bootstrap, PEER, with_surrogate(member)));
        assert_eq!(
            reply.outcome(),
            (429, Some("application/json"), LOCKOUT_BODY),
            "{member} while locked"
        );
    }
    let reply = fx.on(post_text(&bootstrap, PEER, with_surrogate("label")));
    assert_eq!(reply.outcome(), internal, "label while locked");
    assert_eq!(fx.key_count(), 0);
}

/// Bootstrap catches no database error, so Python's global handler answers
/// (`src/gobby/servers/exception_handlers.py:74-145`), not login's front-door 503:
/// - a failed user lookup is a 500 raised before `record_failure`, so it counts nothing, while
///   an email `normalize_user_email` refuses never reaches the database and answers 401
///   (`src/gobby/servers/auth_service.py:739-747`);
/// - a hub pool outage is the 503 `Hub temporarily unavailable`;
/// - a failed upsert is a 500 after the reset, so the count it follows is cleared.
#[test]
fn bootstrap_db_error_500() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let kdf = Arc::new(StandInKdf::default());
    let limiter = new_limiter(&TestClock::new());
    let bootstrap = fx.bootstrap(&kdf, &limiter);

    fx.execute("ALTER TABLE users RENAME TO users_moved");
    let mut lookups = Vec::new();
    for _ in 1..=6 {
        let reply = fx.on(post(&bootstrap, PEER, &claim(EMAIL, "wrong", MACHINE)));
        lookups.push((
            reply.status,
            reply.header(CONTENT_TYPE).map(str::to_owned),
            reply.body,
        ));
    }
    let refused = fx.on(post(
        &bootstrap,
        PEER,
        &claim("not-an-email", "wrong", MACHINE),
    ));
    fx.execute("ALTER TABLE users_moved RENAME TO users");
    let expected: Vec<_> = (1..=6)
        .map(|_| {
            (
                500,
                Some("application/json".to_owned()),
                INTERNAL_BODY.to_owned(),
            )
        })
        .collect();
    assert_eq!(lookups, expected, "six failed lookups, none locked out");
    assert_eq!(
        refused.outcome(),
        (401, Some("application/json"), INVALID_BODY),
        "a refused email is checked against the dummy hash without a lookup"
    );

    let reply = fx.on(post(
        &fx.bootstrap_over_unreachable_hub(),
        PEER,
        &claim(EMAIL, PASSWORD, MACHINE),
    ));
    assert_eq!(
        reply.outcome(),
        (503, Some("application/json"), HUB_UNAVAILABLE_BODY),
        "a hub pool outage"
    );

    let limiter = new_limiter(&TestClock::new());
    let bootstrap = fx.bootstrap(&kdf, &limiter);
    for attempt in 1..=4 {
        let reply = fx.on(post(&bootstrap, PEER, &claim(EMAIL, "wrong", MACHINE)));
        assert_eq!(
            reply.status, 401,
            "failure {attempt} before the upsert error"
        );
    }
    fx.execute("ALTER TABLE machines RENAME TO machines_moved");
    let reply = fx.on(post(&bootstrap, PEER, &claim(EMAIL, PASSWORD, MACHINE)));
    fx.execute("ALTER TABLE machines_moved RENAME TO machines");
    assert_eq!(
        reply.outcome(),
        (500, Some("application/json"), INTERNAL_BODY),
        "a failed upsert"
    );
    assert_eq!(fx.machine(MACHINE), None);
    assert_eq!(fx.key_count(), 0);
    // Without the reset the second failure here would be the sixth request after five
    // failures, and answer 429.
    for attempt in 1..=2 {
        let reply = fx.on(post(&bootstrap, PEER, &claim(EMAIL, "wrong", MACHINE)));
        assert_eq!(
            reply.status, 401,
            "failure {attempt} after the upsert error"
        );
    }
}

/// Bootstrap built with no hub database. It needs no fixture, so its tests never skip.
fn bootstrap_with_no_hub(
    kdf: &Arc<StandInKdf>,
    limiter: &Arc<LoginLimiter<TestClock>>,
) -> Bootstrap<StandInKdf, TestClock> {
    Bootstrap::new(
        None,
        Arc::new(Semaphore::new(MIN_EXECUTOR_WORKERS as usize)),
        Arc::clone(limiter),
        Arc::clone(kdf),
    )
}

/// With no hub database the body is still validated first
/// (`src/gobby/servers/routes/api_keys.py:120-121`): an empty object is FastAPI's 422 naming the
/// four required fields, for a fresh client and for a locked one.
#[tokio::test]
async fn no_hub_invalid_body_422() {
    const MISSING: &str = concat!(
        r#"{"detail":[{"type":"missing","loc":["body","email"],"msg":"Field required","input":{}},"#,
        r#"{"type":"missing","loc":["body","password"],"msg":"Field required","input":{}},"#,
        r#"{"type":"missing","loc":["body","machine_id"],"msg":"Field required","input":{}},"#,
        r#"{"type":"missing","loc":["body","label"],"msg":"Field required","input":{}}]}"#
    );
    let kdf = Arc::new(StandInKdf::default());
    let limiter = new_limiter(&TestClock::new());
    let bootstrap = bootstrap_with_no_hub(&kdf, &limiter);
    let fresh = post(&bootstrap, PEER, &json!({})).await;
    assert_eq!(
        fresh.outcome(),
        (422, Some("application/json"), MISSING),
        "a fresh client"
    );
    for _ in 1..=5 {
        limiter.record_failure(&format!("peer:{PEER}"));
    }
    let locked = post(&bootstrap, PEER, &claim(EMAIL, PASSWORD, MACHINE)).await;
    assert_eq!(locked.status, 429, "the client is locked");
    let reply = post(&bootstrap, PEER, &json!({})).await;
    assert_eq!(
        reply.outcome(),
        (422, Some("application/json"), MISSING),
        "a locked client"
    );
    assert_eq!(kdf.derivations(), 0);
}

/// With no hub database an email `normalize_user_email` refuses raises before the absent
/// database is touched (`src/gobby/storage/users.py:113-115`), so it is checked against the dummy
/// hash and answers a counted 401 (`src/gobby/servers/auth_service.py:739-747`). Five of them
/// lock the client, which then answers 429 before any verification, whatever the email
/// (`src/gobby/servers/routes/api_keys.py:123-132`).
#[tokio::test]
async fn no_hub_refused_email_401_then_429() {
    let kdf = Arc::new(StandInKdf::default());
    let bootstrap = bootstrap_with_no_hub(&kdf, &new_limiter(&TestClock::new()));
    for attempt in 1..=5 {
        let reply = post(&bootstrap, PEER, &claim("not-an-email", "wrong", MACHINE)).await;
        assert_eq!(
            reply.outcome(),
            (401, Some("application/json"), INVALID_BODY),
            "failure {attempt}"
        );
        assert_eq!(
            kdf.derivations(),
            attempt,
            "failure {attempt} costs one derivation"
        );
    }
    for email in ["not-an-email", EMAIL] {
        let locked = post(&bootstrap, PEER, &claim(email, PASSWORD, MACHINE)).await;
        assert_eq!(
            locked.outcome(),
            (429, Some("application/json"), LOCKOUT_BODY),
            "{email}"
        );
        assert_eq!(locked.header(RETRY_AFTER), Some("60"), "{email}");
    }
    assert_eq!(kdf.derivations(), 5, "a 429 verifies nothing");
}

/// With no hub database a normalized email fails at `None.fetchone`
/// (`src/gobby/servers/http.py:98`, `src/gobby/storage/users.py:114-119`), before any password
/// is hashed, and the global handler answers 500
/// (`src/gobby/servers/exception_handlers.py:123-145`). The route's own `_db()` runs only after a
/// verified password (`src/gobby/servers/routes/api_keys.py:127-136`), so its 503 `Database not
/// available` is never sent. The 500 neither counts a failure nor clears the count: between a
/// fourth and a fifth refused email, the fifth still answers 401 and the next request 429.
#[tokio::test]
async fn no_hub_normalized_email_500() {
    let kdf = Arc::new(StandInKdf::default());
    let bootstrap = bootstrap_with_no_hub(&kdf, &new_limiter(&TestClock::new()));
    let internal = (500, Some("application/json"), INTERNAL_BODY);
    let refused = claim("not-an-email", "wrong", MACHINE);

    let reply = post(&bootstrap, PEER, &claim(EMAIL, PASSWORD, MACHINE)).await;
    assert_eq!(reply.outcome(), internal, "a fresh client");
    assert_eq!(kdf.derivations(), 0, "no password was hashed");

    for attempt in 1..=4 {
        let reply = post(&bootstrap, PEER, &refused).await;
        assert_eq!(reply.status, 401, "refused email {attempt}");
    }
    for email in [EMAIL.to_owned(), format!("  {EMAIL} ")] {
        let reply = post(&bootstrap, PEER, &claim(&email, PASSWORD, MACHINE)).await;
        assert_eq!(reply.outcome(), internal, "{email:?}");
    }
    // A refused email with a password Python cannot encode fails at the dummy hash, uncounted.
    let surrogate = claim("not-an-email", "@surrogate@", MACHINE)
        .to_string()
        .replace("@surrogate@", r"x\ud800");
    let reply = post_text(&bootstrap, PEER, surrogate).await;
    assert_eq!(reply.outcome(), internal, "a surrogate password");
    assert_eq!(kdf.derivations(), 4, "only the refused emails were hashed");

    let fifth = post(&bootstrap, PEER, &refused).await;
    assert_eq!(fifth.status, 401, "the fifth refused email");
    let locked = post(&bootstrap, PEER, &claim(EMAIL, PASSWORD, MACHINE)).await;
    assert_eq!(
        locked.outcome(),
        (429, Some("application/json"), LOCKOUT_BODY)
    );
}

/// Bootstrap's database work is ordinary hub operations
/// (`src/gobby/servers/routes/api_keys.py:127-141`). The hub bounds a statement only under an
/// active operation deadline (`src/gobby/storage/hub/postgres_pool.py:405-425`), and bootstrap
/// opens none. The user lookup, the upsert, the node-ref allocation's owner lock and the mint
/// each wait for a lock as long as it is held, then the machine is claimed and its key issued.
#[test]
fn statements_wait_for_locks_without_a_bound() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let kdf = Arc::new(StandInKdf::default());
    let limiter = new_limiter(&TestClock::new());
    let bootstrap = fx.bootstrap(&kdf, &limiter);
    for (node_ref, lock) in [
        "LOCK TABLE users IN ACCESS EXCLUSIVE MODE",
        "LOCK TABLE machines IN ACCESS EXCLUSIVE MODE",
        // Conflicts with the allocation's `FOR UPDATE`, not with the upsert's foreign-key check.
        "SELECT id FROM users FOR NO KEY UPDATE",
        "LOCK TABLE api_keys IN ACCESS EXCLUSIVE MODE",
    ]
    .into_iter()
    .enumerate()
    {
        let machine = format!("58300000-0000-4000-8000-{node_ref:012}");
        let body = claim(EMAIL, PASSWORD, &machine);
        let reply = fx.on(waiting_an_hour(
            fx.run.url(),
            lock,
            post(&bootstrap, PEER, &body),
        ));
        assert_eq!(reply.status, 200, "{lock}: {}", reply.body);
        assert_eq!(
            fx.machine(&machine).map(|row| (row.owner, row.node_ref)),
            Some((USER.to_owned(), i32::try_from(node_ref).ok())),
            "{lock}"
        );
        assert_eq!(fx.keys_for(&machine).len(), 1, "{lock}");
    }
}
