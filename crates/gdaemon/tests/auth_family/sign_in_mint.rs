//! `POST /api/auth/sign-in-link` against Python's `mint`
//! (`src/gobby/servers/routes/browser_sign_in.py:121-165`).
//!
//! `_origin` (`:57-71`) refuses anything but a loopback peer on a loopback origin, an `Origin`
//! that differs from that origin, and a forwarded client that is not loopback. `_principal`
//! (`:74-99`) then reads the stamped key, a live managed bearer whose machine has an owner, and
//! break-glass on this daemon's machine, in that order, and never a cookie. A link is stored
//! under its token's hash for 120 seconds, and 1,024 live links refuse another (`:152-160`).
//!
//! Every answer Python's route builds carries `Cache-Control: no-store` and
//! `Referrer-Policy: no-referrer` (`:36`); the global handler's and the missing database's do
//! not. The origin vectors were read from the real Python route.
//!
//! A test with no `Fixture` signs in by the stamp, which reads no database. The others run on
//! their own migrated run database on the isolated test hub.

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
#[cfg(unix)]
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::body::Body;
use axum::http::header::{AUTHORIZATION, CONTENT_LENGTH, COOKIE, HOST, ORIGIN, USER_AGENT};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Response};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::auth_family::limiter::MonotonicClock;
use gobby_daemon::auth_family::sign_in::{
    PendingLink, Principal, PrincipalSource, SignIn, SignInLinks, SignInRequest,
};
use gobby_daemon::front_door::auth::KeyIdentity;
#[cfg(unix)]
use gobby_test_support::credentials::write_capability_signing_key;
use gobby_test_support::credentials::{AgentTokenClaims, mint_agent_token, mint_session_token};
use gobby_test_support::database::RunDatabase;
use http_body_util::BodyExt;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::runtime::Runtime;

use super::liveness::PrincipalGuard;
use super::sessions::waiting_an_hour;
use crate::fixture_database::ready_database;

/// The user of the stamped key, with no row anywhere.
pub(super) const STAMP_USER: &str = "58000000-0000-4000-8000-000000000001";
pub(super) const STAMP_KEY: &str = "58000000-0000-4000-8000-0000000000f1";
/// The owner of this daemon's machine.
pub(super) const LOCAL_USER: &str = "58000000-0000-4000-8000-000000000002";
/// The owner of the machine the managed capabilities name.
pub(super) const MANAGED_USER: &str = "58000000-0000-4000-8000-000000000003";
/// The user signed in by cookie, who owns no machine.
pub(super) const COOKIE_USER: &str = "58000000-0000-4000-8000-000000000004";
pub(super) const LOCAL_MACHINE: &str = "58100000-0000-4000-8000-000000000001";
pub(super) const MANAGED_MACHINE: &str = "58100000-0000-4000-8000-000000000002";
/// A machine with no row, so with no owner.
pub(super) const UNREGISTERED_MACHINE: &str = "58100000-0000-4000-8000-0000000000aa";
pub(super) const PROJECT: &str = "58200000-0000-4000-8000-000000000001";
pub(super) const OTHER_PROJECT: &str = "58200000-0000-4000-8000-0000000000aa";
/// A live session, number 1 of its project, and an expired one.
pub(super) const SESSION: &str = "58300000-0000-4000-8000-000000000001";
pub(super) const ENDED_SESSION: &str = "58300000-0000-4000-8000-000000000002";
pub(super) const RUN: &str = "58400000-0000-4000-8000-000000000001";
pub(super) const DONE_RUN: &str = "58400000-0000-4000-8000-000000000002";

pub(super) const SIGNING_KEY: [u8; 32] = [0x58; 32];
pub(super) const BREAK_GLASS: &str = "sign-in-test-break-glass";
pub(super) const COOKIE_TOKEN: &str = "sign-in-test-cookie";
pub(super) const EXPIRED_COOKIE_TOKEN: &str = "sign-in-test-expired-cookie";

pub(super) const LISTENER: &str = "127.0.0.1:60887";
pub(super) const LOOPBACK_ORIGIN: &str = "http://127.0.0.1:60887";
/// `_LINK_TTL` (`src/gobby/servers/routes/browser_sign_in.py:34`).
pub(super) const LINK_TTL: Duration = Duration::from_secs(120);
/// The live links that refuse another (`src/gobby/servers/routes/browser_sign_in.py:156`).
pub(super) const MAX_PENDING: usize = 1024;

pub(super) const NO_ORIGIN: &str = "Loopback origin required";
pub(super) const NO_PRINCIPAL: &str = "Verified operator or managed credential required";
pub(super) const TOO_MANY: &str = "Too many pending links";

/// `require_hub_database`'s 503 (`src/gobby/servers/routes/_database.py:22-25`).
pub(super) const NO_DATABASE_BODY: &str = r#"{"detail":"Database not available"}"#;
/// The global handler's pool-outage 503 (`src/gobby/servers/exception_handlers.py:107-119`).
pub(super) const HUB_UNAVAILABLE_BODY: &str =
    r#"{"status":"error","message":"Hub temporarily unavailable"}"#;
/// The global handler's 500 (`src/gobby/servers/exception_handlers.py:133-145`).
pub(super) const INTERNAL_ERROR_BODY: &str =
    r#"{"status":"error","message":"Internal server error","error_logged":true}"#;

/// A monotonic clock that moves only when a test advances it.
#[derive(Clone)]
pub(super) struct TestClock(Arc<Mutex<Instant>>);

impl TestClock {
    pub(super) fn new() -> Self {
        Self(Arc::new(Mutex::new(Instant::now())))
    }

    pub(super) fn advance(&self, by: Duration) {
        *self.0.lock().expect("clock") += by;
    }
}

impl MonotonicClock for TestClock {
    fn now(&self) -> Instant {
        *self.0.lock().expect("clock")
    }
}

pub(super) fn runtime() -> Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a tokio runtime")
}

fn pool_for(url: &str) -> Pool {
    Pool::build(
        url,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-auth-sign-in-test".into(),
            acquire_timeout: Duration::from_secs(2),
        },
    )
    .expect("a pool")
}

/// Sign-in with its links, its clock and a Gobby home that holds the signing key and the
/// break-glass credential.
pub(super) struct Door {
    pub(super) sign_in: SignIn<TestClock>,
    pub(super) links: Arc<SignInLinks<TestClock>>,
    pub(super) clock: TestClock,
    runtime: Runtime,
    _home: TempDir,
}

impl Door {
    /// Sign-in over the hub at `url`, or with no hub database, with `machine` as this daemon's
    /// machine. The pool lives on this door's runtime, which drives its connections.
    pub(super) fn new(url: Option<&str>, machine: &str) -> Self {
        let runtime = runtime();
        let pool = url.map(|url| Arc::new(runtime.block_on(async { pool_for(url) })));
        let home = tempfile::tempdir().expect("a Gobby home");
        #[cfg(unix)]
        {
            write_capability_signing_key(home.path(), &SIGNING_KEY).expect("write the signing key");
            write_break_glass(home.path());
        }
        let clock = TestClock::new();
        let links = Arc::new(SignInLinks::with_clock(clock.clone()));
        Self {
            sign_in: SignIn::new(
                pool,
                Arc::clone(&links),
                home.path().to_path_buf(),
                machine.to_owned(),
            ),
            links,
            clock,
            runtime,
            _home: home,
        }
    }

