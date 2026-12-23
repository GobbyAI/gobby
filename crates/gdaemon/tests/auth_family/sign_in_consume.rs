//! `GET /api/auth/sign-in` against Python's `consume`
//! (`src/gobby/servers/routes/browser_sign_in.py:167-245`).
//!
//! A link is removed before anything else is decided, and only by a request on the exact origin
//! it was minted on (`:182-187`). A managed caller's link is then verified again from the headers
//! it kept, as the mint request they came from (`:194-216`), and gives a session of the browser
//! registry with no row (`:218-221`). An operator's link is not verified again, and gives an
//! `auth_sessions` row of 3,600 seconds (`:222-233`). Both answer a 303 to `/` with the same
//! cookie attributes (`:234-243`).
//!
//! The query forms, the 303's headers and the cookie line were read from the real Python route.
//! The harness is the mint tests' own: links are minted through the native mint, on a clock that
//! moves only when a test advances it.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use axum::http::header::AUTHORIZATION;
use gobby_core::admission::AgentClaims;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::auth_family::sign_in::SignIn;
use gobby_daemon::front_door::admission::browser::{
    ACTIVE_LIMIT, BROWSER_COOKIE_PREFIX, BrowserSession, BrowserTestingRegistry,
};
use gobby_daemon::front_door::auth::KeyIdentity;
use serde_json::{Value, json};

use super::sessions::waiting_an_hour;
use super::sign_in_mint::{
    COOKIE_TOKEN, COOKIE_USER, Call, Door, EXPIRED_COOKIE_TOKEN, Fixture, HUB_UNAVAILABLE_BODY,
    INTERNAL_ERROR_BODY, LINK_TTL, LOCAL_MACHINE, LOCAL_USER, LOOPBACK_ORIGIN, Logs,
    MANAGED_MACHINE, MANAGED_USER, NO_DATABASE_BODY, NO_ORIGIN, OTHER_PROJECT, Outcome, PROJECT,
    RUN, SESSION, STAMP_KEY, execution_call, issue_execution, outcome, plain_answer, refused,
    run_token, runtime, sha256_hex,
};

pub(super) const INVALID_LINK: &str = "Invalid or expired sign-in link";
const NOT_AUTHORIZED: &str = "Minting run is no longer authorized";
const RUN_EXPIRED: &str = "Run expired";

/// `_SESSION_SECONDS` (`src/gobby/servers/routes/browser_sign_in.py:35`).
const SESSION_TTL: Duration = Duration::from_secs(3600);
/// What the browser registry's clock reads, in Unix seconds.
const REGISTRY_NOW: f64 = 1_000.0;

/// A registered machine that no session or run is on, so that a test can remove it.
const SPARE_MACHINE: &str = "58100000-0000-4000-8000-000000000003";

/// The sign-in routes of `door` beside a browser registry on a clock that stands still.
struct Exchange {
    door: Door,
    registry: BrowserTestingRegistry,
}

impl Exchange {
    fn new(door: Door) -> Self {
        Self {
            door,
            registry: BrowserTestingRegistry::with_clock(Arc::new(|| REGISTRY_NOW)),
        }
    }

    /// Fill the registry, so that one more session would evict the one answered here.
    fn fill_registry(&self) -> String {
        let claims = AgentClaims {
            kind: "agent_run".to_owned(),
            session_id: SESSION.to_owned(),
            project_id: PROJECT.to_owned(),
            machine_id: MANAGED_MACHINE.to_owned(),
            agent_run_id: Some(RUN.to_owned()),
            managed_execution_id: None,
            iat: 0,
            exp: 0,
        };
        let oldest = self.registry.mint(COOKIE_USER, &claims);
        for _ in 1..ACTIVE_LIMIT {
            self.registry.mint(COOKIE_USER, &claims);
        }
        assert!(self.registry.get(&oldest).is_some(), "the registry is full");
        oldest
    }

    /// Mint a link on [`LOOPBACK_ORIGIN`] and answer its token.
    fn mint(&self, call: &Call) -> String {
        self.mint_on(call, LOOPBACK_ORIGIN)
    }

    fn mint_on(&self, call: &Call, origin: &str) -> String {
        self.door.send(call).token("a minted link", origin)
    }

    /// Whether a link is stored under the token's hash.
    fn pending(&self, token: &str) -> bool {
        self.door.links.get(&sha256_hex(token)).is_some()
    }

    async fn answer(&self, call: &Call, query: Option<&str>) -> Outcome {
        outcome(
            self.door
                .sign_in
                .consume(call.request(), query, &self.registry)
                .await,
        )
        .await
    }

    fn query(&self, call: &Call, query: Option<&str>) -> Outcome {
        self.door.on(self.answer(call, query))
    }

    /// Open the link of `token` with the request `call`.
    fn consume(&self, call: &Call, token: &str) -> Outcome {
        self.query(call, Some(&query_of(token)))
    }

    /// Open the link of `token` as a browser does, with no credential, and answer its cookie.
    fn signed_in(&self, label: &str, token: &str) -> String {
        session_token(label, &self.consume(&Call::local(), token), false)
    }
}

fn query_of(token: &str) -> String {
    format!("token={token}")
}

