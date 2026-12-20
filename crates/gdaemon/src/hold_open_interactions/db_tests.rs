//! Hub rows for the pending interaction store, against `pending_interactions` as baseline.sql
//! declares it, in a throwaway schema of the isolated test hub.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_test_support::hub_guard::database_url_for_tests;
use serde_json::{Value, json};
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

use super::tests::RecordingTurns;
use super::{Held, NewInteraction, PendingContext, PendingInteractionStore};

pub(super) const SESSION: Uuid = Uuid::from_u128(0x1111_1111_1111_4111_8111_1111_1111_1111);
const OTHER_SESSION: Uuid = Uuid::from_u128(0x3333_3333_3333_4333_8333_3333_3333_3333);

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
        let config: tokio_postgres::Config = database_url.parse()?;
        anyhow::ensure!(
            config.get_dbname().unwrap_or_default().ends_with("_test"),
            "pending interaction tests require an isolated *_test database"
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
    let id = db.create(SESSION, "tool", 1).await?;
    assert!(db.store.resolve(id, "approve", None).await?);
    tokio::time::sleep(Duration::from_millis(1500)).await;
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
        .rebroadcast(SESSION)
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
