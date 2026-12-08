//! The `auth_sessions` store against Python's `AuthStore` (`src/gobby/storage/auth.py`).
//!
//! Each test runs on its own migrated run database on the isolated test hub. Rows the
//! tests plant are stored as Python stores them: the sha256 hex of the token in
//! `token_hash`, never the token.

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use crate::fixture_database::ready_database;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::auth_family::sessions::{AuthSessions, REMEMBER_ME_TTL, SESSION_TTL};
use gobby_test_support::database::RunDatabase;
use sha2::{Digest, Sha256};
use tokio::runtime::Runtime;

const USER: &str = "52000000-0000-4000-8000-000000000001";
const OTHER_USER: &str = "52000000-0000-4000-8000-000000000002";
const LIVE_TOKEN: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7e8f90";
const EXPIRED_TOKEN: &str = "0f1e2d3c4b5a69788796a5b4c3d2e1f00f1e2d3c4b5a69788796a5b4c3d2e1f0";
const OTHER_TOKEN: &str = "99887766554433221100ffeeddccbbaa99887766554433221100ffeeddccbbaa";

fn sha256_hex(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A run database with two users, a sync client for planting and reading rows, and the
/// store under test on a pool of its own. Fields drop in order, the database last.
struct Fixture {
    store: AuthSessions,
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
        for (user, email) in [
            (USER, "sessions@example.test"),
            (OTHER_USER, "other@example.test"),
        ] {
            client
                .execute(
                    "INSERT INTO users (id, email, name, password_hash) \
                     VALUES ($1::text::uuid, $2, 'Fixture', 'fixture')",
                    &[&user, &email],
                )
                .expect("insert a user");
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a tokio runtime");
        let pool = runtime.block_on(async {
            Pool::build(
                run.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-auth-sessions-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .expect("a run database pool")
        });
        Some(Self {
            store: AuthSessions::new(Arc::new(pool)),
            client,
            runtime,
            run,
        })
    }

    fn on<T>(&self, future: impl Future<Output = T>) -> T {
        self.runtime.block_on(future)
    }

    /// Plant a row for `token` owned by `user` that expires `offset` from now.
    fn plant(&mut self, user: &str, token: &str, offset: &str) {
        self.client
            .execute(
                "INSERT INTO auth_sessions (id, user_id, token_hash, expires_at) \
                 VALUES (gen_random_uuid(), $1::text::uuid, $2, now() + $3::text::interval)",
                &[&user, &sha256_hex(token), &offset],
            )
            .expect("plant a session row");
    }

    fn rows_for(&mut self, token: &str) -> i64 {
        self.client
            .query_one(
                "SELECT count(*) FROM auth_sessions WHERE token_hash = $1",
                &[&sha256_hex(token)],
            )
            .expect("count rows")
            .get(0)
    }

    fn total_rows(&mut self) -> i64 {
        self.client
            .query_one("SELECT count(*) FROM auth_sessions", &[])
            .expect("count rows")
            .get(0)
    }
}

/// `create_session` (`src/gobby/storage/auth.py:28-53`): a 64-character hex token from 32
/// random bytes, a uuid4 id, the token's sha256 hex as `token_hash`, the user id read by
/// `uuid.UUID(user_id.strip())`, and an expiry 12 hours out, or 30 days with remember-me
/// (`:14-15`). A user id that is not a UUID inserts nothing.
#[test]
fn insert_hashes_token_and_sets_ttl() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    assert_eq!(SESSION_TTL, Duration::from_secs(12 * 3600));
    assert_eq!(REMEMBER_ME_TTL, Duration::from_secs(30 * 24 * 3600));

    for (user_id, remember_me, ttl) in [
        (USER.to_owned(), false, SESSION_TTL),
        (format!(" {} ", USER.to_uppercase()), true, REMEMBER_ME_TTL),
        (
            "{52000000000040008000000000000001}".to_owned(),
            false,
            SESSION_TTL,
        ),
    ] {
        let session = fx
            .on(fx.store.create(&user_id, remember_me))
            .expect("create a session");
        assert_eq!(session.token.len(), 64, "{user_id:?}");
        assert!(
            session
                .token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "lowercase hex token {:?}",
            session.token
        );
        assert_eq!(
            fx.rows_for(&session.token),
            1,
            "the row is keyed by the token's hash"
        );
        let row = fx
            .client
            .query_one(
                "SELECT id::text, user_id::text, remember_me, \
                        EXTRACT(EPOCH FROM expires_at)::float8, \
                        EXTRACT(EPOCH FROM expires_at - clock_timestamp())::float8, \
                        (SELECT count(*) FROM auth_sessions WHERE token_hash = $2) \
                 FROM auth_sessions WHERE token_hash = $1",
                &[&sha256_hex(&session.token), &session.token],
            )
            .expect("read the row");
        let id: String = row.get(0);
        let stored_user: String = row.get(1);
        let stored_remember: bool = row.get(2);
        let stored_expiry: f64 = row.get(3);
        let remaining: f64 = row.get(4);
        let plain: i64 = row.get(5);
        assert_eq!(
            uuid::Uuid::parse_str(&id)
                .expect("a uuid id")
                .get_version_num(),
            4,
            "uuid4 id"
        );
        assert_eq!(stored_user, USER, "{user_id:?} is stored normalized");
        assert_eq!(stored_remember, remember_me);
        assert_eq!(plain, 0, "the plaintext token is never stored");
        let ttl = ttl.as_secs_f64();
        assert!(
            remaining <= ttl && remaining > ttl - 60.0,
            "expires {remaining} s out, want {ttl}"
        );
        let returned = session
            .expires_at
            .duration_since(UNIX_EPOCH)
            .expect("after the epoch")
            .as_secs_f64();
        assert!(
            (returned - stored_expiry).abs() < 0.001,
            "returned expiry {returned} is the stored {stored_expiry}"
        );
    }

    let first = fx.on(fx.store.create(USER, false)).expect("create");
    let second = fx.on(fx.store.create(USER, false)).expect("create");
    assert_ne!(first.token, second.token, "tokens are random");

    let before = fx.total_rows();
    assert!(fx.on(fx.store.create("not-a-uuid", false)).is_err());
    assert_eq!(fx.total_rows(), before, "a bad user id inserts nothing");
}

/// `_cleanup_expired` (`src/gobby/storage/auth.py:93-96`) runs after each insert
/// (`:49-50`): every row past its expiry goes, whoever owns it, and live rows stay.
#[test]
fn insert_cleans_expired_only() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant(USER, EXPIRED_TOKEN, "-1 second");
    fx.plant(OTHER_USER, OTHER_TOKEN, "-1 day");
    fx.plant(USER, LIVE_TOKEN, "1 hour");

    let session = fx.on(fx.store.create(OTHER_USER, false)).expect("create");

    assert_eq!(fx.rows_for(EXPIRED_TOKEN), 0);
    assert_eq!(fx.rows_for(OTHER_TOKEN), 0);
    assert_eq!(fx.rows_for(LIVE_TOKEN), 1);
    assert_eq!(fx.rows_for(&session.token), 1);
    assert_eq!(fx.total_rows(), 2);
}