/// The session token of a successful exchange, once the whole answer is the 303 Python renders
/// around it.
pub(super) fn session_token(label: &str, answer: &Outcome, secure: bool) -> String {
    assert_eq!(answer.status, 303, "{label}: {answer:?}");
    let token = answer
        .headers
        .iter()
        .find(|(name, _)| name == "set-cookie")
        .and_then(|(_, line)| line.strip_prefix("gobby_session=")?.split(';').next())
        .unwrap_or_else(|| panic!("{label}: no session cookie: {answer:?}"))
        .to_owned();
    let secure = if secure { "; Secure" } else { "" };
    let cookie =
        format!("gobby_session={token}; HttpOnly; Max-Age=3600; Path=/; SameSite=strict{secure}");
    assert_eq!(
        *answer,
        Outcome {
            status: 303,
            headers: [
                ("cache-control", "no-store"),
                ("location", "/"),
                ("referrer-policy", "no-referrer"),
                ("set-cookie", &cookie),
            ]
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .to_vec(),
            body: String::new(),
        },
        "{label}"
    );
    token
}

/// An operator whose stamped key belongs to a user with a row.
fn operator() -> Call {
    let mut call = Call::stamped();
    call.stamp = Some(KeyIdentity {
        user_id: LOCAL_USER.to_owned(),
        machine_id: LOCAL_MACHINE.to_owned(),
        key_id: STAMP_KEY.to_owned(),
    });
    call
}

/// A live run's caller whose capability names [`SPARE_MACHINE`].
fn run_on_spare_machine() -> Call {
    Call::managed(
        &run_token(RUN, SPARE_MACHINE),
        &[("x-gobby-agent-run-id", RUN)],
    )
}

/// The request of a browser that also presents break-glass and a stamped key, neither of which
/// may stand in for the link's own caller.
fn with_operator_credentials() -> Call {
    operator().with_break_glass()
}

/// Run `statement` while another connection of the database at `url` holds `lock`. Once it waits
/// for that lock, run `meanwhile` with a connection of its own, then release the lock and answer
/// both results.
async fn while_waiting<T, R: Send + 'static>(
    url: &str,
    lock: &'static str,
    statement: impl Future<Output = T>,
    meanwhile: impl FnOnce(&mut postgres::Client) -> R + Send + 'static,
) -> (T, R) {
    let url = url.to_owned();
    let (locked, wait_for_lock) = tokio::sync::oneshot::channel();
    let holder = tokio::task::spawn_blocking(move || {
        let mut holder = connect_readwrite_without_grant(&url).expect("connect the lock holder");
        let mut watcher = connect_readwrite_without_grant(&url).expect("connect the watcher");
        let mut transaction = holder.transaction().expect("begin");
        transaction.batch_execute(lock).expect("take the lock");
        locked.send(()).expect("the test waits for the lock");
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while watcher
            .query_one(
                "SELECT count(*) FROM pg_stat_activity \
                 WHERE datname = current_database() AND wait_event_type = 'Lock'",
                &[],
            )
            .expect("read waiting statements")
            .get::<_, i64>(0)
            == 0
        {
            assert!(
                std::time::Instant::now() < deadline,
                "no statement waits for {lock}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        let result = meanwhile(&mut watcher);
        transaction.commit().expect("release the lock");
        result
    });
    wait_for_lock.await.expect("the lock is held");
    let answer = statement.await;
    (answer, holder.await.expect("the lock holder"))
}

const MACHINES_LOCK: &str = "LOCK TABLE machines IN ACCESS EXCLUSIVE MODE";
const AUTH_SESSIONS_LOCK: &str = "LOCK TABLE auth_sessions IN ACCESS EXCLUSIVE MODE";

/// A request that is not from a loopback peer on a loopback origin is refused before its token is
/// read, and the link it names stays live
/// (`src/gobby/servers/routes/browser_sign_in.py:169-173`,
/// `tests/servers/routes/test_browser_sign_in.py:88-107`).
#[test]
fn no_origin_403_link_kept() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let exchange = Exchange::new(fx.door());
    let token = exchange.mint(&operator());
    for (label, call) in [
        ("a foreign host", Call::local().host(Some(b"example.com"))),
        (
            "a host that starts as loopback",
            Call::local().host(Some(b"127.0.0.1.example.com")),
        ),
        ("a LAN host", Call::local().host(Some(b"192.168.1.2"))),
        ("a LAN peer", Call::local().with_peer(Some("192.168.1.2"))),
        ("no peer", Call::local().with_peer(None)),
        (
            "a loopback alias as Origin",
            Call::local().with("origin", "http://localhost:60887"),
        ),
        ("an opaque Origin", Call::local().with("origin", "null")),
        (
            "a relayed peer",
            Call::local().with("x-forwarded-for", "203.0.113.9"),
        ),
        (
            "an empty X-Forwarded-For",
            Call::local().with("x-forwarded-for", ""),
        ),
    ] {
        assert_eq!(
            exchange.consume(&call, &token),
            refused(403, NO_ORIGIN),
            "{label}"
        );
        assert_eq!(
            exchange.query(&call, None),
            refused(403, NO_ORIGIN),
            "{label}, no token"
        );
        assert!(exchange.pending(&token), "{label} kept the link");
    }
    let same_origin = Call::local()
        .with("origin", LOOPBACK_ORIGIN)
        .with("x-forwarded-for", "127.0.0.1");
    session_token(
        "the link's own origin",
        &exchange.consume(&same_origin, &token),
        false,
    );
}

/// The query must hold exactly one `token`, blank ones counted, whose value is a link's token
/// once decoded as Starlette's `QueryParams` decodes it; anything else is the generic 401 and
/// leaves the live link in place (`src/gobby/servers/routes/browser_sign_in.py:174-193`).
#[test]
fn token_count_and_length_401() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let exchange = Exchange::new(fx.door());
    let token = exchange.mint(&operator());
    let short = &token[..31];
    let long = format!("{token}{token}{token}");
    let mut queries: Vec<Option<String>> = vec![None];
    queries.extend(
        [
            String::new(),
            "token".to_owned(),
            "token=".to_owned(),
            format!("token={short}"),
            format!("token={long}"),
            format!("token={token}x"),
            format!("token=%20{token}"),
            format!("token={token}%"),
            format!("token={token};a=1"),
            format!("token={token}&token="),
            format!("token=&token={token}"),
            format!("token={token}&token"),
            format!("token={token}&token={token}"),
            format!("Token={token}"),
            format!("x=token={token}"),
        ]
        .map(Some),
    );
    for query in queries {
        assert_eq!(
            exchange.query(&Call::local(), query.as_deref()),
            refused(401, INVALID_LINK),
            "{query:?}"
        );
        assert!(exchange.pending(&token), "{query:?} kept the link");
    }

    let escaped =
        |token: &str| -> String { token.bytes().map(|byte| format!("%{byte:02x}")).collect() };
    for form in [
        |token: &str, _: &str| format!("token={token}&a=1"),
        |token: &str, _: &str| format!("a&token={token}"),
        |token: &str, _: &str| format!("&&token={token}&"),
        |token: &str, _: &str| format!("tok%65n={token}"),
        |_: &str, escaped: &str| format!("token={escaped}"),
    ] {
        let token = exchange.mint(&operator());
        let query = form(&token, &escaped(&token));
        session_token(&query, &exchange.query(&Call::local(), Some(&query)), false);
        assert!(!exchange.pending(&token), "{query} burned the link");
    }
}

