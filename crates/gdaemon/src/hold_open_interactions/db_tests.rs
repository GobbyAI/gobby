//! Hub rows for the pending interaction store, against `pending_interactions` as baseline.sql
//! declares it, in a throwaway schema of the isolated test hub.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_test_support::hub_guard::database_url_for_tests;
use serde_json::{Value, json};
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

use super::tests::{Op, RecordingTurns};
use super::{Held, NewInteraction, PendingContext, PendingInteractionStore};

pub(super) const SESSION: Uuid = Uuid::from_u128(0x1111_1111_1111_4111_8111_1111_1111_1111);
pub(super) const OTHER_SESSION: Uuid = Uuid::from_u128(0x3333_3333_3333_4333_8333_3333_3333_3333);

/// The project of [`SESSION`] and [`OTHER_SESSION`].
pub(super) const PROJECT: Uuid = Uuid::from_u128(0x1000_0000_0000_4000_8000_0000_0000_0001);

/// baseline.sql `pending_interactions` with both of its indexes.
const TABLE: &str = "CREATE TABLE pending_interactions ( \
    id uuid NOT NULL PRIMARY KEY, session_id uuid NOT NULL, kind text NOT NULL, \
    provider text NOT NULL, tool_name text, payload_json jsonb NOT NULL, \
    status text DEFAULT 'pending'::text NOT NULL, decision text, response_json jsonb, \
    timeout_seconds integer DEFAULT 300 NOT NULL, \
    created_at timestamp with time zone DEFAULT now() NOT NULL, \
    resolved_at timestamp with time zone); \
    CREATE UNIQUE INDEX idx_pending_interactions_active ON pending_interactions \
    USING btree (session_id, kind) WHERE (status = 'pending'::text); \
    CREATE INDEX idx_pending_interactions_session ON pending_interactions \
    USING btree (session_id, status);";

pub(super) struct Fixture {
    pub(super) admin: Client,
    pub(super) pool: Arc<Pool>,
    pub(super) store: Arc<PendingInteractionStore>,
    /// The turn reducer the store writes through.
    pub(super) turns: Arc<RecordingTurns>,
    schema: String,
    database_url: String,
    admin_pid: i32,
}

impl Fixture {
    /// The isolated test hub. An unset or refused `DATABASE_URL` fails the row; no row skips.
    pub(super) async fn new() -> Result<Self> {
        let database_url = database_url_for_tests()?;
        Self::on_database(database_url).await
    }