    /// Sign-in with no hub database at all.
    pub(super) fn without_hub() -> Self {
        Self::new(None, LOCAL_MACHINE)
    }

    pub(super) fn on<T>(&self, future: impl Future<Output = T>) -> T {
        self.runtime.block_on(future)
    }

    pub(super) fn send(&self, call: &Call) -> Answer {
        self.on(send(&self.sign_in, call))
    }

    /// The link a successful mint on [`LOOPBACK_ORIGIN`] stored.
    pub(super) fn link(&self, label: &str, answer: &Answer) -> PendingLink {
        let token = answer.token(label, LOOPBACK_ORIGIN);
        self.links
            .get(&sha256_hex(&token))
            .unwrap_or_else(|| panic!("{label}: no link is stored under the token's hash"))
    }

    /// The principal a successful mint verified.
    pub(super) fn principal(&self, label: &str, call: &Call) -> Principal {
        self.link(label, &self.send(call)).principal
    }
}

/// Write the break-glass file as Python does: owner-only, its value stripped when read.
#[cfg(unix)]
pub(super) fn write_break_glass(home: &Path) {
    use std::os::unix::fs::PermissionsExt as _;

    let path = home.join("break_glass");
    std::fs::write(&path, format!("{BREAK_GLASS}\n")).expect("write the break-glass file");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        .expect("an owner-only break-glass file");
}

/// A run database with three users, two owned machines, a live and an expired session, and a
/// running and a finished agent run.
pub(super) struct Fixture {
    pub(super) client: postgres::Client,
    pub(super) run: RunDatabase,
}

impl Fixture {
    /// `None` after a skip line when `DATABASE_URL` is unset.
    pub(super) fn open() -> Option<Self> {
        let run = ready_database()?;
        let mut client =
            connect_readwrite_without_grant(run.url()).expect("connect the run database");
        client
            .batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash) VALUES \
                     ('{LOCAL_USER}', 'sign-in-local@example.test', 'Fixture', 'unused'), \
                     ('{MANAGED_USER}', 'sign-in-managed@example.test', 'Fixture', 'unused'), \
                     ('{COOKIE_USER}', 'sign-in-cookie@example.test', 'Fixture', 'unused'); \
                 INSERT INTO machines (id, owner_user_id) VALUES \
                     ('{LOCAL_MACHINE}', '{LOCAL_USER}'), \
                     ('{MANAGED_MACHINE}', '{MANAGED_USER}'); \
                 INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'sign-in-fixture'); \
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, \
                                       seq_num) VALUES \
                     ('{SESSION}', 'sign-in-live', '{MANAGED_MACHINE}', 'test', '{PROJECT}', \
                      'active', 1), \
                     ('{ENDED_SESSION}', 'sign-in-ended', '{MANAGED_MACHINE}', 'test', \
                      '{PROJECT}', 'expired', 2); \
                 INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, \
                                         status) VALUES \
                     ('{RUN}', '{MANAGED_MACHINE}', '{SESSION}', 'claude', 'fixture', \
                      'running'), \
                     ('{DONE_RUN}', '{MANAGED_MACHINE}', '{SESSION}', 'claude', 'fixture', \
                      'success');"
            ))
            .expect("insert the fixture rows");
        Some(Self { client, run })
    }

    pub(super) fn door(&self) -> Door {
        self.door_on(LOCAL_MACHINE)
    }

    /// Sign-in over this database on a daemon whose machine is `machine`.
    pub(super) fn door_on(&self, machine: &str) -> Door {
        Door::new(Some(self.run.url()), machine)
    }

    pub(super) fn execute(&mut self, statement: &str) {
        self.client.batch_execute(statement).expect(statement);
    }

    /// Plant a session row of [`COOKIE_USER`] that expires `seconds` from now.
    pub(super) fn plant_cookie(&mut self, token: &str, seconds: f64) {
        self.client
            .execute(
                "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at, remember_me) \
                 VALUES (gen_random_uuid(), $1::text::uuid, $2, \
                 now() + make_interval(secs => $3), false)",
                &[&COOKIE_USER, &sha256_hex(token), &seconds],
            )
            .expect("plant a session row");
    }

    /// The token hashes of every session row, sorted.
    pub(super) fn cookies(&mut self) -> Vec<String> {
        self.client
            .query(
                "SELECT token_hash FROM auth_sessions ORDER BY token_hash",
                &[],
            )
            .expect("read the session rows")
            .iter()
            .map(|row| row.get(0))
            .collect()
    }
}

/// One mint request.
#[derive(Clone)]
pub(super) struct Call {
    headers: HeaderMap,
    pub(super) stamp: Option<KeyIdentity>,
    peer: Option<IpAddr>,
    local: Option<SocketAddr>,
    https: bool,
}

impl Call {
    /// A request with no credential from a loopback peer, its `Host` this listener's.
    pub(super) fn local() -> Self {
        let mut headers = HeaderMap::new();
        headers.insert(HOST, HeaderValue::from_static(LISTENER));
        Self {
            headers,
            stamp: None,
            peer: Some(IpAddr::from([127, 0, 0, 1])),
            local: Some(address(LISTENER)),
            https: false,
        }
    }

    /// [`Call::local`] with the front door's stamp, which signs in whatever the database says.
    pub(super) fn stamped() -> Self {
        Self {
            stamp: Some(KeyIdentity {
                user_id: STAMP_USER.to_owned(),
                machine_id: LOCAL_MACHINE.to_owned(),
                key_id: STAMP_KEY.to_owned(),
            }),
            ..Self::local()
        }
    }

    /// A managed caller presenting `token` with the identity headers it must bind.
    pub(super) fn managed(token: &str, owner: &[(&str, &str)]) -> Self {
        Self::local()
            .with("authorization", &format!("Bearer {token}"))
            .with("x-gobby-session-id", SESSION)
            .with("x-gobby-project-id", PROJECT)
            .with_all(owner)
    }

    /// The live agent run's caller.
    pub(super) fn run() -> Self {
        Self::managed(
            &run_token(RUN, MANAGED_MACHINE),
            &[("x-gobby-agent-run-id", RUN)],
        )
    }

    /// The live session's caller.
    pub(super) fn session() -> Self {
        Self::managed(&session_token(SESSION, 3600), &[])
    }

    pub(super) fn break_glass() -> Self {
        Self::local().with_break_glass()
    }

    pub(super) fn with_break_glass(self) -> Self {
        self.with("x-gobby-break-glass", BREAK_GLASS)
    }

    pub(super) fn with(self, name: &str, value: &str) -> Self {
        self.with_bytes(name, value.as_bytes())
    }