/// A loopback request on any origin but the link's own, alias, port, letter case and scheme
/// included, gets the generic 401 and does not burn the link, which its own origin still opens
/// (`src/gobby/servers/routes/browser_sign_in.py:182-193`).
#[test]
fn origin_mismatch_keeps_live_link() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let exchange = Exchange::new(fx.door());
    let on = |host: &'static str| Call::local().host(Some(host.as_bytes()));
    let operator_token = exchange.mint(&operator());
    #[cfg(unix)]
    let managed_token = exchange.mint(&Call::run());
    for (label, call) in [
        ("localhost", on("localhost:60887")),
        ("IPv6 loopback", on("[::1]:60887")),
        ("another port", on("127.0.0.1:60888")),
        ("no port", on("127.0.0.1")),
        ("https", Call::local().over_tls()),
    ] {
        for token in [
            &operator_token,
            #[cfg(unix)]
            &managed_token,
        ] {
            assert_eq!(
                exchange.consume(&call, token),
                refused(401, INVALID_LINK),
                "{label}"
            );
            assert!(exchange.pending(token), "{label} kept the link");
        }
    }
    exchange.signed_in("the operator's link on its origin", &operator_token);
    #[cfg(unix)]
    exchange.signed_in("the managed link on its origin", &managed_token);

    let mixed_case = operator().host(Some(b"LocalHost:60887"));
    let token = exchange.mint_on(&mixed_case, "http://LocalHost:60887");
    assert_eq!(
        exchange.consume(&on("localhost:60887"), &token),
        refused(401, INVALID_LINK),
        "another letter case"
    );
    assert!(
        exchange.pending(&token),
        "another letter case kept the link"
    );
    session_token(
        "the link's letter case",
        &exchange.consume(&on("LocalHost:60887"), &token),
        false,
    );
}

/// A link opens until one tick before its 120 seconds and not at them
/// (`src/gobby/servers/routes/browser_sign_in.py:160`, `:188`). An expired link is burned by the
/// request that names it (`:184-185`).
#[test]
fn expired_401() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let exchange = Exchange::new(fx.door());
    let in_time = exchange.mint(&operator());
    let late = exchange.mint(&operator());
    #[cfg(unix)]
    let late_managed = exchange.mint(&Call::run());
    exchange
        .door
        .clock
        .advance(LINK_TTL - Duration::from_nanos(1));
    exchange.signed_in("one tick before the deadline", &in_time);
    exchange.door.clock.advance(Duration::from_nanos(1));
    for (label, token) in [
        ("an operator's", &late),
        #[cfg(unix)]
        ("a managed", &late_managed),
    ] {
        assert_eq!(
            exchange.consume(&Call::local(), token),
            refused(401, INVALID_LINK),
            "{label} link at its deadline"
        );
        assert!(!exchange.pending(token), "{label} expired link is burned");
    }
}

/// A consume drops every expired link, as a mint does: a managed caller's bearer does not stay in
/// memory until the next mint. A live link is kept. Python sweeps only on mint
/// (`src/gobby/servers/routes/browser_sign_in.py:154-155`), which no answer shows.
#[cfg(unix)]
#[test]
fn consume_drops_the_other_expired_links() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let exchange = Exchange::new(fx.door());
    let stale = exchange.mint(&Call::run());
    exchange.door.clock.advance(Duration::from_secs(1));
    let opened = exchange.mint(&operator());
    let live = exchange.mint(&Call::run());
    exchange
        .door
        .clock
        .advance(LINK_TTL - Duration::from_secs(1));
    assert!(exchange.pending(&stale), "the stale link is still held");
    exchange.signed_in("a live link", &opened);
    assert!(!exchange.pending(&stale), "the stale link is dropped");
    assert!(exchange.pending(&live), "the other live link is kept");
}