/// `validate_session` (`src/gobby/storage/auth.py:55-72`): an empty token is false, a
/// live row is true and stays, an expired row is false and is deleted, and an unknown
/// token is false.
#[test]
fn validate_deletes_expired() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant(USER, LIVE_TOKEN, "1 hour");
    fx.plant(USER, EXPIRED_TOKEN, "-1 second");

    assert!(fx.on(fx.store.validate(LIVE_TOKEN)).expect("validate"));
    assert_eq!(fx.rows_for(LIVE_TOKEN), 1);

    assert!(!fx.on(fx.store.validate(EXPIRED_TOKEN)).expect("validate"));
    assert_eq!(fx.rows_for(EXPIRED_TOKEN), 0, "the expired row is deleted");

    assert!(!fx.on(fx.store.validate(OTHER_TOKEN)).expect("validate"));
    assert!(!fx.on(fx.store.validate("")).expect("validate"));
    assert_eq!(fx.total_rows(), 1);
}

/// `session_user_id` (`src/gobby/storage/auth.py:74-84`): the user of a live row, and
/// `None` for an expired, unknown or empty token, deleting nothing.
#[test]
fn session_user_id_is_read_only() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant(USER, LIVE_TOKEN, "1 hour");
    fx.plant(OTHER_USER, EXPIRED_TOKEN, "-1 second");

    assert_eq!(
        fx.on(fx.store.session_user_id(LIVE_TOKEN)).expect("read"),
        Some(USER.to_owned())
    );
    assert_eq!(
        fx.on(fx.store.session_user_id(EXPIRED_TOKEN))
            .expect("read"),
        None
    );
    assert_eq!(fx.rows_for(EXPIRED_TOKEN), 1, "the expired row is kept");
    assert_eq!(
        fx.on(fx.store.session_user_id(OTHER_TOKEN)).expect("read"),
        None
    );
    assert_eq!(fx.on(fx.store.session_user_id("")).expect("read"), None);
    assert_eq!(fx.total_rows(), 2);
}