    /// Append one header, after any of the same name.
    pub(super) fn with_bytes(mut self, name: &str, value: &[u8]) -> Self {
        self.headers.append(
            HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
            HeaderValue::from_bytes(value).expect("a header value"),
        );
        self
    }

    pub(super) fn with_all(self, pairs: &[(&str, &str)]) -> Self {
        pairs
            .iter()
            .fold(self, |call, (name, value)| call.with(name, value))
    }

    pub(super) fn without(mut self, name: &str) -> Self {
        self.headers.remove(name);
        self
    }

    /// Replace the `Host` header, or remove it with `None`.
    pub(super) fn host(self, value: Option<&[u8]>) -> Self {
        let bare = self.without("host");
        match value {
            Some(value) => bare.with_bytes("host", value),
            None => bare,
        }
    }

    pub(super) fn with_peer(self, peer: Option<&str>) -> Self {
        Self {
            peer: peer.map(|peer| peer.parse().expect("a peer address")),
            ..self
        }
    }

    pub(super) fn on_listener(self, local: Option<&str>) -> Self {
        Self {
            local: local.map(address),
            ..self
        }
    }

    pub(super) fn over_tls(self) -> Self {
        Self {
            https: true,
            ..self
        }
    }

    /// What the sign-in routes read from this request.
    pub(super) fn request(&self) -> SignInRequest<'_> {
        SignInRequest {
            headers: &self.headers,
            stamp: self.stamp.as_ref(),
            peer: self.peer,
            local: self.local,
            https: self.https,
        }
    }
}

fn address(text: &str) -> SocketAddr {
    text.parse().expect("a socket address")
}

fn now_seconds() -> i64 {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("the clock is after the epoch");
    i64::try_from(elapsed.as_secs()).expect("the clock fits in an i64")
}

/// A live token signed by `key`, owned by `run` or `execution`.
fn owned_token(
    key: &[u8],
    kind: &str,
    run: Option<&str>,
    execution: Option<&str>,
    machine: &str,
) -> String {
    let now = now_seconds();
    mint_agent_token(
        key,
        &AgentTokenClaims {
            session_id: SESSION,
            project_id: PROJECT,
            machine_id: machine,
            iat: now,
            exp: now + 3600,
            agent_run_id: run,
            managed_execution_id: execution,
            kind: Some(kind),
        },
    )
}

pub(super) fn run_token(run: &str, machine: &str) -> String {
    owned_token(&SIGNING_KEY, "agent_run", Some(run), None, machine)
}

fn session_token(session: &str, ttl_seconds: i64) -> String {
    mint_session_token(
        &SIGNING_KEY,
        session,
        PROJECT,
        MANAGED_MACHINE,
        now_seconds(),
        ttl_seconds,
    )
}

pub(super) fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A whole answer: its status, every header but `Content-Length` in name order, and its body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Outcome {
    pub(super) status: u16,
    pub(super) headers: Vec<(String, String)>,
    pub(super) body: String,
}