/// A link opens once: a second request on the same origin gets the generic 401, and so does one
/// that arrives while the first is still at the database
/// (`src/gobby/servers/routes/browser_sign_in.py:182-193`).
#[test]
fn same_origin_replay_401() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let exchange = Exchange::new(fx.door());
    for (label, call) in [
        ("an operator's", operator()),
        #[cfg(unix)]
        ("a managed", Call::run()),
    ] {
        let token = exchange.mint(&call);
        exchange.signed_in(label, &token);
        assert!(!exchange.pending(&token), "{label} link is burned");
        assert_eq!(
            exchange.consume(&Call::local(), &token),
            refused(401, INVALID_LINK),
            "{label} link again"
        );
    }
    assert_eq!(fx.cookies().len(), 1, "one row, the operator's");

    let token = exchange.mint(&operator());
    let query = query_of(&token);
    let browser = Call::local();
    let (first, second) = exchange.door.on(async {
        tokio::join!(
            exchange.answer(&browser, Some(&query)),
            exchange.answer(&browser, Some(&query))
        )
    });
    session_token("the first of two at once", &first, false);
    assert_eq!(
        second,
        refused(401, INVALID_LINK),
        "the second of two at once"
    );
    assert_eq!(fx.cookies().len(), 2, "one more row");
}

/// The headers a managed link kept must still give the principal it was minted for
/// (`src/gobby/servers/routes/browser_sign_in.py:194-211`). A machine given to another user gives
/// another one, and a kept header that no longer binds the capability gives none: verification
/// read the first of a repeated header and the link kept the last (`:139-143`). The link is burned
/// either way.
#[cfg(unix)]
#[test]
fn managed_principal_changed_401() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let exchange = Exchange::new(fx.door());
    let give_to = |fx: &mut Fixture, user: &str| {
        fx.execute(&format!(
            "UPDATE machines SET owner_user_id = '{user}' WHERE id = '{MANAGED_MACHINE}'"
        ));
    };
    let token = exchange.mint(&Call::run());
    give_to(&mut fx, COOKIE_USER);
    assert_eq!(
        exchange.consume(&Call::local(), &token),
        refused(401, NOT_AUTHORIZED),
        "another owner"
    );
    give_to(&mut fx, MANAGED_USER);
    assert_eq!(
        exchange.consume(&Call::local(), &token),
        refused(401, INVALID_LINK),
        "the first owner again, the link burned"
    );

    let repeated = Call::run().with("x-gobby-project-id", OTHER_PROJECT);
    let token = exchange.mint(&repeated);
    assert_eq!(
        exchange.consume(&Call::local(), &token),
        refused(401, NOT_AUTHORIZED),
        "a kept project that does not bind"
    );
    assert!(!exchange.pending(&token), "its link is burned");

    let token = exchange.mint(&Call::run());
    exchange.signed_in("the same owner throughout", &token);
}

/// A capability that died after its link was minted has no principal, so the principal check
/// answers (`src/gobby/servers/routes/browser_sign_in.py:206-211`,
/// `tests/servers/routes/test_browser_sign_in.py:196-217`). One that dies between that check and
/// the second read of its claims is `Run expired` (`:212-216`).
#[cfg(unix)]
#[test]
fn managed_run_expired_401() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let (execution, _guard) = issue_execution(&mut fx);
    let exchange = Exchange::new(fx.door());
    let token = exchange.mint(&Call::run());
    exchange.signed_in("a run live throughout", &token);

    let token = exchange.mint(&Call::run());
    let browser = Call::local();
    let query = query_of(&token);
    // The machine's owner is read after the run's first liveness check and before its second.
    let (answer, ()) = exchange.door.on(while_waiting(
        fx.run.url(),
        MACHINES_LOCK,
        exchange.answer(&browser, Some(&query)),
        |client| {
            client
                .batch_execute(&format!(
                    "UPDATE agent_runs SET status = 'success' WHERE id = '{RUN}'"
                ))
                .expect("end the run");
        },
    ));
    assert_eq!(
        answer,
        refused(401, RUN_EXPIRED),
        "a run that ended between the two checks"
    );
    assert!(!exchange.pending(&token), "its link is burned");

    fx.execute(&format!(
        "UPDATE agent_runs SET status = 'running' WHERE id = '{RUN}'"
    ));
    for (label, call, end) in [
        (
            "an ended run",
            Call::run(),
            format!("UPDATE agent_runs SET status = 'success' WHERE id = '{RUN}'"),
        ),
        (
            "a revoked execution",
            execution_call(&execution),
            format!("SELECT gobby_agent_auth.revoke_principal('{execution}'::uuid, 1)"),
        ),
        (
            "an ended session",
            Call::session(),
            format!("UPDATE sessions SET status = 'expired' WHERE id = '{SESSION}'"),
        ),
    ] {
        let token = exchange.mint(&call);
        fx.execute(&end);
        assert_eq!(
            exchange.consume(&Call::local(), &token),
            refused(401, NOT_AUTHORIZED),
            "{label}"
        );
        assert!(!exchange.pending(&token), "{label}'s link is burned");
    }
}

/// A managed link whose machine has no owner any more gives no principal
/// (`src/gobby/servers/routes/browser_sign_in.py:81-90`, `:206-211`), and nothing the consuming
/// request presents stands in for it: the replay has the kept headers alone (`:196-205`), and they
/// hold neither break-glass nor a stamp.
#[cfg(unix)]
#[test]
fn machine_ownership_lost_401() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let exchange = Exchange::new(fx.door());
    for (label, browser) in [
        ("a browser alone", Call::local()),
        (
            "a browser with an operator's credentials",
            with_operator_credentials(),
        ),
    ] {
        fx.execute(&format!(
            "INSERT INTO machines (id, owner_user_id) VALUES ('{SPARE_MACHINE}', '{MANAGED_USER}')"
        ));
        let opened = exchange.mint(&run_on_spare_machine());
        exchange.signed_in("the machine still registered", &opened);
        let token = exchange.mint(&run_on_spare_machine());
        fx.execute(&format!(
            "DELETE FROM machines WHERE id = '{SPARE_MACHINE}'"
        ));
        assert_eq!(
            exchange.consume(&browser, &token),
            refused(401, NOT_AUTHORIZED),
            "{label}"
        );
        assert!(!exchange.pending(&token), "{label} burned the link");
    }
    assert!(fx.cookies().is_empty(), "no row was written");
}