    async fn on_database(database_url: String) -> Result<Self> {
        let config: tokio_postgres::Config = database_url.parse()?;
        anyhow::ensure!(
            config
                .get_dbname()
                .is_some_and(|name| name.ends_with("_test")
                    || name.starts_with(gobby_test_support::hub_guard::HARNESS_DATABASE_PREFIX)),
            "pending interaction tests require an isolated test database"
        );
        let (admin, connection) = config.connect(NoTls).await?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        let admin_pid = admin
            .query_one("SELECT pg_backend_pid()", &[])
            .await?
            .try_get(0)?;
        let schema = format!("gobby_test_pending_{}", Uuid::new_v4().simple());
        admin
            .batch_execute(&format!(
                "CREATE SCHEMA {schema}; SET search_path TO {schema}; {TABLE} \
                 CREATE TABLE sessions (id uuid PRIMARY KEY, project_id uuid NOT NULL); \
                 INSERT INTO sessions VALUES ('{SESSION}', '{PROJECT}'), \
                 ('{OTHER_SESSION}', '{PROJECT}'); \
                 GRANT SELECT ON sessions TO gobby_daemon_runtime; \
                 GRANT USAGE ON SCHEMA {schema} TO gobby_daemon_runtime; \
                 GRANT SELECT, INSERT, UPDATE, DELETE ON pending_interactions \
                 TO gobby_daemon_runtime;"
            ))
            .await?;
        let separator = if database_url.contains('?') { '&' } else { '?' };
        let scoped = format!("{database_url}{separator}options=-csearch_path%3D{schema}");
        let pool = Arc::new(Pool::build(
            &scoped,
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-pending-interactions-test".to_owned(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let turns = RecordingTurns::new();
        Ok(Self {
            admin,
            store: PendingInteractionStore::new(Arc::clone(&pool), turns.clone()),
            turns,
            pool,
            schema,
            database_url,
            admin_pid,
        })
    }

    /// `(status, decision, response_json, resolved_at IS NOT NULL)` of one row.
    pub(super) async fn row(
        &self,
        id: Uuid,
    ) -> Result<(String, Option<String>, Option<Value>, bool)> {
        let row = self
            .admin
            .query_one(
                "SELECT status, decision, response_json, resolved_at IS NOT NULL \
                 FROM pending_interactions WHERE id = $1",
                &[&id],
            )
            .await?;
        Ok((
            row.try_get(0)?,
            row.try_get(1)?,
            row.try_get(2)?,
            row.try_get(3)?,
        ))
    }

    /// Creates an interaction and keeps its waiter for a later wait by id.
    pub(super) async fn create(
        &self,
        session_id: Uuid,
        kind: &str,
        timeout_seconds: u32,
    ) -> Result<Uuid> {
        Ok(self
            .create_held(session_id, kind, timeout_seconds)
            .await?
            .detach())
    }

    /// Creates an interaction from provider `claude` and hands back its guard.
    pub(super) async fn create_held(
        &self,
        session_id: Uuid,
        kind: &str,
        timeout_seconds: u32,
    ) -> Result<Held> {
        let payload = json!({"tool_name": "Bash", "arguments": {"command": "ls"}});
        self.store
            .create(NewInteraction {
                session_id,
                kind,
                provider: "claude",
                tool_name: (kind == "tool").then_some("Bash"),
                payload: &payload,
                timeout_seconds,
            })
            .await
    }
}

/// A waiter already parked on `id`: on the current-thread test runtime the yield runs the
/// spawned task up to its first pending await.
pub(super) async fn spawn_waiter(
    store: &Arc<PendingInteractionStore>,
    id: Uuid,
) -> tokio::task::JoinHandle<Value> {
    let store = Arc::clone(store);
    let waiter = tokio::spawn(async move { store.wait(id).await });
    tokio::task::yield_now().await;
    waiter
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let url = self.database_url.clone();
        let schema = self.schema.clone();
        let pid = self.admin_pid;
        let _ = std::thread::spawn(move || {
            if let Ok(mut client) = gobby_core::postgres::connect_readwrite_without_grant(&url) {
                let _ = client.execute("SELECT pg_terminate_backend($1)", &[&pid]);
                let _ = client.batch_execute(&format!("DROP SCHEMA {schema} CASCADE"));
            }
        })
        .join();
    }
}

/// Row 6, Python pending_interactions.py:83-155: the row is stored with Python's columns, and
/// a second create of the same session and kind expires the first (`timeout`) and wakes it.
#[tokio::test]
async fn serial_db_create_supersedes_the_same_kind() -> Result<()> {
    let db = Fixture::new().await?;
    let first = db.create(SESSION, "tool", 300).await?;
    let stored = db
        .admin
        .query_one(
            "SELECT session_id, kind, provider, tool_name, payload_json, status, \
             timeout_seconds FROM pending_interactions WHERE id = $1",
            &[&first],
        )
        .await?;
    assert_eq!(stored.try_get::<_, Uuid>(0)?, SESSION);
    assert_eq!(stored.try_get::<_, String>(1)?, "tool");
    assert_eq!(stored.try_get::<_, String>(2)?, "claude");
    assert_eq!(
        stored.try_get::<_, Option<String>>(3)?.as_deref(),
        Some("Bash")
    );
    assert_eq!(
        stored.try_get::<_, Value>(4)?,
        json!({"tool_name": "Bash", "arguments": {"command": "ls"}})
    );
    assert_eq!(stored.try_get::<_, String>(5)?, "pending");
    assert_eq!(stored.try_get::<_, i32>(6)?, 300);

    let second = db.create(SESSION, "tool", 300).await?;
    assert_ne!(first, second);
    assert_eq!(
        db.row(first).await?,
        ("expired".into(), Some("timeout".into()), None, true)
    );
    assert_eq!(db.row(second).await?, ("pending".into(), None, None, false));
    assert_eq!(db.store.wait(first).await, json!({"decision": "timeout"}));
    Ok(())
}

/// Row 6, Python :334-341: only this session's pending rows count, of every kind.
#[tokio::test]
async fn serial_db_count_pending_counts_only_the_sessions_pending_rows() -> Result<()> {
    let db = Fixture::new().await?;
    let tool = db.create(SESSION, "tool", 300).await?;
    db.create(SESSION, "ask_user", 300).await?;
    db.create(OTHER_SESSION, "tool", 300).await?;
    assert_eq!(db.store.count_pending(SESSION).await?, 2);
    assert!(db.store.resolve(tool, "approve", None).await?);
    assert_eq!(db.store.count_pending(SESSION).await?, 1);
    assert_eq!(db.store.count_pending(Uuid::new_v4()).await?, 0);
    Ok(())
}

/// Row 7, Python :170-228: resolve updates once, stores the response and wakes the waiter with
/// `{"decision", "response"}`; a second resolve answers false and changes nothing.
#[tokio::test]
async fn serial_db_resolve_updates_once_and_wakes_the_waiter() -> Result<()> {
    let db = Fixture::new().await?;
    let id = db.create(SESSION, "ask_user", 300).await?;
    let store = Arc::clone(&db.store);
    let waiter = tokio::spawn(async move { store.wait(id).await });
    let response = json!({"answers": {"q": "yes"}});
    assert!(
        db.store
            .resolve(id, "answer", Some(response.clone()))
            .await?
    );
    assert_eq!(
        waiter.await?,
        json!({"decision": "answer", "response": {"answers": {"q": "yes"}}})
    );
    assert_eq!(
        db.row(id).await?,
        (
            "resolved".into(),
            Some("answer".into()),
            Some(response),
            true
        )
    );
    assert!(!db.store.resolve(id, "deny", None).await?);
    assert_eq!(db.row(id).await?.1.as_deref(), Some("answer"));
    Ok(())
}

/// Row 7, Python :204-208: an empty response is stored as NULL and still reaches the waiter.
#[tokio::test]
async fn serial_db_resolve_stores_an_empty_response_as_null() -> Result<()> {
    let db = Fixture::new().await?;
    let id = db.create(SESSION, "tool", 300).await?;
    assert!(db.store.resolve(id, "approve", Some(json!({}))).await?);
    assert_eq!(
        db.row(id).await?,
        ("resolved".into(), Some("approve".into()), None, true)
    );
    assert_eq!(
        db.store.wait(id).await,
        json!({"decision": "approve", "response": {}})
    );
    Ok(())
}

/// Row 7, Python :237-253, :178-181: expire wakes the waiter with timeout, a resolve after it
/// answers false, and an interaction with no waiter is denied as unknown.
#[tokio::test]
async fn serial_db_expire_wakes_with_timeout_and_unknown_is_denied() -> Result<()> {
    let db = Fixture::new().await?;
    let id = db.create(SESSION, "tool", 300).await?;
    db.store.expire(id).await?;
    assert_eq!(db.store.wait(id).await, json!({"decision": "timeout"}));
    assert_eq!(
        db.row(id).await?,
        ("expired".into(), Some("timeout".into()), None, true)
    );
    assert!(!db.store.resolve(id, "approve", None).await?);
    assert_eq!(
        db.store.wait(id).await,
        json!({"decision": "deny", "reason": "unknown_interaction"})
    );
    assert_eq!(
        db.store.wait(Uuid::new_v4()).await,
        json!({"decision": "deny", "reason": "unknown_interaction"})
    );
    Ok(())
}

/// Row 8, Python :420-426: the timeout task expires an unanswered row and wakes its waiter.
#[tokio::test]
async fn serial_db_timeout_expires_an_unanswered_row() -> Result<()> {
    let db = Fixture::new().await?;
    let id = db.create(SESSION, "tool", 1).await?;
    let answer = tokio::time::timeout(Duration::from_secs(10), db.store.wait(id)).await?;
    assert_eq!(answer, json!({"decision": "timeout"}));
    assert_eq!(
        db.row(id).await?,
        ("expired".into(), Some("timeout".into()), None, true)
    );
    Ok(())
}

/// Row 8: a resolved row's timeout task is stopped, so the row stays resolved past it.
#[tokio::test]
async fn serial_db_resolve_stops_the_timeout() -> Result<()> {
    let db = Fixture::new().await?;
    let id = db.create(SESSION, "tool", 60).await?;
    let timeout = db.store.timeout_handle(id).expect("created timeout task");
    assert!(
        !timeout.is_finished(),
        "timeout task must be live before resolve"
    );
    assert!(db.store.resolve(id, "approve", None).await?);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !timeout.is_finished() {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(
        db.row(id).await?,
        ("resolved".into(), Some("approve".into()), None, true)
    );
    Ok(())
}

/// A cancelled wait (its client went away) leaves no waiter behind once its row settles. Python
/// pops the waiter at the cancel itself, in wait()'s `finally`.
#[tokio::test]
async fn serial_db_cancelled_wait_leaves_no_waiter_once_settled() -> Result<()> {
    let db = Fixture::new().await?;
    let id = db.create(SESSION, "tool", 300).await?;
    let waiter = spawn_waiter(&db.store, id).await;
    waiter.abort();
    assert!(waiter.await.is_err_and(|error| error.is_cancelled()));
    db.store.expire(id).await?;
    assert_eq!(db.store.waiter_count(), 0);
    Ok(())
}

/// A log sink the test reads back.
#[derive(Clone, Default)]
pub(super) struct Captured(pub(super) Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// H2: a timeout whose expire fails still wakes the waiter with timeout. Its log line is fixed
/// text and the interaction id, never the payload and never the database error, whose text can
/// name the hub's address.
#[tokio::test]
async fn serial_db_failed_timeout_expire_wakes_and_logs_no_payload() -> Result<()> {
    const SENTINEL: &str = "sentinel-payload-7f3a";
    let captured = Captured::default();
    let logger = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer({
            let captured = captured.clone();
            move || captured.clone()
        })
        .finish();
    // The current-thread test runtime polls the timeout task on this thread.
    let _logs = tracing::subscriber::set_default(logger);

    let db = Fixture::new().await?;
    let payload = json!({"tool_name": "Bash", "arguments": {"command": SENTINEL}});
    let id = db
        .store
        .create(NewInteraction {
            session_id: SESSION,
            kind: "tool",
            provider: "claude",
            tool_name: Some("Bash"),
            payload: &payload,
            timeout_seconds: 1,
        })
        .await?
        .detach();
    db.admin
        .batch_execute("DROP TABLE pending_interactions CASCADE")
        .await?;
    let answer = tokio::time::timeout(Duration::from_secs(10), db.store.wait(id)).await?;
    assert_eq!(answer, json!({"decision": "timeout"}));

    let bytes = captured
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let logs = String::from_utf8(bytes)?;
    let warning =
        format!("pending interaction timeout could not expire its row interaction_id={id}");
    assert!(
        logs.lines()
            .any(|line| line.contains("WARN") && line.ends_with(&warning)),
        "the failed expire is logged as fixed text ending with its interaction id"
    );
    assert!(!logs.contains(SENTINEL), "no log line carries the payload");
    Ok(())
}

/// Row 9, Python :363-401: startup expires every pending row of every session, answers them
/// oldest first, wakes every in-memory waiter with timeout, and leaves settled rows alone.
#[tokio::test]
async fn serial_db_expire_all_pending_expires_every_row() -> Result<()> {
    let db = Fixture::new().await?;
    let first = db.create(SESSION, "tool", 300).await?;
    let second = db.create(OTHER_SESSION, "ask_user", 300).await?;
    let settled = db.create(SESSION, "ask_user", 300).await?;
    assert!(db.store.resolve(settled, "answer", None).await?);
    let waiter = spawn_waiter(&db.store, first).await;

    let expired = db.store.expire_all_pending().await?;
    assert_eq!(
        expired,
        vec![
            PendingContext {
                id: first,
                session_id: SESSION,
                kind: "tool".into(),
                provider: "claude".into(),
            },
            PendingContext {
                id: second,
                session_id: OTHER_SESSION,
                kind: "ask_user".into(),
                provider: "claude".into(),
            },
        ]
    );
    assert_eq!(waiter.await?, json!({"decision": "timeout"}));
    for id in [first, second] {
        assert_eq!(
            db.row(id).await?,
            ("expired".into(), Some("timeout".into()), None, true)
        );
    }
    // Python clears every waiter after waking it (:390), so a later wait is unknown.
    assert_eq!(
        db.store.wait(second).await,
        json!({"decision": "deny", "reason": "unknown_interaction"})
    );
    assert_eq!(db.row(settled).await?.0, "resolved");
    Ok(())
}

/// Row 9, Python :343-356: shutdown wakes every waiter with daemon_shutdown and leaves the rows
/// pending.
#[tokio::test]
async fn serial_db_cleanup_wakes_waiters_with_daemon_shutdown() -> Result<()> {
    let db = Fixture::new().await?;
    let id = db.create(SESSION, "tool", 300).await?;
    let other = db.create(SESSION, "ask_user", 300).await?;
    let waiter = spawn_waiter(&db.store, id).await;
    db.store.cleanup();
    assert_eq!(
        waiter.await?,
        json!({"decision": "deny", "reason": "daemon_shutdown"})
    );
    // Python clears every waiter after waking it (:355), so a later wait is unknown.
    assert_eq!(
        db.store.wait(other).await,
        json!({"decision": "deny", "reason": "unknown_interaction"})
    );
    assert_eq!(db.row(id).await?, ("pending".into(), None, None, false));
    Ok(())
}

/// Waits until `count` callers queue on the store's turn gate.
async fn queued(db: &Fixture, count: usize) -> Result<()> {
    tokio::time::timeout(Duration::from_secs(5), async {
        while db.store.gate_contenders() < count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .context("the callers queue on the turn gate")
}

async fn rows_of(db: &Fixture, session: Uuid) -> Result<i64> {
    Ok(db
        .admin
        .query_one(
            "SELECT count(*) FROM pending_interactions WHERE session_id = $1",
            &[&session],
        )
        .await?
        .try_get(0)?)
}

/// The stop takes its turn on the gate: a resolve already running finishes with its own answer,
/// a create queued behind the stop stores nothing, and every other waiter is denied.
#[tokio::test]
async fn serial_db_stop_ends_running_work_and_refuses_later_work() -> Result<()> {
    let db = Fixture::new().await?;
    let answered = db.create(SESSION, "tool", 300).await?;
    let open = db.create(SESSION, "ask_user", 300).await?;
    let answered_wait = spawn_waiter(&db.store, answered).await;
    let open_wait = spawn_waiter(&db.store, open).await;

    let pause = db.turns.pause(Op::Resolve);
    let store = Arc::clone(&db.store);
    let resolving = tokio::spawn(async move { store.resolve(answered, "approve", None).await });
    pause.arrived.notified().await;

    let store = Arc::clone(&db.store);
    let stopping = tokio::spawn(async move { store.stop(Duration::from_secs(5)).await });
    queued(&db, 1).await?;
    let store = Arc::clone(&db.store);
    let late = tokio::spawn(async move {
        let payload = json!({"tool_name": "Bash", "arguments": {}});
        store
            .create(NewInteraction {
                session_id: OTHER_SESSION,
                kind: "tool",
                provider: "agy",
                tool_name: Some("Bash"),
                payload: &payload,
                timeout_seconds: 300,
            })
            .await
            .map(Held::detach)
    });
    queued(&db, 2).await?;
    pause.release.notify_one();

    assert!(resolving.await??, "the running resolve finishes");
    stopping.await?;
    assert!(late.await?.is_err(), "a create after the stop is refused");
    assert_eq!(rows_of(&db, OTHER_SESSION).await?, 0);
    assert_eq!(
        answered_wait.await?,
        json!({"decision": "approve", "response": null})
    );
    assert_eq!(
        open_wait.await?,
        json!({"decision": "deny", "reason": "daemon_shutdown"})
    );
    // A later answer changes nothing: the row keeps the state the stop left.
    assert!(
        !db.store
            .resolve(open, "answer", None)
            .await
            .unwrap_or(false)
    );
    assert_eq!(db.row(open).await?.0, "pending");
    Ok(())
}

/// Work that holds the gate past the bound does not hold the shutdown: the waiter is denied at
/// the bound and the store stays closed.
#[tokio::test]
async fn serial_db_stop_returns_at_its_bound() -> Result<()> {
    let db = Fixture::new().await?;
    let held = db.create(SESSION, "tool", 300).await?;
    let waiter = spawn_waiter(&db.store, held).await;
    let pause = db.turns.pause(Op::Resolve);
    let store = Arc::clone(&db.store);
    let resolving = tokio::spawn(async move { store.resolve(held, "approve", None).await });
    pause.arrived.notified().await;

    tokio::time::timeout(
        Duration::from_secs(2),
        db.store.stop(Duration::from_millis(50)),
    )
    .await
    .context("the stop returns at its bound")?;
    assert_eq!(
        waiter.await?,
        json!({"decision": "deny", "reason": "daemon_shutdown"})
    );

    pause.release.notify_one();
    // The running resolve may still store its answer; only its waiter is already denied.
    let _ = resolving.await?;
    assert!(db.create(OTHER_SESSION, "tool", 300).await.is_err());
    assert_eq!(rows_of(&db, OTHER_SESSION).await?, 0);
    Ok(())
}

/// R4, Python :298-332: rebroadcast answers the session's pending rows, one per kind, newest
/// first, with the payload's keys after Python's four.
#[tokio::test]
async fn serial_db_rebroadcast_answers_pending_rows_per_kind() -> Result<()> {
    let db = Fixture::new().await?;
    let tool = db.create(SESSION, "tool", 300).await?;
    let question = json!({"question": "Proceed?"});
    let asked = db
        .store
        .create(NewInteraction {
            session_id: SESSION,
            kind: "ask_user",
            provider: "codex",
            tool_name: None,
            payload: &question,
            timeout_seconds: 300,
        })
        .await?
        .detach();
    db.create(OTHER_SESSION, "tool", 300).await?;

    let rows: Vec<Value> = db
        .store
        .rebroadcast(SESSION, PROJECT)
        .await?
        .into_iter()
        .map(Value::Object)
        .collect();
    assert_eq!(
        rows,
        vec![
            json!({"interaction_id": asked.to_string(), "kind": "ask_user", "provider": "codex",
                   "tool_name": null, "question": "Proceed?"}),
            json!({"interaction_id": tool.to_string(), "kind": "tool", "provider": "claude",
                   "tool_name": "Bash", "arguments": {"command": "ls"}}),
        ]
    );
    let keys: Vec<&str> = rows[0]
        .as_object()
        .map(|row| row.keys().map(String::as_str).collect())
        .unwrap_or_default();
    assert_eq!(
        keys,
        [
            "interaction_id",
            "kind",
            "provider",
            "tool_name",
            "question"
        ]
    );
    Ok(())
}

// The predecessor transaction models a create whose COMMIT outcome the local
// daemon could not learn. Its backend still owns the database serialization key.
enum RecoveryOrder {
    Commit,
    Rollback,
    Deadline,
}

fn isolated_database(migrated: bool) -> Result<gobby_test_support::database::RunDatabase> {
    use gobby_core::postgres::connect_readwrite_without_grant;
    use gobby_core::schema::{SchemaRunner, schema_identity};
    use gobby_test_support::database::{start_migrated_run_database, start_run_database};
    use gobby_test_support::hub_guard::{GuardMode, check_test_hub};

    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    if !migrated {
        return Ok(start_run_database(&guard)?);
    }
    let identity = schema_identity();
    Ok(start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?)
}

async fn startup_waits_for_predecessor(order: RecoveryOrder) -> Result<()> {
    use gobby_core::write_fence::WriteFence;

    use super::startup::WebChatStart;
    use super::tests::{Bindings, Connections, TurnCall};

    let isolated = tokio::task::spawn_blocking(|| isolated_database(false)).await??;
    let mut db = Fixture::on_database(isolated.url().to_owned()).await?;
    let existing = db.create(SESSION, "tool", 300).await?;
    let late = Uuid::new_v4();
    let deployment = "pendingrecovery0001";
    db.admin
        .batch_execute(
            "CREATE TABLE deployment_runtime (deployment_token text PRIMARY KEY, fencing_epoch bigint); \
             GRANT SELECT ON deployment_runtime TO gobby_daemon_runtime;",
        )
        .await?;
    db.admin
        .execute(
            "INSERT INTO deployment_runtime VALUES ($1, 2)",
            &[&deployment],
        )
        .await?;
    let separator = if db.database_url.contains('?') {
        '&'
    } else {
        '?'
    };
    let scoped = format!(
        "{}{separator}options=-csearch_path%3D{}",
        db.database_url, db.schema
    );
    let replacement = Pool::build(
        &scoped,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-test-pending-recovery".to_owned(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?
    .with_fence(WriteFence::new(deployment, 2));
    let capture = replacement.capture_fence();
    let frames = Connections::new(false);
    let start = WebChatStart::new(
        Arc::new(replacement),
        frames.clone(),
        Some(Bindings::new()),
        db.turns.clone(),
        None,
    );

    let config: tokio_postgres::Config = scoped.parse()?;
    let (observer, connection) = config.connect(NoTls).await?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let predecessor = db.admin.transaction().await?;
    predecessor
        .query_one(
            "SELECT pg_advisory_xact_lock(hashtext('pending_interactions'))",
            &[],
        )
        .await?;
    predecessor
        .execute(
            "INSERT INTO pending_interactions (id, session_id, kind, provider, payload_json) \
             VALUES ($1, $2, 'tool', 'claude', '{}'::jsonb)",
            &[&late, &OTHER_SESSION],
        )
        .await?;
    let startup = capture.scope(start.run());
    tokio::pin!(startup);
    let wait_for_lock = async {
        loop {
            let row = observer
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM pg_locks \
                     WHERE locktype = 'advisory' AND NOT granted \
                       AND $1 = ANY(pg_blocking_pids(pid)))",
                    &[&db.admin_pid],
                )
                .await?;
            if row.get::<_, bool>(0) {
                return Ok::<_, tokio_postgres::Error>(());
            }
        }
    };
    tokio::select! {
        result = &mut startup => panic!(
            "replacement startup must wait for the predecessor's creation lock; returned {}",
            if result.is_ok() { "success" } else { "an error" },
        ),
        observed = tokio::time::timeout(Duration::from_secs(5), wait_for_lock) => observed??,
    }
    assert!(start.bound().is_none());
    assert!(frames.published().is_empty());
    assert_eq!(
        observer
            .query_one(
                "SELECT status FROM pending_interactions WHERE id = $1",
                &[&existing]
            )
            .await?
            .get::<_, String>(0),
        "pending",
    );
    assert_eq!(
        db.turns.calls().len(),
        1,
        "expiry has settled no turn wait yet"
    );

    if matches!(order, RecoveryOrder::Deadline) {
        let blocked_at = tokio::time::Instant::now();
        let failed = tokio::time::timeout(Duration::from_secs(35), startup).await?;
        let Err(error) = failed else {
            panic!(
                "expiry must fail at its own write deadline while the predecessor holds the lock"
            );
        };
        assert_eq!(
            error.to_string(),
            "pending interactions could not be expired at startup"
        );
        assert!(
            blocked_at.elapsed() >= Duration::from_secs(20),
            "the observed lock wait runs up to the default write budget"
        );
        assert!(start.bound().is_none());
        assert!(frames.published().is_empty());
        assert_eq!(db.turns.calls().len(), 1);
        predecessor.rollback().await?;
        assert_eq!(db.row(existing).await?.0, "pending");
        return Ok(());
    }

    let commit = matches!(order, RecoveryOrder::Commit);
    if commit {
        predecessor.commit().await?;
    } else {
        predecessor.rollback().await?;
    }
    let started = tokio::time::timeout(Duration::from_secs(5), startup)
        .await??
        .expect("recovery publishes after expiry succeeds");
    let mut expected = vec![existing];
    if commit {
        expected.push(late);
    }
    let mut expired: Vec<_> = started.expired.iter().map(|row| row.id).collect();
    expired.sort_unstable();
    expected.sort_unstable();
    assert_eq!(expired, expected);
    for id in expected {
        assert_eq!(db.row(id).await?.0, "expired");
        assert_eq!(
            db.turns
                .calls()
                .iter()
                .filter(|call| {
                    matches!(call, TurnCall::Resolve { token, .. } if token == &id.to_string())
                })
                .count(),
            1,
            "startup settles the turn wait keyed by the expired row",
        );
    }
    if !commit {
        assert!(
            db.admin
                .query_opt(
                    "SELECT id FROM pending_interactions WHERE id = $1",
                    &[&late]
                )
                .await?
                .is_none()
        );
    }
    Ok(())
}

#[tokio::test]
async fn serial_db_startup_expiry_waits_for_a_late_commit() -> Result<()> {
    startup_waits_for_predecessor(RecoveryOrder::Commit).await
}

#[tokio::test]
async fn serial_db_startup_expiry_waits_for_a_late_rollback() -> Result<()> {
    startup_waits_for_predecessor(RecoveryOrder::Rollback).await
}

#[tokio::test]
async fn serial_db_startup_expiry_missing_its_write_bound_stays_unbound() -> Result<()> {
    startup_waits_for_predecessor(RecoveryOrder::Deadline).await
}

#[cfg(unix)]
mod worker_creation {
    use std::collections::BTreeMap;

    use axum::body::{Body, to_bytes};
    use axum::http::Request;
    use gobby_core::admission::AgentClaims;
    use gobby_core::bootstrap::RouteBackend;
    use gobby_core::family::{
        ConfigEpoch, ContextParts, DegradedServices, FamilyContext, config_channel,
    };
    use gobby_core::recovery_step::RecoverySlot;
    use gobby_core::route_family::BoxFut;
    use gobby_core::write_fence::WriteFence;
    use gobby_ingress::adapter_execution::{
        AdapterExecution, AdapterExecutionError, AdapterExecutionPort, AdapterOutcome,
        AdmittedDelivery, AnswerHold, PendingHold,
    };
    use gobby_test_support::credentials::{mint_session_token, write_capability_signing_key};
    use gobby_workflows::engine::driver::{
        DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, RuleDriver,
    };
    use gobby_workflows::engine::pass::Outcome;
    use gobby_workflows::engine::receipt_effects::StagedEffects;
    use gobby_workflows::event::HookResponse;
    use tokio::sync::Notify;
    use tokio::time::timeout;

    use super::super::tests::{Bindings, Connections};
    use super::super::{NativeInteractions, PendingToolFrames};
    use super::*;
    use crate::front_door::admission::agent::{AgentAuthority, AuthorityUnavailable};
    use crate::front_door::auth::AuthState;
    use crate::front_door::health::BackendState;
    use crate::front_door::hook_execution::lanes::fixture_lane_handles;
    use crate::front_door::hook_execution::{HookExecution, RulePass};
    use crate::front_door::hook_runtime::policy::UnboundActivation;
    use crate::front_door::registry::selectable;
    use crate::front_door::routes::RouteTable;
    use crate::front_door::worker_admission::{AdmissionHandle, AdmissionWriter};
    use crate::front_door::{FrontDoor, FrontDoorState};
    use crate::lease::{ActiveDaemonLease, LeaseMode};
    use crate::lifecycle::backend::{
        BackendConfig, BackendStatus, BackendSupervisor, SupervisorExit,
    };
    use crate::lifecycle::pid_file::{Role, claim_pid_file};
    use crate::lifecycle::recovery::driver::RecoveryDriver;
    use crate::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};

    const BOUND: Duration = Duration::from_secs(5);
    const MACHINE: &str = "c3d4e5f6-0718-4293-a4b5-c6d7e8f90a1b";
    const PROJECT: &str = "5d0c0e4e-1f2a-4b3c-8d4e-5f6a7b8c9d0e";
    const EXTERNAL: &str = "synthetic-worker-hold";
    const DEPLOYMENT: &str = "pendingworker00001";
    const SIGNING_KEY: [u8; 32] = [7; 32];

    #[derive(Clone, Copy)]
    enum Order {
        Current,
        RetireBeforeCreate,
        RetireDuringInsert,
        CreateLockDeadline,
        FinalizationDeadline,
        CommitBeforeRetire,
        CommitIndeterminate,
    }

    struct WorkerDb {
        admin: Client,
        admin_pid: i32,
        pool: Arc<Pool>,
        store: Arc<PendingInteractionStore>,
        turns: Arc<RecordingTurns>,
        database: gobby_test_support::database::RunDatabase,
    }

    impl WorkerDb {
        async fn new() -> Result<Self> {
            let database = tokio::task::spawn_blocking(|| isolated_database(true)).await??;
            let config: tokio_postgres::Config = database.url().parse()?;
            let (admin, connection) = config.connect(NoTls).await?;
            tokio::spawn(async move {
                let _ = connection.await;
            });
            let admin_pid = admin
                .query_one("SELECT pg_backend_pid()", &[])
                .await?
                .get(0);
            admin.batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash) VALUES \
                 ('aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa', 'pending@example.test', 'Pending', 'unused'); \
                 INSERT INTO machines (id, owner_user_id) VALUES \
                 ('{MACHINE}', 'aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa'); \
                 INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'pending-fixture'); \
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, session_type) \
                 VALUES ('{SESSION}', '{EXTERNAL}', '{MACHINE}', 'claude', '{PROJECT}', 'active', 'web_chat');"
            )).await?;
            admin.execute(
                "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret) \
                 VALUES ($1, 1, 'fixture-signing-placeholder')",
                &[&DEPLOYMENT],
            ).await?;
            let pool = Arc::new(
                Pool::build(
                    database.url(),
                    PoolSettings {
                        max_size: 2,
                        application_name: "gobby-gdaemon-test-worker-hold".to_owned(),
                        acquire_timeout: BOUND,
                    },
                )?
                .with_fence(WriteFence::new(DEPLOYMENT, 1)),
            );
            let turns = RecordingTurns::new();
            let store = PendingInteractionStore::new(Arc::clone(&pool), turns.clone());
            Ok(Self {
                admin,
                admin_pid,
                pool,
                store,
                turns,
                database,
            })
        }

        async fn seed_hold(&self) -> Result<Uuid> {
            let payload = json!({"tool_name": "Edit", "arguments": {}});
            Ok(self
                .store
                .create(NewInteraction {
                    session_id: SESSION,
                    kind: "tool",
                    provider: "claude",
                    tool_name: Some("Edit"),
                    payload: &payload,
                    timeout_seconds: 300,
                })
                .await?
                .detach())
        }

        async fn status(&self, id: Uuid) -> Result<String> {
            Ok(self
                .admin
                .query_one(
                    "SELECT status FROM pending_interactions WHERE id = $1",
                    &[&id],
                )
                .await?
                .get(0))
        }

        async fn acquire_lease(&self) -> Result<ActiveDaemonLease> {
            let lease_pool = Arc::new(Pool::build(
                self.database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-test-worker-hold-lease".to_owned(),
                    acquire_timeout: BOUND,
                },
            )?);
            let mut lease =
                ActiveDaemonLease::new(lease_pool, MACHINE, DEPLOYMENT, LeaseMode::Hub)?;
            anyhow::ensure!(
                lease.try_acquire().await?,
                "test worker acquires the hub lease"
            );
            self.pool
                .rebind_fence(lease.write_fence().expect("active lease fence"));
            Ok(lease)
        }
    }

    struct RunningWorker {
        retirement_entered: Arc<tokio::sync::Notify>,
        shutdown: tokio::sync::watch::Sender<bool>,
        task: tokio::task::JoinHandle<Result<SupervisorExit>>,
        lease_name: String,
    }

    impl RunningWorker {
        async fn start(
            db: &WorkerDb,
            home: &std::path::Path,
            writer: AdmissionWriter,
            admission: &AdmissionHandle,
        ) -> Result<Self> {
            let lease = db.acquire_lease().await?;
            let lease_name = lease.application_name().to_owned();
            let claim =
                claim_pid_file(&home.join("gobby.pid"), Role::Daemon)?.expect("isolated PID claim");
            let mut config =
                BackendConfig::from_command_json(home, Some(r#"["/bin/sleep","45"]"#))?;
            config.heartbeat_interval = Duration::from_millis(50);
            config.drain_timeout = Duration::from_millis(250);
            let driver = RecoveryDriver::new(
                &[],
                Vec::new(),
                Vec::new(),
                FamilyContext::unconfigured(),
                gobby_core::recovery_step::RecoveryProgress::new(),
                LeaseMode::Hub,
                0,
            )
            .with_admission(writer.clone());
            let retirement_entered = Arc::new(tokio::sync::Notify::new());
            let mut supervisor = BackendSupervisor::new(lease, claim, config)
                .with_recovery(Arc::new(driver))
                .with_shutdown_retirement_entered(retirement_entered.clone());
            let mut state = supervisor.subscribe();
            let (shutdown, receiver) = tokio::sync::watch::channel(false);
            let task = tokio::spawn(async move { supervisor.run(receiver).await });
            timeout(
                BOUND,
                state.wait_for(|status| matches!(status, BackendStatus::Starting { .. })),
            )
            .await??;
            open(&writer, admission.snapshot().generation);
            Ok(Self {
                retirement_entered,
                shutdown,
                task,
                lease_name,
            })
        }

        async fn heartbeat_after(
            lease_name: &str,
            db: &WorkerDb,
            at: chrono::DateTime<chrono::Utc>,
        ) -> Result<chrono::DateTime<chrono::Utc>> {
            loop {
                let heartbeat = db
                    .admin
                    .query_opt(
                        "SELECT query_start FROM pg_stat_activity WHERE application_name = $1 \
                     AND query = 'SELECT 1' AND state = 'idle' AND query_start > $2",
                        &[&lease_name, &at],
                    )
                    .await?;
                if let Some(row) = heartbeat {
                    return Ok(row.get(0));
                }
            }
        }
    }

    impl Drop for RunningWorker {
        fn drop(&mut self) {
            self.shutdown.send_replace(true);
        }
    }

    async fn block_write(db: &WorkerDb, commit: bool) -> Result<i64> {
        let bytes = *Uuid::new_v4().as_bytes();
        let key = i64::from_le_bytes(bytes[..8].try_into()?);
        db.admin
            .query_one("SELECT pg_advisory_lock($1)", &[&key])
            .await?;
        let trigger = if commit {
            "CONSTRAINT TRIGGER hold_write AFTER INSERT ON pending_interactions \
             DEFERRABLE INITIALLY DEFERRED"
        } else {
            "TRIGGER hold_write BEFORE INSERT ON pending_interactions"
        };
        db.admin
            .batch_execute(&format!(
                "CREATE SEQUENCE create_attempts; \
             GRANT USAGE ON SEQUENCE create_attempts TO gobby_daemon_runtime; \
             CREATE FUNCTION count_insert() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
                 PERFORM nextval('create_attempts'); SET LOCAL statement_timeout = 0; RETURN NEW; END $$; \
             CREATE TRIGGER count_insert BEFORE INSERT ON pending_interactions \
                 FOR EACH ROW EXECUTE FUNCTION count_insert(); \
             CREATE FUNCTION pause_write() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN \
                 SET LOCAL lock_timeout = 0; \
                 PERFORM pg_advisory_xact_lock({key}::bigint); RETURN NEW; END $$; \
             CREATE {trigger} FOR EACH ROW EXECUTE FUNCTION pause_write()"
            ))
            .await?;
        Ok(key)
    }

    async fn blocked_writer(db: &WorkerDb, committing: bool) -> Result<i32> {
        blocked_writer_on(&db.admin, db.admin_pid, committing).await
    }

    async fn blocked_writer_on(
        admin: &impl tokio_postgres::GenericClient,
        admin_pid: i32,
        committing: bool,
    ) -> Result<i32> {
        loop {
            admin
                .execute("SELECT pg_stat_clear_snapshot()", &[])
                .await?;
            if let Some(row) = admin.query_opt(
                "SELECT locks.pid FROM pg_locks locks JOIN pg_stat_activity activity USING (pid) \
                 WHERE locks.locktype = 'advisory' AND NOT locks.granted \
                   AND $1 = ANY(pg_blocking_pids(locks.pid)) \
                   AND (activity.query = 'COMMIT') = $2",
                &[&admin_pid, &committing],
            ).await? {
                return Ok(row.get(0));
            }
        }
    }

    #[derive(Default)]
    struct AtHold {
        ingress_fence: std::sync::Mutex<Option<gobby_core::postgres_pool::FenceCapture>>,
        entered: Notify,
        release: Notify,
    }

    struct HeldAdapter {
        execution: HookExecution,
        barrier: Arc<AtHold>,
    }

    struct PausedHold {
        inner: PendingHold,
        barrier: Arc<AtHold>,
    }

    impl AdapterExecution for HeldAdapter {
        fn execute(
            &self,
            delivery: AdmittedDelivery,
        ) -> BoxFut<'_, Result<AdapterOutcome, AdapterExecutionError>> {
            Box::pin(async move {
                let mut outcome = self.execution.execute(delivery).await?;
                if let Some(inner) = outcome.hold.take() {
                    outcome.hold = Some(PendingHold(Arc::new(PausedHold {
                        inner,
                        barrier: Arc::clone(&self.barrier),
                    })));
                }
                Ok(outcome)
            })
        }
    }

    impl AnswerHold for PausedHold {
        fn hold<'a>(
            &'a self,
            response: &'a serde_json::Map<String, Value>,
        ) -> BoxFut<'a, Result<Option<serde_json::Map<String, Value>>, AdapterExecutionError>>
        {
            Box::pin(async move {
                *self.barrier.ingress_fence.lock().unwrap() =
                    gobby_core::postgres_pool::FenceCapture::current();
                self.barrier.entered.notify_one();
                self.barrier.release.notified().await;
                self.inner.0.hold(response).await
            })
        }
    }

    struct Allow;

    impl RuleDriver for Allow {
        fn evaluate<'a>(
            &'a self,
            input: DriverInput<'a>,
        ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
            input.admission.release();
            Box::pin(async {
                Ok(DriverOutcome {
                    response: HookResponse::default(),
                    eager_changes: Default::default(),
                    staged_effects: StagedEffects::default(),
                    outcome: Outcome::MatchedAllow,
                    audit_records: Vec::new(),
                    observed_claim_task_id: None,
                })
            })
        }

        fn outcome_snapshot(&self) -> OutcomeSnapshot {
            OutcomeSnapshot::default()
        }
    }

    struct SessionAuthority;

    impl AgentAuthority for SessionAuthority {
        fn is_live<'a>(
            &'a self,
            claims: &'a AgentClaims,
        ) -> BoxFut<'a, Result<bool, AuthorityUnavailable>> {
            Box::pin(async move { Ok(claims.kind == "session") })
        }

        fn resolve_session<'a>(
            &'a self,
            _: &'a str,
            _: &'a str,
        ) -> BoxFut<'a, Result<Option<String>, AuthorityUnavailable>> {
            Box::pin(async { Ok(None) })
        }
    }

    fn open(writer: &AdmissionWriter, generation: u64) {
        writer.reset(generation);
        writer.bound(generation);
        writer.carry_set(generation, true, None);
        assert!(writer.slot_ok(generation, RecoverySlot::DeadHandoffResume));
        assert!(writer.worker_serving(generation));
    }

    fn front_door(
        home: &std::path::Path,
        pool: Arc<Pool>,
        admission: AdmissionHandle,
        hold: Arc<AtHold>,
        interactions: Arc<NativeInteractions>,
    ) -> Result<FrontDoor> {
        let auth = Arc::new(AuthState::new(
            "synthetic-secret".into(),
            None,
            home.join("bootstrap.yaml"),
        )?);
        let mut state = FrontDoorState::new("127.0.0.1:9".parse()?, BackendState::Down, auth)
            .with_credential_home(home.to_owned())
            .with_agent_authority(Arc::new(SessionAuthority));
        state.admission = Some(admission);
        let mut extensions = gobby_core::family::Extensions::new();
        extensions.insert(gobby_ingress::Door::default());
        // The hold's write ends after two seconds. The decision before it is no subject of these
        // tests, so the door gives it the default time.
        let door_config = config_channel(ConfigEpoch {
            revision: 1,
            active_values: Arc::default(),
        });
        let hold_config = config_channel(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(serde_json::Map::from_iter([(
                "hooks.adapter_timeout".to_owned(),
                json!(2.0),
            )])),
        });
        let publisher = Arc::new(BroadcastBrokerPublisher::new(BroadcastBroker::default()));
        let mut lanes = fixture_lane_handles(Arc::clone(&pool), publisher.clone());
        lanes.hub = Uuid::parse_str(MACHINE)?;
        lanes.home = home.to_owned();
        lanes.config = hold_config.1.clone();
        lanes.hold_open_interactions = Some(interactions);
        extensions.insert(RulePass {
            driver: Arc::new(Allow),
            tools: lanes.tools.clone(),
            activation: Arc::new(UnboundActivation),
            composer: None,
        });
        extensions.insert(lanes);
        let build_context = |(config_publisher, config), extensions| {
            FamilyContext::new(ContextParts {
                publisher: publisher.clone(),
                backend: None,
                lease: None,
                budget: None,
                serve_pool: Some(Arc::clone(&pool)),
                config,
                home: home.to_owned(),
                degraded: DegradedServices::default(),
                config_publisher,
                startup: None,
                extensions,
            })
        };
        let execution = HookExecution::new(build_context(hold_config, extensions.clone()));
        extensions.insert(AdapterExecutionPort(Arc::new(HeldAdapter {
            execution,
            barrier: hold,
        })));
        state.context = Arc::new(build_context(door_config, extensions));
        let routes = BTreeMap::from([("hooks".to_owned(), RouteBackend::Native)]);
        let table = RouteTable::new(&selectable(None, home), &routes, &state);
        Ok(FrontDoor::new(state, table))
    }

    async fn post(door: &FrontDoor, envelope: &'static str) -> Result<Value> {
        let token = mint_session_token(
            &SIGNING_KEY,
            &SESSION.to_string(),
            PROJECT,
            MACHINE,
            chrono::Utc::now().timestamp(),
            3600,
        );
        let request = Request::post("/api/hooks/execute")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {token}"))
            .header("x-gobby-session-id", SESSION.to_string())
            .header("x-gobby-project-id", PROJECT)
            .header("x-gobby-envelope-id", envelope)
            .body(Body::from(
                json!({
                    "schema_version": 1,
                    "enqueued_at": "2026-01-01T00:00:00Z",
                    "critical": false,
                    "response_capability": "hook-response.v1",
                    "hook_type": "pre-tool-use",
                    "source": "claude",
                    "input_data": {"machine_id": MACHINE, "session_id": EXTERNAL,
                        "hook_event_name": "PreToolUse", "tool_name": "Edit", "tool_input": {}},
                })
                .to_string(),
            ))?;
        let sent = tokio::time::Instant::now();
        let response = door.handle(request, "127.0.0.1:4100".parse()?, false).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 64 * 1024).await?;
        assert!(
            status.is_success(),
            "hook response {status} after {:?}: {}",
            sent.elapsed(),
            String::from_utf8_lossy(&bytes)
        );
        Ok(serde_json::from_slice(&bytes)?)
    }

    async fn pending_frame(frames: &Connections) -> Result<Value> {
        timeout(BOUND, async {
            loop {
                if let Some((frame, _)) = frames.published().first() {
                    return serde_json::from_str(frame);
                }
                tokio::task::yield_now().await;
            }
        })
        .await?
        .map_err(Into::into)
    }

    async fn worker_order(order: Order) -> Result<()> {
        let db = WorkerDb::new().await?;
        let original = if matches!(order, Order::Current) {
            None
        } else {
            Some(db.seed_hold().await?)
        };
        let blocked = match order {
            Order::RetireDuringInsert => Some((block_write(&db, false).await?, false)),
            Order::CommitBeforeRetire
            | Order::CommitIndeterminate
            | Order::FinalizationDeadline => Some((block_write(&db, true).await?, true)),
            Order::Current | Order::RetireBeforeCreate | Order::CreateLockDeadline => None,
        };
        if matches!(order, Order::CreateLockDeadline) {
            db.admin
                .query_one(
                    "SELECT pg_advisory_lock(hashtext('pending_interactions'))",
                    &[],
                )
                .await?;
        }
        let (writer, admission) = AdmissionWriter::new();
        let home = tempfile::tempdir()?;
        std::fs::write(home.path().join("machine_id"), MACHINE)?;
        write_capability_signing_key(home.path(), &SIGNING_KEY)?;
        let mut supervisor = if matches!(
            order,
            Order::CommitBeforeRetire | Order::CommitIndeterminate
        ) {
            Some(RunningWorker::start(&db, home.path(), writer.clone(), &admission).await?)
        } else {
            open(&writer, 1);
            None
        };
        let frames = Connections::new(false);
        let hold = Arc::new(AtHold::default());
        let interactions = Arc::new(NativeInteractions::new(
            Arc::clone(&db.store),
            PendingToolFrames::new(frames.clone(), Some(Bindings::new())),
        ));
        let door = front_door(
            home.path(),
            Arc::clone(&db.pool),
            admission.clone(),
            hold.clone(),
            interactions,
        )?;
        let reply = post(&door, "n-1767225600000-worker-hold-first");
        tokio::pin!(reply);
        tokio::select! {
            result = &mut reply => panic!("the hook did not enter the hold: {result:?}"),
            entered = timeout(BOUND, hold.entered.notified()) => entered?,
        }
        if matches!(order, Order::RetireBeforeCreate) {
            writer.reset(2);
        }
        // Hold the real generation's exclusive permit across INSERT.
        // GREEN must wait for its shared permit before sending COMMIT.
        // The deferred PostgreSQL trigger independently witnesses any early COMMIT.
        // ROLLBACK does not run that trigger or wait for its held key.
        let _exclusive = if matches!(order, Order::FinalizationDeadline) {
            Some(admission.lock_interaction_finalization().await)
        } else {
            None
        };
        hold.release.notify_one();
        if matches!(order, Order::FinalizationDeadline) {
            let (key, _) = blocked.expect("COMMIT witness installed");
            tokio::select! {
                result = timeout(BOUND, &mut reply) => assert_fixed_deny(result??),
                commit = timeout(BOUND, blocked_writer(&db, true)) => panic!("COMMIT was sent before the finalization permit: {commit:?}"),
            }
            assert_eq!(
                db.admin
                    .query_one(
                        "SELECT last_value FROM create_attempts WHERE is_called",
                        &[]
                    )
                    .await?
                    .get::<_, i64>(0),
                1
            );
            assert_eq!(
                db.status(original.expect("existing hold")).await?,
                "pending"
            );
            assert_eq!(db.store.waiter_count(), 1);
            assert_eq!(db.turns.calls().len(), 1);
            assert!(frames.published().is_empty());
            assert_eq!(
                db.pool.status().size,
                1,
                "pre-send rollback returns the clean connection"
            );
            db.admin
                .query_one("SELECT pg_advisory_unlock($1)", &[&key])
                .await?;
            return Ok(());
        }
        if let Some((key, committing)) = blocked {
            let pid = tokio::select! {
                result = &mut reply => panic!("the hook did not reach its database barrier: {result:?}"),
                pid = timeout(BOUND, blocked_writer(&db, committing)) => {
                    pid.context("waiting for the database writer to reach its advisory lock barrier")??
                }
            };
            if let Some(running) = supervisor.as_mut() {
                running.shutdown.send_replace(true);
                timeout(BOUND, running.retirement_entered.notified())
                    .await
                    .context("waiting for the Rust worker shutdown retirement callback")?;
                assert!(
                    admission.is_open(),
                    "retirement published at the shutdown boundary before COMMIT acknowledgement"
                );
                let retirement_started = db
                    .admin
                    .query_one("SELECT clock_timestamp()", &[])
                    .await?
                    .get(0);
                let drain_heartbeats = async {
                    let first = RunningWorker::heartbeat_after(
                        &running.lease_name,
                        &db,
                        retirement_started,
                    )
                    .await?;
                    // A probe already in flight at drain entry could account for the first beat.
                    RunningWorker::heartbeat_after(&running.lease_name, &db, first).await?;
                    Ok::<(), anyhow::Error>(())
                };
                tokio::select! {
                    biased;
                    exit = &mut running.task => panic!("supervisor exited before COMMIT acknowledgement: {exit:?}"),
                    heartbeat = timeout(BOUND, drain_heartbeats) => heartbeat??,
                }
                assert_eq!(timeout(BOUND, blocked_writer(&db, true)).await??, pid);
                assert!(
                    admission.is_open(),
                    "retirement published before COMMIT acknowledgement"
                );
                assert_eq!(
                    db.status(original.expect("existing hold")).await?,
                    "pending"
                );
            } else {
                writer.reset(2);
            }
            if matches!(order, Order::CommitIndeterminate) {
                let denied = timeout(BOUND, &mut reply).await??;
                assert_fixed_deny(denied);
                let running = supervisor
                    .as_mut()
                    .expect("supervisor running the retirement");
                assert_eq!(
                    timeout(BOUND, &mut running.task).await???,
                    SupervisorExit::Stopped
                );
                assert!(!admission.is_open());
                assert_eq!(
                    db.turns.calls().len(),
                    1,
                    "no turn work after an indeterminate commit"
                );
                assert!(frames.published().is_empty());
                assert_eq!(
                    db.store.waiter_count(),
                    1,
                    "only the original waiter remains"
                );
                assert_eq!(db.pool.status().size, 0, "the sole checkout was discarded");
                let client = db.pool.get().await?;
                let backend: i32 = client
                    .query_one("SELECT pg_backend_pid()", &[])
                    .await?
                    .get(0);
                assert_ne!(
                    backend, pid,
                    "indeterminate COMMIT connection must be discarded"
                );
                drop(client);
                assert_eq!(
                    db.admin
                        .query_one("SELECT last_value FROM create_attempts", &[])
                        .await?
                        .get::<_, i64>(0),
                    1
                );
                db.admin
                    .query_one("SELECT pg_advisory_unlock($1)", &[&key])
                    .await?;
                timeout(BOUND, async {
                    loop {
                        if db
                            .admin
                            .query_one(
                                "SELECT NOT EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid = $1)",
                                &[&pid],
                            )
                            .await?
                            .get::<_, bool>(0)
                        {
                            return Ok::<_, tokio_postgres::Error>(());
                        }
                    }
                })
                .await??;

                // Restore valid lease and worker authority without replacing the
                // process or its previously handed-out interaction store.
                let mut later_lease = db.acquire_lease().await?;
                let later_fence = later_lease
                    .write_fence()
                    .expect("reacquired hub lease fence");
                let later_generation = admission.snapshot().generation + 1;
                open(&writer, later_generation);
                let later = post(&door, "n-1767225600000-worker-hold-reopened");
                tokio::pin!(later);
                tokio::select! {
                    result = &mut later => panic!("reopened request did not reach the real hold: {result:?}"),
                    started = timeout(BOUND, hold.entered.notified()) => started?,
                }
                assert!(admission.is_open());
                assert_eq!(admission.snapshot().generation, later_generation);
                let capture = hold
                    .ingress_fence
                    .lock()
                    .unwrap()
                    .take()
                    .expect("reopened hold retains the ingress fence");
                // Force the probe to use this capture. A different pool's capture would fall
                // back to the revoked live slot. Restore the slot before forwarding the hold.
                db.pool.revoke_fence();
                capture
                    .scope(db.pool.fenced_transaction_until(
                        tokio::time::Instant::now() + BOUND,
                        None,
                        async |_| Ok::<(), anyhow::Error>(()),
                    ))
                    .await?;
                db.pool.rebind_fence(later_fence);
                hold.release.notify_one();
                assert_fixed_deny(timeout(BOUND, &mut later).await??);
                assert!(frames.published().is_empty());
                assert_eq!(db.store.waiter_count(), 1);
                assert_eq!(db.turns.calls().len(), 1);
                assert_eq!(
                    db.admin
                        .query_one("SELECT last_value FROM create_attempts", &[])
                        .await?
                        .get::<_, i64>(0),
                    1
                );
                later_lease.release().await?;
                return Ok(());
            }
            db.admin
                .query_one("SELECT pg_advisory_unlock($1)", &[&key])
                .await?;
            if committing {
                let running = supervisor
                    .as_mut()
                    .expect("supervisor running the retirement");
                tokio::select! {
                    result = &mut reply => panic!("the normal COMMIT did not produce a hold: {result:?}"),
                    retired = timeout(BOUND, &mut running.task) => assert_eq!(retired???, SupervisorExit::Stopped),
                }
                assert!(!admission.is_open());
            }
        }
        if matches!(
            order,
            Order::RetireBeforeCreate | Order::RetireDuringInsert | Order::CreateLockDeadline
        ) {
            tokio::select! {
                result = timeout(BOUND, &mut reply) => assert_fixed_deny(result??),
                frame = pending_frame(&frames) => panic!("retired worker published a hold: {frame:?}"),
            }
            let original = original.expect("existing hold");
            assert_eq!(db.status(original).await?, "pending");
            assert_eq!(
                db.admin
                    .query_one("SELECT count(*) FROM pending_interactions", &[])
                    .await?
                    .get::<_, i64>(0),
                1
            );
            assert_eq!(db.store.waiter_count(), 1);
            assert_eq!(db.turns.calls().len(), 1);
            assert_eq!(db.turns.calls()[0].token(), original.to_string());
            assert!(frames.published().is_empty());
            if matches!(order, Order::CreateLockDeadline) {
                assert_eq!(
                    admission.snapshot().generation,
                    1,
                    "pre-COMMIT timeout leaves admission current"
                );
                db.admin
                    .query_one(
                        "SELECT pg_advisory_unlock(hashtext('pending_interactions'))",
                        &[],
                    )
                    .await?;
            }
            return Ok(());
        }
        let frame = tokio::select! {
            result = &mut reply => panic!("current worker did not publish a hold: {result:?}"),
            frame = pending_frame(&frames) => frame?,
        };
        let id = Uuid::parse_str(frame["tool_call_id"].as_str().expect("frame row id"))?;
        assert_eq!(db.status(id).await?, "pending");
        assert_eq!(db.store.count_pending(SESSION).await?, 1);
        assert_eq!(
            db.turns.calls().last().expect("recorded turn wait").token(),
            id.to_string()
        );
        if let Some(original) = original {
            assert_eq!(db.status(original).await?, "expired");
        } else {
            assert_eq!(db.turns.calls().len(), 1);
        }
        assert!(db.store.resolve(id, "approve", None).await?);
        assert_eq!(
            timeout(BOUND, reply).await??["hookSpecificOutput"]["permissionDecision"],
            "allow"
        );
        assert_eq!(frames.published().len(), 1);
        Ok(())
    }

    fn assert_fixed_deny(body: Value) {
        assert_eq!(
            body["hookSpecificOutput"],
            json!({
                "hookEventName": "PreToolUse",
                "permissionDecision": "deny",
                "permissionDecisionReason": "Hold-open approval authority is unavailable.",
            })
        );
    }

    #[tokio::test]
    async fn serial_db_epoch_rise_after_admission_creates_no_hold() -> Result<()> {
        let mut db = WorkerDb::new().await?;
        let fence = WriteFence::new(DEPLOYMENT, 1);
        let capture = db.pool.capture_fence();
        assert!(capture.is_armed_for(&db.pool));
        let admin_pid = db.admin_pid;
        let epoch_change = db.admin.transaction().await?;
        epoch_change
            .query_one("SELECT pg_advisory_xact_lock($1)", &[&fence.key()])
            .await?;
        let payload = json!({});
        let create = db.store.create_admitted(
            NewInteraction {
                session_id: SESSION,
                kind: "tool",
                provider: "claude",
                tool_name: None,
                payload: &payload,
                timeout_seconds: 30,
            },
            super::super::IngressAuthority::Native(capture),
            tokio::time::Instant::now() + BOUND + BOUND,
            BOUND + BOUND,
        );
        tokio::pin!(create);
        tokio::select! {
            result = &mut create => {
                anyhow::bail!("creation finished before the epoch rose (success={})", result.is_ok());
            }
            observed = timeout(BOUND, blocked_writer_on(&epoch_change, admin_pid, false)) => {
                observed.context("epoch-rise probe: blocked writer not seen")??;
            }
        }
        let updated = epoch_change
            .execute(
                "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
                &[&DEPLOYMENT],
            )
            .await?;
        assert_eq!(updated, 1);
        epoch_change.commit().await?;

        let creation = timeout(BOUND, &mut create)
            .await
            .context("epoch-rise create: no result after the epoch commit")?;
        let Err(error) = creation else {
            anyhow::bail!("creation admitted under the old epoch succeeded");
        };
        assert!(error.chain().any(|cause| {
            cause.to_string() == "stale deployment authority: the write was bound to epoch Some(1), the hub holds Some(2)"
        }), "the create must refuse the stale epoch");
        let count: i64 = db
            .admin
            .query_one(
                "SELECT count(*) FROM pending_interactions WHERE session_id = $1",
                &[&SESSION],
            )
            .await?
            .get(0);
        assert_eq!(count, 0, "refused creation leaves no interaction row");
        assert!(
            db.turns.calls().is_empty(),
            "refused creation enters no turn wait"
        );
        Ok(())
    }

    #[tokio::test]
    async fn serial_db_worker_generation_carries_to_the_real_store() -> Result<()> {
        worker_order(Order::Current).await
    }

    #[tokio::test]
    async fn serial_db_worker_retired_after_ingress_creates_no_hold() -> Result<()> {
        worker_order(Order::RetireBeforeCreate).await
    }

    #[tokio::test]
    async fn serial_db_worker_retirement_rolls_back_provisional_supersede() -> Result<()> {
        worker_order(Order::RetireDuringInsert).await
    }

    #[tokio::test]
    async fn serial_db_pre_commit_creation_lock_deadline_preserves_the_existing_hold() -> Result<()>
    {
        worker_order(Order::CreateLockDeadline).await
    }

    #[tokio::test]
    async fn serial_db_pre_send_finalization_timeout_never_sends_commit() -> Result<()> {
        worker_order(Order::FinalizationDeadline).await
    }

    #[tokio::test]
    async fn serial_db_worker_retirement_waits_for_commit_acknowledgement() -> Result<()> {
        worker_order(Order::CommitBeforeRetire).await
    }

    #[tokio::test]
    async fn serial_db_indeterminate_commit_discards_connection_and_publishes_nothing() -> Result<()>
    {
        worker_order(Order::CommitIndeterminate).await
    }
}