/// An answer the route builds itself, which no cache may store.
fn route_answer(status: u16, body: String) -> Outcome {
    Outcome {
        status,
        headers: [
            ("cache-control", "no-store"),
            ("content-type", "application/json"),
            ("referrer-policy", "no-referrer"),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .to_vec(),
        body,
    }
}

pub(super) fn refused(status: u16, error: &str) -> Outcome {
    route_answer(status, format!(r#"{{"error":"{error}"}}"#))
}

/// An answer built outside the route, with its content type alone.
pub(super) fn plain_answer(status: u16, body: &str) -> Outcome {
    Outcome {
        status,
        headers: vec![("content-type".to_owned(), "application/json".to_owned())],
        body: body.to_owned(),
    }
}

pub(super) struct Answer(pub(super) Outcome);

impl Answer {
    /// The token of a successful mint on `origin`, once the whole answer is the 200 Python
    /// renders around a `token_urlsafe(32)` token (`:135`, `:162-165`).
    pub(super) fn token(&self, label: &str, origin: &str) -> String {
        assert_eq!(self.0.status, 200, "{label}: {:?}", self.0);
        let token: String = self
            .0
            .body
            .strip_prefix(&format!(r#"{{"url":"{origin}/api/auth/sign-in?token="#))
            .unwrap_or_else(|| panic!("{label}: the link is on {origin}: {}", self.0.body))
            .chars()
            .take_while(|c| *c != '"')
            .collect();
        assert!(
            token.len() == 43
                && token
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_'),
            "{label}: 32 random bytes in unpadded URL-safe base64, not {token}"
        );
        assert_eq!(
            self.0,
            route_answer(
                200,
                format!(r#"{{"url":"{origin}/api/auth/sign-in?token={token}","expires_in":120}}"#)
            ),
            "{label}"
        );
        token
    }

    /// The origin of a minted link, or the whole refusal.
    pub(super) fn origin(&self) -> Result<String, Outcome> {
        let link = self
            .0
            .body
            .strip_prefix(r#"{"url":""#)
            .and_then(|rest| rest.split_once("/api/auth/sign-in?token="));
        match link {
            Some((origin, _)) if self.0.status == 200 => Ok(origin.to_owned()),
            _ => Err(self.0.clone()),
        }
    }
}

async fn send(sign_in: &SignIn<TestClock>, call: &Call) -> Answer {
    Answer(outcome(sign_in.mint(call.request()).await).await)
}

/// Read a whole answer.
pub(super) async fn outcome(response: Response<Body>) -> Outcome {
    let (parts, body) = response.into_parts();
    let bytes = body.collect().await.expect("read the body").to_bytes();
    let mut headers: Vec<(String, String)> = parts
        .headers
        .iter()
        .filter(|(name, _)| *name != CONTENT_LENGTH)
        .map(|(name, value)| {
            let value = value.to_str().expect("an ASCII header");
            (name.as_str().to_owned(), value.to_owned())
        })
        .collect();
    headers.sort();
    Outcome {
        status: parts.status.as_u16(),
        headers,
        body: String::from_utf8(bytes.to_vec()).expect("a UTF-8 body"),
    }
}

/// A labelled call's minted origin, or its refusal.
type LabelledOrigin = (String, Result<String, Outcome>);

/// Send each labelled call: the origin each link was minted on, and the one it should be, where
/// `None` stands for the whole 403.
fn origins(cases: Vec<(String, Call, Option<&str>)>) -> (Vec<LabelledOrigin>, Vec<LabelledOrigin>) {
    let door = Door::without_hub();
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for (label, call, origin) in cases {
        observed.push((label.clone(), door.send(&call).origin()));
        expected.push((
            label,
            origin
                .map(str::to_owned)
                .ok_or_else(|| refused(403, NO_ORIGIN)),
        ));
    }
    (observed, expected)
}

/// The link's origin is the request's scheme and authority as the `Host` header spells them
/// (`src/gobby/servers/routes/browser_sign_in.py:58-63`). Only `127.0.0.1`, `localhost` and
/// `::1` are loopback hosts here, case aside: no other address or spelling is. Starlette reads a
/// missing or malformed `Host`, or one with an impossible port, as the listener's own address,
/// without its scheme's default port (`starlette/datastructures.py:43-55`,
/// `starlette/_utils.py:115-133`). The peer must be a loopback address, an IPv4-mapped one
/// included (`src/gobby/servers/routes/browser_sign_in.py:61-62`,
/// `src/gobby/config/bootstrap.py:298-306`).
#[test]
fn origin_scheme_host_peer_vectors() {
    let host = |value: &'static [u8], origin| {
        (
            format!("host {}", value.escape_ascii()),
            Call::stamped().host(Some(value)),
            origin,
        )
    };
    let listener = |label: &str, call: Call, local, origin| {
        (
            format!("no host, {label}"),
            call.host(None).on_listener(local),
            origin,
        )
    };
    let peer = |peer: Option<&str>, origin| {
        (
            format!("peer {peer:?}"),
            Call::stamped().with_peer(peer),
            origin,
        )
    };
    let (observed, expected) = origins(vec![
        host(b"127.0.0.1:60887", Some("http://127.0.0.1:60887")),
        host(b"localhost:60887", Some("http://localhost:60887")),
        host(b"[::1]:60887", Some("http://[::1]:60887")),
        host(b"127.0.0.1", Some("http://127.0.0.1")),
        host(b"127.0.0.1:80", Some("http://127.0.0.1:80")),
        host(b"127.0.0.1:0060887", Some("http://127.0.0.1:0060887")),
        host(b"LocalHost:60887", Some("http://LocalHost:60887")),
        host(b"localhost.:60887", None),
        host(b"127.0.0.2:60887", None),
        host(b"[0:0:0:0:0:0:0:1]:60887", None),
        host(b"[::ffff:127.0.0.1]:60887", None),
        host(b"127.0.0.1.example.com", None),
        host(b"192.168.1.2:60887", None),
        host(b"0.0.0.0:60887", None),
        host(b"example.com", None),
        host(b"127.0.0.1,example.com", None),
        // Malformed, so the listener's address is read instead.
        host(b"user@127.0.0.1:60887", Some(LOOPBACK_ORIGIN)),
        host(b"127.0.0.1:99999", Some(LOOPBACK_ORIGIN)),
        host(b"127.0.0.1:", Some(LOOPBACK_ORIGIN)),
        host(b"", Some(LOOPBACK_ORIGIN)),
        host(b"::1:60887", Some(LOOPBACK_ORIGIN)),
        host(b"127.0.0.1\xa0", Some(LOOPBACK_ORIGIN)),
        (
            "the first of two hosts".to_owned(),
            Call::stamped().with("host", "example.com"),
            Some(LOOPBACK_ORIGIN),
        ),
        (
            "https".to_owned(),
            Call::stamped().over_tls(),
            Some("https://127.0.0.1:60887"),
        ),
        listener(
            "IPv4",
            Call::stamped(),
            Some(LISTENER),
            Some(LOOPBACK_ORIGIN),
        ),
        listener(
            "IPv6",
            Call::stamped(),
            Some("[::1]:60887"),
            Some("http://[::1]:60887"),
        ),
        listener(
            "http's port",
            Call::stamped(),
            Some("127.0.0.1:80"),
            Some("http://127.0.0.1"),
        ),
        listener(
            "https's port over http",
            Call::stamped(),
            Some("127.0.0.1:443"),
            Some("http://127.0.0.1:443"),
        ),
        listener(
            "https's port",
            Call::stamped().over_tls(),
            Some("127.0.0.1:443"),
            Some("https://127.0.0.1"),
        ),
        listener("LAN", Call::stamped(), Some("192.168.1.2:60887"), None),
        listener("no listener address", Call::stamped(), None, None),
        peer(Some("127.0.0.1"), Some(LOOPBACK_ORIGIN)),
        peer(Some("127.8.9.1"), Some(LOOPBACK_ORIGIN)),
        peer(Some("::1"), Some(LOOPBACK_ORIGIN)),
        peer(Some("::ffff:127.0.0.1"), Some(LOOPBACK_ORIGIN)),
        peer(Some("192.168.1.2"), None),
        peer(Some("::ffff:10.0.0.1"), None),
        peer(Some("0.0.0.0"), None),
        peer(Some("::"), None),
        peer(None, None),
    ]);
    assert_eq!(observed, expected);
}

/// A supplied `Origin` must be the request's own origin, character for character: a loopback
/// alias, another or a left-out port, another scheme, another letter case and an opaque origin
/// are all refused, and so is an empty value. Only the first of a repeated header is read
/// (`src/gobby/servers/routes/browser_sign_in.py:64-66`).
#[test]
fn origin_alias_or_port_mismatch_403() {
    let origin = |supplied: &str, expected| {
        (
            format!("origin {supplied:?}"),
            Call::stamped().with("origin", supplied),
            expected,
        )
    };
    let on_host = |host: &'static str, supplied: &str, expected| {
        (
            format!("host {host}, origin {supplied}"),
            Call::stamped()
                .host(Some(host.as_bytes()))
                .with("origin", supplied),
            expected,
        )
    };
    let (observed, expected) = origins(vec![
        origin(LOOPBACK_ORIGIN, Some(LOOPBACK_ORIGIN)),
        origin("http://localhost:60887", None),
        origin("http://[::1]:60887", None),
        origin("http://127.0.0.1:60888", None),
        origin("http://127.0.0.1", None),
        origin("https://127.0.0.1:60887", None),
        origin("HTTP://127.0.0.1:60887", None),
        origin("http://127.0.0.1:60887/", None),
        origin("null", None),
        origin("", None),
        on_host("127.0.0.1:80", "http://127.0.0.1", None),
        on_host("LocalHost:60887", "http://localhost:60887", None),
        on_host(
            "LocalHost:60887",
            "http://LocalHost:60887",
            Some("http://LocalHost:60887"),
        ),
        (
            "its own origin, then another".to_owned(),
            Call::stamped()
                .with("origin", LOOPBACK_ORIGIN)
                .with("origin", "null"),
            Some(LOOPBACK_ORIGIN),
        ),
        (
            "another origin, then its own".to_owned(),
            Call::stamped()
                .with("origin", "null")
                .with("origin", LOOPBACK_ORIGIN),
            None,
        ),
    ]);
    assert_eq!(observed, expected);
}

/// The whole `X-Forwarded-For` value must be one loopback host, as `is_loopback_host` reads it:
/// stripped of Python's whitespace, `localhost` in any case or a loopback address, its brackets
/// dropped independently (`src/gobby/servers/routes/browser_sign_in.py:67-70`,
/// `src/gobby/config/bootstrap.py:298-306`). A list is never one, even of loopback addresses.
#[test]
fn xff_whole_value_loopback() {
    let forwarded = |value: &'static [u8], origin| {
        (
            format!("forwarded for {}", value.escape_ascii()),
            Call::stamped().with_bytes("x-forwarded-for", value),
            origin,
        )
    };
    let mut cases: Vec<(String, Call, Option<&str>)> = [
        &b"127.0.0.1"[..],
        b"127.8.9.1",
        b"::1",
        b"[::1]",
        b"[::1",
        b"::1]",
        b"::1%0",
        b"::ffff:127.0.0.1",
        b"localhost",
        b"LOCALHOST",
        b" 127.0.0.1\t",
        b"\xa0127.0.0.1\x85",
    ]
    .into_iter()
    .map(|value| forwarded(value, Some(LOOPBACK_ORIGIN)))
    .collect();
    cases.extend(
        [
            &b"127.0.0.1, 127.0.0.1"[..],
            b"127.0.0.1,",
            b"203.0.113.9, 127.0.0.1",
            b"127.0.0.1, 203.0.113.9",
            b"203.0.113.9",
            b"127.0.0.1:60887",
            b"::1%",
            b"localhost.",
            b"127.1",
            b"0127.0.0.1",
            b"unknown",
        ]
        .into_iter()
        .map(|value| forwarded(value, None)),
    );
    cases.push((
        "loopback, then external".to_owned(),
        Call::stamped()
            .with("x-forwarded-for", "127.0.0.1")
            .with("x-forwarded-for", "203.0.113.9"),
        Some(LOOPBACK_ORIGIN),
    ));
    cases.push((
        "external, then loopback".to_owned(),
        Call::stamped()
            .with("x-forwarded-for", "203.0.113.9")
            .with("x-forwarded-for", "127.0.0.1"),
        None,
    ));
    let (observed, expected) = origins(cases);
    assert_eq!(observed, expected);
}

/// An `X-Forwarded-For` that is present but empty, or only whitespace, names no loopback host,
/// so it is refused, where a missing one passes
/// (`src/gobby/servers/routes/browser_sign_in.py:68-70`).
#[test]
fn empty_xff_403() {
    let (observed, expected) = origins(vec![
        ("absent".to_owned(), Call::stamped(), Some(LOOPBACK_ORIGIN)),
        (
            "empty".to_owned(),
            Call::stamped().with("x-forwarded-for", ""),
            None,
        ),
        (
            "a space".to_owned(),
            Call::stamped().with("x-forwarded-for", " "),
            None,
        ),
    ]);
    assert_eq!(observed, expected);
}

/// The stamped key is the principal before any other credential is read: a live managed bearer,
/// break-glass and a cookie beside it change nothing, and its link keeps none of their headers
/// (`src/gobby/servers/routes/browser_sign_in.py:76-78`, `:137-138`). It reads no database, and
/// the link lives 120 seconds on the origin it was minted on (`:152`, `:160`).
#[test]
fn stamp_first() {
    let operator = Principal {
        user_id: STAMP_USER.to_owned(),
        source: PrincipalSource::Operator,
        session_id: None,
        run_id: None,
        key_id: Some(STAMP_KEY.to_owned()),
    };
    let alone = Door::without_hub();
    let first = alone.send(&Call::stamped());
    let link = alone.link("the stamp, no hub", &first);
    assert_eq!(link.principal, operator);
    assert_eq!(link.origin, LOOPBACK_ORIGIN);
    assert_eq!(link.deadline, alone.clock.now() + LINK_TTL);
    assert_eq!(link.managed_headers, None);
    let second = alone.send(&Call::stamped());
    assert_ne!(
        first.token("the first link", LOOPBACK_ORIGIN),
        second.token("the second link", LOOPBACK_ORIGIN),
        "each link has its own token"
    );

    #[cfg(unix)]
    {
        let Some(mut fx) = Fixture::open() else {
            return;
        };
        fx.plant_cookie(COOKIE_TOKEN, 3600.0);
        let door = fx.door();
        let beside = Call {
            stamp: Call::stamped().stamp,
            ..Call::run()
                .with_break_glass()
                .with("cookie", &format!("gobby_session={COOKIE_TOKEN}"))
        };
        let link = door.link("the stamp beside every credential", &door.send(&beside));
        assert_eq!(link.principal, operator);
        assert_eq!(link.managed_headers, None);
    }
}

/// A live managed capability signs in the owner of the machine it names, with its session and
/// its run or execution id, even beside break-glass
/// (`src/gobby/servers/routes/browser_sign_in.py:79-90`). A session reference that resolves to
/// the claimed session is the claimed session (`src/gobby/servers/auth_service.py:199-203`).
#[cfg(unix)]
#[test]
fn managed_bearer_owned_machine() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let (execution, _guard) = issue_execution(&mut fx);
    let door = fx.door();
    let managed = |run: Option<&str>| Principal {
        user_id: MANAGED_USER.to_owned(),
        source: PrincipalSource::Managed,
        session_id: Some(SESSION.to_owned()),
        run_id: run.map(str::to_owned),
        key_id: None,
    };
    for (label, call, run) in [
        ("an agent run", Call::run(), Some(RUN)),
        ("a session", Call::session(), None),
        (
            "a managed execution",
            execution_call(&execution),
            Some(execution.as_str()),
        ),
        (
            "an agent run beside break-glass",
            Call::run().with_break_glass(),
            Some(RUN),
        ),
        (
            "a session named by number",
            Call::run()
                .without("x-gobby-session-id")
                .with("x-gobby-session-id", "#1"),
            Some(RUN),
        ),
    ] {
        assert_eq!(door.principal(label, &call), managed(run), "{label}");
    }
}

/// A managed capability Python refuses signs no one in, and its link is never stored: one that
/// is forged or expired, whose run or session has ended, or whose identity headers do not bind
/// it (`src/gobby/servers/auth_service.py:652-672`, `:183-222`). The live caller in the same
/// fixture does sign in.
#[cfg(unix)]
#[test]
fn refused_managed_bearer_401() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let door = fx.door();
    let forged = owned_token(&[0x59; 32], "agent_run", Some(RUN), None, MANAGED_MACHINE);
    let calls = [
        (
            "another signing key",
            Call::managed(&forged, &[("x-gobby-agent-run-id", RUN)]),
        ),
        (
            "an expired token",
            Call::managed(&session_token(SESSION, -60), &[]),
        ),
        (
            "a finished run",
            Call::managed(
                &run_token(DONE_RUN, MANAGED_MACHINE),
                &[("x-gobby-agent-run-id", DONE_RUN)],
            ),
        ),
        (
            "an ended session",
            Call::managed(&session_token(ENDED_SESSION, 3600), &[])
                .without("x-gobby-session-id")
                .with("x-gobby-session-id", ENDED_SESSION),
        ),
        ("no project", Call::run().without("x-gobby-project-id")),
        ("no session", Call::run().without("x-gobby-session-id")),
        ("no run", Call::run().without("x-gobby-agent-run-id")),
        (
            "another project",
            Call::run()
                .without("x-gobby-project-id")
                .with("x-gobby-project-id", OTHER_PROJECT),
        ),
        (
            "another run",
            Call::run()
                .without("x-gobby-agent-run-id")
                .with("x-gobby-agent-run-id", DONE_RUN),
        ),
        (
            "another session",
            Call::run()
                .without("x-gobby-session-id")
                .with("x-gobby-session-id", "#2"),
        ),
        (
            "another scheme",
            Call::run().without("authorization").with(
                "authorization",
                &format!("Basic {}", run_token(RUN, MANAGED_MACHINE)),
            ),
        ),
    ];
    for (label, call) in calls {
        assert_eq!(door.send(&call).0, refused(401, NO_PRINCIPAL), "{label}");
    }
    assert_eq!(
        door.principal("the live run", &Call::run()).source,
        PrincipalSource::Managed
    );
}

/// A verified capability whose machine has no row, and so no owner, is no principal by itself,
/// and the next step decides: break-glass beside it signs in this machine's owner as an
/// operator, with no managed headers kept (`src/gobby/servers/routes/browser_sign_in.py:81-98`).
#[cfg(unix)]
#[test]
fn managed_unowned_falls_through() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let door = fx.door();
    let unowned = Call::managed(
        &run_token(RUN, UNREGISTERED_MACHINE),
        &[("x-gobby-agent-run-id", RUN)],
    );
    assert_eq!(
        door.send(&unowned).0,
        refused(401, NO_PRINCIPAL),
        "an unregistered machine alone"
    );
    let link = door.link(
        "an unregistered machine beside break-glass",
        &door.send(&unowned.with_break_glass()),
    );
    assert_eq!(link.principal, operator_local());
    assert_eq!(link.managed_headers, None);
}

/// Break-glass signs in the owner of this daemon's machine, with no session, run or key
/// (`src/gobby/servers/routes/browser_sign_in.py:91-98`), also when a bearer beside it is no
/// capability. A wrong value, or a machine with no row, signs no one in.
#[cfg(unix)]
#[test]
fn break_glass_local_owned() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let door = fx.door();
    let link = door.link("break-glass", &door.send(&Call::break_glass()));
    assert_eq!(link.principal, operator_local());
    assert_eq!(link.managed_headers, None);
    assert_eq!(
        door.principal(
            "break-glass beside a garbage bearer",
            &Call::break_glass().with("authorization", "Bearer sign-in-test-garbage")
        ),
        operator_local()
    );
    assert_eq!(
        door.send(&Call::local().with("x-gobby-break-glass", "sign-in-test-wrong"))
            .0,
        refused(401, NO_PRINCIPAL),
        "a wrong value"
    );
    assert_eq!(
        fx.door_on(UNREGISTERED_MACHINE)
            .send(&Call::break_glass())
            .0,
        refused(401, NO_PRINCIPAL),
        "an unregistered machine"
    );
}