/// One session row: its id, its user, whether it was remembered and its expiry.
fn session_row(fx: &mut Fixture, token: &str) -> (String, String, bool, SystemTime) {
    let row = fx
        .client
        .query_one(
            "SELECT id::text, user_id::text, remember_me, expires_at FROM auth_sessions \
             WHERE token_hash = $1",
            &[&sha256_hex(token)],
        )
        .expect("the session's row");
    (row.get(0), row.get(1), row.get(2), row.get(3))
}

/// An operator's link gives an ordinary session of 3,600 seconds for the user it was minted for,
/// stored by its token's hash, and the store's cleanup of expired rows runs
/// (`src/gobby/servers/routes/browser_sign_in.py:222-228`, `src/gobby/storage/auth.py:30-53`).
/// Nothing is verified again: a machine that changed owner and a managed caller's own credentials
/// beside the link change nothing (`:194`). The browser registry is not used.
#[test]
fn operator_row_3600_and_select() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let exchange = Exchange::new(fx.door());
    let oldest = exchange.fill_registry();
    let (logs, _subscriber) = Logs::capture();
    let rows = [
        ("the stamp", operator(), Call::local()),
        #[cfg(unix)]
        ("break-glass", Call::break_glass(), Call::local()),
        #[cfg(unix)]
        (
            "the stamp, opened beside a managed bearer",
            operator(),
            Call::run(),
        ),
    ];
    let row_count = rows.len();
    for (label, minter, browser) in rows {
        fx.execute(&format!(
            "UPDATE machines SET owner_user_id = '{LOCAL_USER}' WHERE id = '{LOCAL_MACHINE}'"
        ));
        fx.plant_cookie(EXPIRED_COOKIE_TOKEN, -3600.0);
        let link = exchange.mint(&minter);
        fx.execute(&format!(
            "UPDATE machines SET owner_user_id = '{COOKIE_USER}' WHERE id = '{LOCAL_MACHINE}'"
        ));
        logs.take();
        let before = SystemTime::now();
        let token = session_token(label, &exchange.consume(&browser, &link), false);
        let after = SystemTime::now();
        assert!(
            token.len() == 64
                && token
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
            "{label}: 32 random bytes in hex"
        );
        let (id, user, remember_me, expires_at) = session_row(&mut fx, &token);
        assert_eq!((user.as_str(), remember_me), (LOCAL_USER, false), "{label}");
        // The column keeps microseconds.
        let earliest = before + SESSION_TTL - Duration::from_micros(1);
        assert!(
            (earliest..=after + SESSION_TTL).contains(&expires_at),
            "{label}: the row expires 3,600 seconds on"
        );
        assert!(
            logs.take().contains(&format!("auth_session_id={id}")),
            "{label}: the audit line names the row"
        );
        let expired = sha256_hex(EXPIRED_COOKIE_TOKEN);
        assert!(
            !fx.cookies().contains(&expired),
            "{label}: the expired row is cleaned up"
        );
    }
    assert_eq!(fx.cookies().len(), row_count, "one row for each link");
    assert!(
        exchange.registry.get(&oldest).is_some(),
        "the registry is untouched"
    );
}

/// A managed link is verified again as the mint request it came from, whose route a capability
/// may call where it may not call this one (`src/gobby/servers/routes/browser_sign_in.py:194-216`),
/// and gives a registry session confined to the capability's claims
/// (`:218-221`, `src/gobby/servers/browser_sessions.py:35-59`). No `auth_sessions` row is written
/// and none is cleaned up, even when the browser presents an operator's credentials.
#[cfg(unix)]
#[test]
fn managed_registry_mint_no_row() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let (execution, _guard) = issue_execution(&mut fx);
    fx.plant_cookie(EXPIRED_COOKIE_TOKEN, -3600.0);
    let planted = fx.cookies();
    let exchange = Exchange::new(fx.door());
    for (label, minter, browser, kind, run, managed) in [
        (
            "an agent run",
            Call::run(),
            Call::local(),
            "agent_run",
            Some(RUN),
            None,
        ),
        (
            "an agent run, opened with an operator's credentials",
            Call::run(),
            with_operator_credentials(),
            "agent_run",
            Some(RUN),
            None,
        ),
        (
            "a session",
            Call::session(),
            Call::local(),
            "session",
            None,
            None,
        ),
        (
            "a managed execution",
            execution_call(&execution),
            Call::local(),
            "tool_chat",
            None,
            Some(execution.as_str()),
        ),
    ] {
        let link = exchange.mint(&minter);
        let token = session_token(label, &exchange.consume(&browser, &link), false);
        assert!(
            token.starts_with(BROWSER_COOKIE_PREFIX),
            "{label}: a browser registry token"
        );
        let session = exchange
            .registry
            .get(&token)
            .unwrap_or_else(|| panic!("{label}: the registry holds the session"));
        let (iat, exp) = (session.claims.iat, session.claims.exp);
        assert_eq!(exp - iat, 3600, "{label}: the capability's own times");
        assert_eq!(
            session,
            BrowserSession {
                user_id: MANAGED_USER.to_owned(),
                claims: AgentClaims {
                    kind: kind.to_owned(),
                    session_id: SESSION.to_owned(),
                    project_id: PROJECT.to_owned(),
                    machine_id: MANAGED_MACHINE.to_owned(),
                    agent_run_id: run.map(str::to_owned),
                    managed_execution_id: managed.map(str::to_owned),
                    iat,
                    exp,
                },
                expires_at: REGISTRY_NOW + SESSION_TTL.as_secs_f64(),
            },
            "{label}"
        );
        assert_eq!(fx.cookies(), planted, "{label}: no session row was touched");
    }
}