/// `delete_session` (`src/gobby/storage/auth.py:86-91`): the row the token's hash names
/// goes whatever its expiry, the answer says whether one went, and other rows stay.
#[test]
fn delete_by_hash() {
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    fx.plant(USER, LIVE_TOKEN, "1 hour");
    fx.plant(USER, EXPIRED_TOKEN, "-1 second");
    fx.plant(OTHER_USER, OTHER_TOKEN, "1 hour");

    assert!(fx.on(fx.store.delete(LIVE_TOKEN)).expect("delete"));
    assert_eq!(fx.rows_for(LIVE_TOKEN), 0);
    assert!(
        !fx.on(fx.store.delete(LIVE_TOKEN)).expect("delete"),
        "already gone"
    );

    assert!(fx.on(fx.store.delete(EXPIRED_TOKEN)).expect("delete"));
    assert_eq!(fx.rows_for(EXPIRED_TOKEN), 0);

    assert!(!fx.on(fx.store.delete("unknown-token")).expect("delete"));
    assert_eq!(fx.rows_for(OTHER_TOKEN), 1, "another user's row stays");
    assert_eq!(fx.total_rows(), 1);
}

/// Run `statement` while `lock` is held by another connection of the database at `url`, let
/// an hour pass on the statement's clock once it waits for that lock, then release the lock and
/// answer what `statement` gave.
///
/// The clock is tokio's paused one. It stands still while a blocking task runs, so the pool's
/// acquisition is not cut short before the statement is sent. It runs again before the lock is
/// released, so neither is an acquisition that follows the wait.
pub(super) async fn waiting_an_hour<T>(
    url: &str,
    lock: &'static str,
    statement: impl Future<Output = T>,
) -> T {
    tokio::time::pause();
    let mut statement = std::pin::pin!(statement);
    let url = url.to_owned();
    let (locked, wait_for_lock) = tokio::sync::oneshot::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (blocked, wait_for_block) = tokio::sync::oneshot::channel();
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
                "no statement waits for the lock"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        blocked.send(()).expect("the test waits for the block");
        released.recv().expect("the test releases the lock");
        transaction.commit().expect("release the lock");
    });
    wait_for_lock.await.expect("the lock is held");
    tokio::select! {
        biased;
        _ = &mut statement => panic!("the statement did not wait for {lock}"),
        waiting = wait_for_block => waiting.expect("the statement waits"),
    }
    tokio::time::advance(Duration::from_secs(3600)).await;
    assert!(
        futures_util::poll!(&mut statement).is_pending(),
        "the statement was given up while {lock} was held"
    );
    tokio::time::resume();
    release.send(()).expect("the holder waits for its release");
    let answer = statement.await;
    holder.await.expect("the lock holder");
    answer
}

/// `AuthStore` runs ordinary hub operations (`src/gobby/storage/auth.py:42-96`), and the hub
/// bounds a statement only under an active operation deadline
/// (`src/gobby/storage/hub/postgres_pool.py:405-425`,
/// `src/gobby/storage/hub/transaction_deadline.py:119-145`). No auth route opens one
/// (`src/gobby/servers/routes/auth.py:137-198`, `src/gobby/servers/routes/api_keys.py:67-118`),
/// so a statement that waits for a lock waits as long as the lock is held, then answers.
#[test]
fn statements_wait_for_locks_without_a_bound() {
    const TABLE: &str = "LOCK TABLE auth_sessions IN ACCESS EXCLUSIVE MODE";
    const EXPIRED_ROWS: &str = "SELECT id FROM auth_sessions WHERE expires_at < now() FOR UPDATE";
    let Some(mut fx) = Fixture::open() else {
        return;
    };
    let url = fx.run.url().to_owned();
    fx.plant(USER, LIVE_TOKEN, "1 hour");

    assert!(
        fx.on(waiting_an_hour(&url, TABLE, fx.store.validate(LIVE_TOKEN)))
            .expect("a waiting validate answers")
    );
    assert_eq!(
        fx.on(waiting_an_hour(
            &url,
            TABLE,
            fx.store.session_user_id(LIVE_TOKEN)
        ))
        .expect("a waiting read answers"),
        Some(USER.to_owned())
    );
    let inserted = fx
        .on(waiting_an_hour(&url, TABLE, fx.store.create(USER, false)))
        .expect("a waiting insert answers");
    assert_eq!(fx.rows_for(&inserted.token), 1);

    fx.plant(OTHER_USER, EXPIRED_TOKEN, "-1 second");
    let cleaned = fx
        .on(waiting_an_hour(
            &url,
            EXPIRED_ROWS,
            fx.store.create(USER, false),
        ))
        .expect("a waiting cleanup answers");
    assert_eq!(fx.rows_for(&cleaned.token), 1);
    assert_eq!(fx.rows_for(EXPIRED_TOKEN), 0, "the cleanup ran");

    assert!(
        fx.on(waiting_an_hour(&url, TABLE, fx.store.delete(LIVE_TOKEN)))
            .expect("a waiting delete answers")
    );
    assert_eq!(fx.rows_for(LIVE_TOKEN), 0);
}