/// No cookie is read (`src/gobby/servers/routes/browser_sign_in.py:74-99`): beside break-glass a
/// live one does not change who signs in, alone neither a live nor an expired one signs in, and
/// the expired row is not deleted, as a validated cookie's would be
/// (`src/gobby/storage/auth.py:55-72`).
#[test]
fn cookie_never_read() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant_cookie(COOKIE_TOKEN, 3600.0);
    fx.plant_cookie(EXPIRED_COOKIE_TOKEN, -3600.0);
    let planted = fx.cookies();
    assert_eq!(planted.len(), 2, "both rows are planted");
    let door = fx.door();
    for token in [COOKIE_TOKEN, EXPIRED_COOKIE_TOKEN] {
        let cookie = format!("gobby_session={token}");
        #[cfg(unix)]
        assert_eq!(
            door.principal(
                "break-glass beside a cookie",
                &Call::break_glass().with("cookie", &cookie)
            ),
            operator_local(),
            "{token}"
        );
        assert_eq!(
            door.send(&Call::local().with("cookie", &cookie)).0,
            refused(401, NO_PRINCIPAL),
            "{token} alone"
        );
    }
    assert_eq!(fx.cookies(), planted, "no session row was touched");
}

/// A loopback request with no credential, or with identity headers a client wrote itself, has no
/// principal (`src/gobby/servers/routes/browser_sign_in.py:99`, `:129-134`). It is answered with
/// no hub too, because nothing it carries needs one.
#[test]
fn no_principal_401() {
    let door = Door::without_hub();
    let forged = Call::local().with_all(&[
        ("x-gobby-user-id", STAMP_USER),
        ("x-gobby-machine-id", LOCAL_MACHINE),
        ("x-gobby-key-id", STAMP_KEY),
        ("x-gobby-front-door", "sign-in-test-forged"),
        ("authorization", "Bearer invented"),
    ]);
    for (label, call) in [
        ("no credential", Call::local()),
        ("forged identity headers", forged),
        (
            "the scheme alone",
            Call::local().with("authorization", "Bearer"),
        ),
        (
            "an empty authorization",
            Call::local().with("authorization", ""),
        ),
    ] {
        assert_eq!(door.send(&call).0, refused(401, NO_PRINCIPAL), "{label}");
    }
}