/// Both kinds of session are answered with one envelope, whose cookie is `Secure` on an https
/// origin alone (`src/gobby/servers/routes/browser_sign_in.py:234-243`).
#[test]
fn cookie_envelope_http_and_https() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let exchange = Exchange::new(fx.door());
    for (label, minter, managed) in [
        ("an operator", operator(), false),
        #[cfg(unix)]
        ("a run", Call::run(), true),
    ] {
        let token = exchange.mint(&minter);
        let over_http = session_token(
            &format!("{label} over http"),
            &exchange.consume(&Call::local(), &token),
            false,
        );
        let token = exchange.mint_on(&minter.over_tls(), "https://127.0.0.1:60887");
        let over_https = session_token(
            &format!("{label} over https"),
            &exchange.consume(&Call::local().over_tls(), &token),
            true,
        );
        assert_eq!(
            [over_http, over_https].map(|token| token.starts_with(BROWSER_COOKIE_PREFIX)),
            [managed; 2],
            "{label}: the kind of session in each envelope"
        );
    }
}

/// No refusal writes or deletes a session row, starts a registry session or sets a cookie
/// (`src/gobby/servers/routes/browser_sign_in.py:169-216`). An expired row would be deleted by any
/// session created, and a full registry evicts its oldest session for a new one, which the two
/// exchanges at the end show.
#[test]
fn refusals_write_nothing_set_no_cookie() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant_cookie(COOKIE_TOKEN, 3600.0);
    fx.plant_cookie(EXPIRED_COOKIE_TOKEN, -3600.0);
    let planted = fx.cookies();
    assert_eq!(planted.len(), 2, "both rows are planted");
    let exchange = Exchange::new(fx.door());
    let oldest = exchange.fill_registry();
    let check = |fx: &mut Fixture, label: &str, answer: Outcome, expected: Outcome| {
        // The expected answer is the whole one, so it has no `Set-Cookie`.
        assert_eq!(answer, expected, "{label}");
        assert_eq!(fx.cookies(), planted, "{label}: no session row was touched");
        assert!(
            exchange.registry.get(&oldest).is_some(),
            "{label}: no registry session was started"
        );
    };

    let browser = Call::local().with("cookie", &format!("gobby_session={EXPIRED_COOKIE_TOKEN}"));
    for (label, minter) in [
        ("an operator's link", operator()),
        #[cfg(unix)]
        ("a run's", Call::run()),
    ] {
        let token = exchange.mint(&minter);
        let foreign = browser.clone().with("origin", "http://foreign.example");
        check(
            &mut fx,
            &format!("{label}, no origin"),
            exchange.consume(&foreign, &token),
            refused(403, NO_ORIGIN),
        );
        check(
            &mut fx,
            &format!("{label}, two tokens"),
            exchange.query(&browser, Some(&format!("token={token}&token={token}"))),
            refused(401, INVALID_LINK),
        );
        check(
            &mut fx,
            &format!("{label}, a short token"),
            exchange.query(&browser, Some("token=short")),
            refused(401, INVALID_LINK),
        );
        check(
            &mut fx,
            &format!("{label}, an unknown token"),
            exchange.consume(&browser, &"A".repeat(43)),
            refused(401, INVALID_LINK),
        );
        let alias = browser.clone().host(Some(b"localhost:60887"));
        check(
            &mut fx,
            &format!("{label}, another origin"),
            exchange.consume(&alias, &token),
            refused(401, INVALID_LINK),
        );
        exchange.door.clock.advance(LINK_TTL);
        for when in ["expired", "expired and burned"] {
            check(
                &mut fx,
                &format!("{label}, {when}"),
                exchange.consume(&browser, &token),
                refused(401, INVALID_LINK),
            );
        }
    }
    #[cfg(unix)]
    {
        let token = exchange.mint(&Call::run());
        fx.execute(&format!(
            "UPDATE agent_runs SET status = 'success' WHERE id = '{RUN}'"
        ));
        check(
            &mut fx,
            "an ended run",
            exchange.consume(&browser, &token),
            refused(401, NOT_AUTHORIZED),
        );

        let managed = exchange.mint(&Call::session());
        exchange.signed_in("a live session", &managed);
        assert!(
            exchange.registry.get(&oldest).is_none(),
            "a registry session evicts the oldest"
        );
        assert_eq!(fx.cookies(), planted, "a registry session has no row");
    }
    let token = exchange.mint(&operator());
    let session = exchange.signed_in("an operator", &token);
    let mut rows = vec![sha256_hex(COOKIE_TOKEN), sha256_hex(&session)];
    rows.sort();
    assert_eq!(
        fx.cookies(),
        rows,
        "a created session cleans the expired row up"
    );
}

/// What another thread got from the shared links while a consume waited at the database: the
/// status of a mint, and the answer of a second consume of the same link.
type Meanwhile = Result<(u16, Outcome), std::sync::mpsc::RecvTimeoutError>;