/// Expired links are purged before the live ones are counted, and 1,024 live links refuse
/// another with 429 until one expires; no live link is dropped to make room
/// (`src/gobby/servers/routes/browser_sign_in.py:152-160`). A link expires at 120 seconds
/// exactly (`:154`). A request with no origin or no principal is refused as such even then,
/// because both are decided first (`:123-134`).
#[test]
fn purge_then_cap_429() {
    let door = Door::without_hub();
    let mint = |label: &str| {
        let answer = door.send(&Call::stamped());
        sha256_hex(&answer.token(label, LOOPBACK_ORIGIN))
    };
    let oldest = mint("the oldest link");
    door.clock.advance(Duration::from_secs(1));
    let rest: Vec<String> = (1..MAX_PENDING)
        .map(|index| mint(&format!("link {index}")))
        .collect();
    let full = || {
        assert_eq!(door.send(&Call::stamped()).0, refused(429, TOO_MANY));
        assert_eq!(
            door.send(&Call::local()).0,
            refused(401, NO_PRINCIPAL),
            "no principal, full"
        );
        assert_eq!(
            door.send(&Call::stamped().with("origin", "null")).0,
            refused(403, NO_ORIGIN),
            "no origin, full"
        );
    };
    full();

    // One tick before the oldest link's 120 seconds, all 1,024 still live.
    door.clock
        .advance(LINK_TTL - Duration::from_secs(1) - Duration::from_nanos(1));
    full();
    assert!(door.links.get(&oldest).is_some(), "the oldest link lives");

    // At exactly 120 seconds it alone is purged, and its place is the only one.
    door.clock.advance(Duration::from_nanos(1));
    let newest = mint("a link in the expired one's place");
    assert!(door.links.get(&oldest).is_none(), "the oldest is purged");
    full();
    assert!(
        rest.iter().all(|hash| door.links.get(hash).is_some()),
        "every link minted later is kept"
    );

    // A second on, the rest expire together.
    door.clock.advance(Duration::from_secs(1));
    let after = mint("a link once the rest expired");
    assert!(
        rest.iter().all(|hash| door.links.get(hash).is_none()),
        "every expired link is purged"
    );
    assert!(door.links.get(&newest).is_some(), "a live link is kept");
    assert!(door.links.get(&after).is_some(), "the new link is stored");
}

/// A managed caller's link keeps exactly the six headers that verified it, so that it can be
/// verified again, and nothing else of the request
/// (`src/gobby/servers/routes/browser_sign_in.py:137-151`). Verification reads the first of a
/// repeated header and the link keeps the last: Python builds it as a dict over every header
/// (`:139-143`).
#[cfg(unix)]
#[test]
fn managed_captures_six_headers() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let (execution, _guard) = issue_execution(&mut fx);
    let door = fx.door();
    let kept = |call: &Call, names: &[&str]| -> HeaderMap {
        names
            .iter()
            .map(|name| {
                let name = HeaderName::from_bytes(name.as_bytes()).expect("a header name");
                let value = call.headers[&name].clone();
                (name, value)
            })
            .collect()
    };
    let extra = |call: Call| {
        call.with("cookie", "gobby_session=sign-in-test")
            .with("origin", LOOPBACK_ORIGIN)
            .with("user-agent", "sign-in-test")
            .with("x-forwarded-for", "127.0.0.1")
            .with("x-gobby-break-glass", "sign-in-test-wrong")
            .with("x-gobby-machine-id", MANAGED_MACHINE)
    };

    let run = Call::run().with("x-gobby-caller-project-id", PROJECT);
    let expected = kept(
        &run,
        &[
            "authorization",
            "x-gobby-session-id",
            "x-gobby-project-id",
            "x-gobby-caller-project-id",
            "x-gobby-agent-run-id",
        ],
    );
    let sent = extra(run);
    for dropped in [HOST, COOKIE, ORIGIN, USER_AGENT] {
        assert!(sent.headers.contains_key(&dropped), "{dropped} is sent");
    }
    let link = door.link("an agent run", &door.send(&sent));
    assert_eq!(link.managed_headers, Some(expected), "an agent run");

    let call = execution_call(&execution);
    let expected = kept(
        &call,
        &[
            "authorization",
            "x-gobby-session-id",
            "x-gobby-project-id",
            "x-gobby-managed-execution-id",
        ],
    );
    let link = door.link("a managed execution", &door.send(&extra(call)));
    assert_eq!(link.managed_headers, Some(expected), "a managed execution");

    let repeated = Call::run().with("x-gobby-project-id", OTHER_PROJECT);
    let link = door.link("a repeated project", &door.send(&repeated));
    let headers = link.managed_headers.expect("a managed link keeps headers");
    assert_eq!(
        headers
            .get_all("x-gobby-project-id")
            .iter()
            .collect::<Vec<_>>(),
        [OTHER_PROJECT],
        "the last value alone is kept"
    );
    assert_eq!(
        headers.get(AUTHORIZATION),
        repeated.headers.get(AUTHORIZATION)
    );
}

/// A browser's live cookie mints nothing. Sent from the web UI's development origin it is
/// refused as no loopback origin, before any principal is read
/// (`tests/contracts/v3/auth_sign_in_link_cookie.json`); sent from this origin it is no principal
/// (`tests/servers/routes/test_browser_sign_in.py:115-127`).
#[test]
fn cookie_only_403_and_loopback_401() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant_cookie(COOKIE_TOKEN, 3600.0);
    let door = fx.door();
    let cookie = Call::local().with("cookie", &format!("gobby_session={COOKIE_TOKEN}"));
    assert_eq!(
        door.send(&cookie.clone().with("origin", "http://localhost:5173"))
            .0,
        refused(403, NO_ORIGIN),
        "from the development origin"
    );
    for (label, call) in [
        ("no origin header", cookie.clone()),
        ("this origin", cookie.with("origin", LOOPBACK_ORIGIN)),
    ] {
        assert_eq!(door.send(&call).0, refused(401, NO_PRINCIPAL), "{label}");
    }
}

/// With no hub database, break-glass answers `require_hub_database`'s 503 when its machine is
/// looked up (`src/gobby/servers/routes/browser_sign_in.py:94`,
/// `src/gobby/servers/routes/_database.py:20-26`). A managed bearer answers 401: its liveness
/// read fails first, and a failed one is not live (`src/gobby/servers/auth_service.py:694-721`).
#[cfg(unix)]
#[test]
fn no_hub_database() {
    let door = Door::without_hub();
    assert_eq!(
        door.send(&Call::break_glass()).0,
        plain_answer(503, NO_DATABASE_BODY),
        "break-glass"
    );
    for (label, call) in [("a run", Call::run()), ("a session", Call::session())] {
        assert_eq!(door.send(&call).0, refused(401, NO_PRINCIPAL), "{label}");
    }
}

/// The route catches no error of the machine lookup, so Python's global handler answers it
/// (`src/gobby/servers/exception_handlers.py:107-145`): 503 for a hub that cannot be reached,
/// 500 for anything else. A managed caller's failed lookup does not fall through to the
/// break-glass beside it. Its liveness and session reference reads are caught instead, and leave
/// no capability (`src/gobby/servers/auth_service.py:694-728`).
#[cfg(unix)]
#[test]
fn machine_lookup_failures_take_the_global_answers() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    // Nothing listens on port 9, so no connection can be made.
    let unreachable = Door::new(
        Some("postgresql://gobby_test:gobby_test@127.0.0.1:9/gobby_test"),
        LOCAL_MACHINE,
    );
    assert_eq!(
        unreachable.send(&Call::break_glass()).0,
        plain_answer(503, HUB_UNAVAILABLE_BODY),
        "break-glass, no hub answers"
    );
    assert_eq!(
        unreachable.send(&Call::run()).0,
        refused(401, NO_PRINCIPAL),
        "a run, no hub answers"
    );

    let door = fx.door();
    // `UUID(...)` refuses the id before any statement (`src/gobby/storage/machines.py:255-262`).
    let malformed = Call::managed(
        &run_token(RUN, "not-a-uuid"),
        &[("x-gobby-agent-run-id", RUN)],
    );
    assert_eq!(
        door.send(&malformed.with_break_glass()).0,
        plain_answer(500, INTERNAL_ERROR_BODY),
        "a malformed machine id beside break-glass"
    );
    fx.execute("ALTER TABLE machines RENAME TO machines_moved");
    for (label, call) in [
        ("break-glass", Call::break_glass()),
        ("a run", Call::run()),
        ("a run beside break-glass", Call::run().with_break_glass()),
    ] {
        assert_eq!(
            door.send(&call).0,
            plain_answer(500, INTERNAL_ERROR_BODY),
            "{label}, no machines table"
        );
    }
    fx.execute("ALTER TABLE machines_moved RENAME TO machines");

    fx.execute("ALTER TABLE sessions RENAME TO sessions_moved");
    let by_number = Call::run()
        .without("x-gobby-session-id")
        .with("x-gobby-session-id", "#1");
    assert_eq!(
        door.send(&by_number).0,
        refused(401, NO_PRINCIPAL),
        "a session reference, no sessions table"
    );
    fx.execute("ALTER TABLE agent_runs RENAME TO agent_runs_moved");
    assert_eq!(
        door.send(&Call::run()).0,
        refused(401, NO_PRINCIPAL),
        "a run, no runs table"
    );
    assert_eq!(
        door.principal("a run beside break-glass", &Call::run().with_break_glass()),
        operator_local(),
        "a failed liveness read falls through"
    );
}