/// The links' lock covers map operations alone
/// (`src/gobby/servers/routes/browser_sign_in.py:153-160`, `:182-187`): while a consume waits for
/// its database statement, another thread mints, and is refused the link already taken.
#[test]
fn lock_not_held_across_db() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let exchange = Exchange::new(fx.door());
    for (label, minter, lock) in [
        ("an operator's insert", operator(), AUTH_SESSIONS_LOCK),
        #[cfg(unix)]
        ("a managed caller's machine", Call::run(), MACHINES_LOCK),
    ] {
        let unlocked = exchange.mint(&minter);
        exchange.signed_in(&format!("{label}, no lock held"), &unlocked);

        let token = exchange.mint(&minter);
        let links = Arc::clone(&exchange.door.links);
        let query = query_of(&token);
        let taken = query.clone();
        let meanwhile = move |_: &mut postgres::Client| -> Meanwhile {
            let (report, reported) = std::sync::mpsc::channel();
            // Its own thread, so that a lock held across the wait fails the test and does not
            // hang it.
            std::thread::spawn(move || {
                let sign_in = SignIn::new(None, links, PathBuf::new(), String::new());
                let registry = BrowserTestingRegistry::new();
                let answers = runtime().block_on(async {
                    let minted = sign_in.mint(Call::stamped().request()).await;
                    let again = sign_in
                        .consume(Call::local().request(), Some(&taken), &registry)
                        .await;
                    (minted.status().as_u16(), outcome(again).await)
                });
                let _ = report.send(answers);
            });
            reported.recv_timeout(Duration::from_secs(10))
        };
        let browser = Call::local();
        let (answer, meanwhile) = exchange.door.on(while_waiting(
            fx.run.url(),
            lock,
            exchange.answer(&browser, Some(&query)),
            meanwhile,
        ));
        assert_eq!(
            meanwhile,
            Ok((200, refused(401, INVALID_LINK))),
            "{label}: the links are free while it waits"
        );
        session_token(label, &answer, false);
    }
}

/// The route runs ordinary hub operations, and the hub bounds a statement only under an active
/// operation deadline (`src/gobby/storage/hub/postgres_pool.py:405-425`), which it does not open.
/// So each statement that waits for a lock waits as long as the lock is held, then the link opens.
#[test]
fn statements_wait_for_locks_without_a_bound() {
    #[cfg(unix)]
    const AGENT_RUNS: &str = "LOCK TABLE agent_runs IN ACCESS EXCLUSIVE MODE";
    const EXPIRED_ROWS: &str = "SELECT id FROM auth_sessions WHERE expires_at < now() FOR UPDATE";
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let exchange = Exchange::new(fx.door());
    for (label, minter, lock, has_row) in [
        ("an operator's insert", operator(), AUTH_SESSIONS_LOCK, true),
        (
            "the cleanup of expired rows",
            operator(),
            EXPIRED_ROWS,
            true,
        ),
        #[cfg(unix)]
        ("a run's liveness", Call::run(), AGENT_RUNS, false),
        #[cfg(unix)]
        (
            "a managed caller's machine",
            Call::run(),
            MACHINES_LOCK,
            false,
        ),
    ] {
        let unlocked = exchange.mint(&minter);
        exchange.signed_in(&format!("{label}, no lock held"), &unlocked);
        fx.plant_cookie(EXPIRED_COOKIE_TOKEN, -3600.0);
        let query = query_of(&exchange.mint(&minter));
        let browser = Call::local();
        let answer = exchange.door.on(waiting_an_hour(
            fx.run.url(),
            lock,
            exchange.answer(&browser, Some(&query)),
        ));
        let session = session_token(label, &answer, false);
        assert_eq!(
            fx.cookies().contains(&sha256_hex(&session)),
            has_row,
            "{label}: an operator's session alone has a row"
        );
        let expired = sha256_hex(EXPIRED_COOKIE_TOKEN);
        fx.execute(&format!(
            "DELETE FROM auth_sessions WHERE token_hash = '{expired}'"
        ));
    }
}

/// The route catches no database error. With no hub an operator's link answers
/// `require_hub_database`'s 503 (`src/gobby/servers/routes/browser_sign_in.py:223`,
/// `src/gobby/servers/routes/_database.py:20-26`). Python's global handler answers the rest
/// (`src/gobby/servers/exception_handlers.py:107-145`): 503 for a hub that cannot be reached, 500
/// for anything else. The link was burned first (`:184-185`), and no cookie is set.
#[test]
fn database_failures_take_the_global_answers_and_burn_the_link() {
    let no_hub = Exchange::new(Door::without_hub());
    let token = no_hub.mint(&operator());
    assert_eq!(
        no_hub.consume(&Call::local(), &token),
        plain_answer(503, NO_DATABASE_BODY),
        "no hub database"
    );
    assert!(!no_hub.pending(&token), "no hub database: burned");

    let Some(mut fx) = Fixture::open() else {
        return;
    };
    // Nothing listens on port 9, so no connection can be made.
    let unreachable = Exchange::new(Door::new(
        Some("postgresql://gobby_test:gobby_test@127.0.0.1:9/gobby_test"),
        LOCAL_MACHINE,
    ));
    let token = unreachable.mint(&operator());
    assert_eq!(
        unreachable.consume(&Call::local(), &token),
        plain_answer(503, HUB_UNAVAILABLE_BODY),
        "no hub answers"
    );
    assert!(!unreachable.pending(&token), "no hub answers: burned");

    let exchange = Exchange::new(fx.door());
    let failed = |exchange: &Exchange, label: &str, token: &str| {
        assert_eq!(
            exchange.consume(&Call::local(), token),
            plain_answer(500, INTERNAL_ERROR_BODY),
            "{label}"
        );
        assert!(!exchange.pending(token), "{label}: burned");
    };
    let token = exchange.mint(&Call::stamped());
    failed(&exchange, "a user with no row", &token);
    let token = exchange.mint(&operator());
    fx.execute("ALTER TABLE auth_sessions RENAME TO auth_sessions_moved");
    failed(&exchange, "no auth_sessions table", &token);
    fx.execute("ALTER TABLE auth_sessions_moved RENAME TO auth_sessions");
    #[cfg(unix)]
    {
        let token = exchange.mint(&Call::run());
        fx.execute("ALTER TABLE machines RENAME TO machines_moved");
        failed(&exchange, "no machines table", &token);
        fx.execute("ALTER TABLE machines_moved RENAME TO machines");
    }
    assert!(fx.cookies().is_empty(), "no row was written");
}