/// The route runs ordinary hub operations, and the hub bounds a statement only under an active
/// operation deadline (`src/gobby/storage/hub/postgres_pool.py:405-425`), which it does not
/// open. So each read that waits for a lock waits as long as the lock is held, then signs in.
#[cfg(unix)]
#[test]
fn statements_wait_for_locks_without_a_bound() {
    const SESSIONS: &str = "LOCK TABLE sessions IN ACCESS EXCLUSIVE MODE";
    const AGENT_RUNS: &str = "LOCK TABLE agent_runs IN ACCESS EXCLUSIVE MODE";
    const MACHINES: &str = "LOCK TABLE machines IN ACCESS EXCLUSIVE MODE";
    let Some(fx) = Fixture::open() else {
        return;
    };
    let door = fx.door();
    let by_number = Call::run()
        .without("x-gobby-session-id")
        .with("x-gobby-session-id", "#1");
    let cases = [
        ("a session's liveness", Call::session(), SESSIONS),
        ("a run's liveness", Call::run(), AGENT_RUNS),
        ("a session reference", by_number, SESSIONS),
        ("a managed caller's machine", Call::run(), MACHINES),
        ("this machine", Call::break_glass(), MACHINES),
    ];
    for (label, call, _) in &cases {
        let Answer(outcome) = door.send(call);
        assert_eq!(outcome.status, 200, "{label}, no lock held: {outcome:?}");
    }
    for (label, call, lock) in &cases {
        let Answer(outcome) = door.on(waiting_an_hour(
            fx.run.url(),
            lock,
            send(&door.sign_in, call),
        ));
        assert_eq!(outcome.status, 200, "{label}, {lock}: {outcome:?}");
    }
}

/// Collects formatted log output.
#[derive(Clone, Default)]
pub(super) struct Logs(Arc<Mutex<Vec<u8>>>);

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
    /// Collect what this thread logs, from `INFO` up, while the guard lives.
    pub(super) fn capture() -> (Self, tracing::subscriber::DefaultGuard) {
        let logs = Self::default();
        let writer = logs.clone();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .with_writer(move || writer.clone())
            .finish();
        (logs, tracing::subscriber::set_default(subscriber))
    }

    /// Everything logged since the last call.
    pub(super) fn take(&self) -> String {
        let bytes = std::mem::take(&mut *self.0.lock().expect("logs"));
        String::from_utf8(bytes).expect("UTF-8 logs")
    }
}

/// Each minted link logs one audit line in Python's text, naming the verified principal and no
/// token, token hash or credential, and a refused request logs none
/// (`src/gobby/servers/routes/browser_sign_in.py:102-113`, `:161`).
#[test]
fn audit_line_names_the_principal_and_no_secret() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let (logs, _subscriber) = Logs::capture();

    let door = fx.door();
    for (label, call, principal) in [
        (
            "the stamp",
            Call::stamped(),
            format!(
                "user_id={STAMP_USER} source=operator session_id=None run_id=None \
                 key_id={STAMP_KEY}"
            ),
        ),
        #[cfg(unix)]
        (
            "a run",
            Call::run(),
            format!(
                "user_id={MANAGED_USER} source=managed session_id={SESSION} run_id={RUN} \
                 key_id=None"
            ),
        ),
        #[cfg(unix)]
        (
            "break-glass",
            Call::break_glass(),
            format!(
                "user_id={LOCAL_USER} source=operator-local session_id=None run_id=None \
                 key_id=None"
            ),
        ),
    ] {
        let token = door.send(&call).token(label, LOOPBACK_ORIGIN);
        let logged = logs.take();
        let audit: Vec<&str> = logged
            .lines()
            .filter(|line| line.contains("browser_sign_in"))
            .collect();
        assert_eq!(
            audit,
            [format!(
                " INFO gobby_daemon::auth_family::sign_in: browser_sign_in_minted {principal} \
                 auth_session_id=None"
            )],
            "{label}"
        );
        let hash = sha256_hex(&token);
        let mut secrets = vec![token.as_str(), &hash, BREAK_GLASS];
        if let Some(authorization) = call.headers.get(AUTHORIZATION) {
            let bearer = authorization.to_str().expect("an ASCII bearer");
            secrets.extend(bearer.rsplit('.').next());
        }
        for secret in secrets {
            assert!(!logged.contains(secret), "{label} logged a secret");
        }
    }

    for (label, call, refusal) in [
        (
            "no origin",
            Call::stamped().with("origin", "null"),
            refused(403, NO_ORIGIN),
        ),
        ("no principal", Call::local(), refused(401, NO_PRINCIPAL)),
    ] {
        assert_eq!(door.send(&call).0, refusal, "{label}");
        assert!(
            !logs.take().contains("browser_sign_in_minted"),
            "{label} logged an audit line"
        );
    }
}

/// The principal of break-glass on this daemon's machine.
fn operator_local() -> Principal {
    Principal {
        user_id: LOCAL_USER.to_owned(),
        source: PrincipalSource::OperatorLocal,
        session_id: None,
        run_id: None,
        key_id: None,
    }
}

/// Issue a managed execution's principal under a fresh id, so its login role never collides with
/// a leftover. The guard revokes it.
pub(super) fn issue_execution(fx: &mut Fixture) -> (String, PrincipalGuard) {
    let execution_id = uuid::Uuid::new_v4().to_string();
    let password = format!("gobby-sign-in-test-{}", uuid::Uuid::new_v4().simple());
    fx.client
        .query_one(
            "SELECT role_name FROM gobby_agent_auth.issue_tool_principal( \
                 $1::text::uuid, $2::text::uuid, $3::text::uuid, \
                 clock_timestamp() + INTERVAL '10 minutes', $4)",
            &[&execution_id, &SESSION, &MANAGED_MACHINE, &password],
        )
        .expect("issue the managed execution's principal");
    let guard = PrincipalGuard {
        client: connect_readwrite_without_grant(fx.run.url()).expect("a cleanup connection"),
        execution_id: execution_id.clone(),
    };
    (execution_id, guard)
}

/// The caller of a live managed execution.
pub(super) fn execution_call(execution: &str) -> Call {
    Call::managed(
        &owned_token(
            &SIGNING_KEY,
            "tool_chat",
            None,
            Some(execution),
            MANAGED_MACHINE,
        ),
        &[("x-gobby-managed-execution-id", execution)],
    )
}