/// Each opened link logs one audit line in Python's text: the principal it was minted for and the
/// session row's id, or `None` for a registry session, with no link or session token, no hash of
/// one and no credential. A refusal logs none
/// (`src/gobby/servers/routes/browser_sign_in.py:102-113`, `:244`).
#[test]
fn audit_line_names_the_principal_and_no_secret() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let exchange = Exchange::new(fx.door());
    let (logs, _subscriber) = Logs::capture();
    for (label, minter, principal, has_row) in [
        (
            "the stamp",
            operator(),
            format!(
                "user_id={LOCAL_USER} source=operator session_id=None run_id=None \
                 key_id={STAMP_KEY}"
            ),
            true,
        ),
        #[cfg(unix)]
        (
            "break-glass",
            Call::break_glass(),
            format!(
                "user_id={LOCAL_USER} source=operator-local session_id=None run_id=None \
                 key_id=None"
            ),
            true,
        ),
        #[cfg(unix)]
        (
            "a run",
            Call::run(),
            format!(
                "user_id={MANAGED_USER} source=managed session_id={SESSION} run_id={RUN} \
                 key_id=None"
            ),
            false,
        ),
    ] {
        let link = exchange.mint(&minter);
        logs.take();
        let session = exchange.signed_in(label, &link);
        let logged = logs.take();
        let row = if has_row {
            session_row(&mut fx, &session).0
        } else {
            "None".to_owned()
        };
        let audit: Vec<&str> = logged
            .lines()
            .filter(|line| line.contains("browser_sign_in"))
            .collect();
        assert_eq!(
            audit,
            [format!(
                " INFO gobby_daemon::auth_family::sign_in: browser_sign_in_consumed {principal} \
                 auth_session_id={row}"
            )],
            "{label}"
        );
        let (link_hash, session_hash) = (sha256_hex(&link), sha256_hex(&session));
        let mut secrets = vec![link.as_str(), &link_hash, &session, &session_hash];
        let request = minter.request();
        if let Some(authorization) = request.headers.get(AUTHORIZATION) {
            let bearer = authorization.to_str().expect("an ASCII bearer");
            secrets.extend(bearer.rsplit('.').next());
        }
        for secret in secrets {
            assert!(!logged.contains(secret), "{label} logged a secret");
        }
        assert_eq!(
            exchange.consume(&Call::local(), &link),
            refused(401, INVALID_LINK),
            "{label}, again"
        );
        assert!(
            !logs.take().contains("browser_sign_in"),
            "{label}, again, logged an audit line"
        );
    }
}

/// A recorded case: its token placeholder, its request headers and its whole answer.
fn recorded(name: &str) -> (String, Vec<(String, String)>, Value) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/contracts/v3")
        .join(format!("{name}.json"));
    let text = std::fs::read_to_string(path).expect("read a recorded case");
    let case: Value = serde_json::from_str(&text).expect("a JSON case");
    assert_eq!(case["ledger_key"], "HTTP GET /api/auth/sign-in", "{name}");
    let request = &case["request"];
    let headers = request["headers"]
        .as_object()
        .expect("recorded headers")
        .iter()
        .map(|(name, value)| {
            let value = value.as_str().expect("a recorded header is text");
            (name.clone(), value.to_owned())
        })
        .collect();
    let token = request["query"]["token"].as_str().expect("a token");
    (token.to_owned(), headers, case["response"].clone())
}

/// `answer` in the recordings' form: the cookie apart, its value redacted, and the body's length
/// among the headers.
fn in_recorded_form(answer: &Outcome) -> Value {
    let mut headers: serde_json::Map<String, Value> = answer
        .headers
        .iter()
        .map(|(name, value)| (name.clone(), json!(value)))
        .collect();
    headers.insert(
        "content-length".to_owned(),
        json!(answer.body.len().to_string()),
    );
    let cookie = headers.remove("set-cookie");
    let mut recorded = json!({
        "status": answer.status,
        "headers": headers,
        "body": serde_json::from_str::<Value>(&answer.body).unwrap_or(Value::Null),
    });
    if let Some(line) = cookie.as_ref().and_then(Value::as_str) {
        let mut parts = line.split("; ");
        let name = parts.next().and_then(|pair| pair.split('=').next());
        recorded["session_cookie"] = json!({
            "name": name,
            "value": "@redacted:session_cookie@",
            "attributes": parts.collect::<Vec<_>>(),
        });
    }
    recorded
}

/// The four recorded requests (`tests/contracts/v3/auth_sign_in_*.json`) get their recorded
/// answers: an exchange, the same link again, a short token and a foreign origin.
#[test]
fn recorded_sign_in_cases() {
    let Some(fx) = Fixture::open() else {
        return;
    };
    let exchange = Exchange::new(fx.door());
    let link = exchange.mint(&operator());
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for name in [
        "auth_sign_in_link_exchange",
        "auth_sign_in_consumed_link",
        "auth_sign_in_short_token",
        "auth_sign_in_foreign_origin",
    ] {
        let (token, headers, response) = recorded(name);
        let token = match token.as_str() {
            "@sign_in_token@" | "@consumed_sign_in_token@" => &link,
            _ => &token,
        };
        let call = headers.iter().fold(Call::local(), |call, (name, value)| {
            call.with(&name.to_lowercase(), value)
        });
        observed.push((name, in_recorded_form(&exchange.consume(&call, token))));
        expected.push((name, response));
    }
    assert_eq!(observed, expected);
}
