//! Stored autonomous loop progress.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use chrono::{DateTime, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use serde::Deserialize;
use serde::de::value::{Error as DecodeError, StrDeserializer};
use serde_json::{Value, json};
use tokio_postgres::Row;
use uuid::Uuid;

#[path = "progress_classify.rs"]
mod classify;
pub mod hook_tools;
pub use classify::{classify_tool_call, classify_tool_start};

/// One session's passive-wait streak. Its lock covers a whole write of that session.
type Streak = Arc<tokio::sync::Mutex<u64>>;

/// The sessions with a streak or a write in progress. This lock covers the map alone and is
/// never held across an await, so a write that waits holds up only its own session.
/// Persisted history is not a streak after a restart.
static PASSIVE_WAITS: Mutex<BTreeMap<Uuid, Streak>> = Mutex::new(BTreeMap::new());

fn passive_waits() -> MutexGuard<'static, BTreeMap<Uuid, Streak>> {
    PASSIVE_WAITS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One write's use of its session's streak, from before it waits for the lock until it ends or
/// is cancelled. The last user takes an entry without a streak out of the map.
struct StreakUse {
    session_id: Uuid,
    streak: Streak,
}

impl StreakUse {
    fn of(session_id: Uuid) -> Self {
        let streak = Arc::clone(passive_waits().entry(session_id).or_default());
        Self { session_id, streak }
    }
}

impl Drop for StreakUse {
    fn drop(&mut self) {
        let mut streaks = passive_waits();
        // Released under the map lock, so of two uses that end together one is the last.
        drop(std::mem::take(&mut self.streak));
        let unused = streaks
            .get_mut(&self.session_id)
            .and_then(Arc::get_mut)
            .is_some_and(|streak| *streak.get_mut() == 0);
        if unused {
            streaks.remove(&self.session_id);
        }
    }
}

// Keep this expression and the exceptional-key bucket in sync with the index.
const FIND_CALL: &str = "SELECT details, recorded_at FROM (
    SELECT details, recorded_at, CASE
        WHEN details IS JSON OBJECT WITH UNIQUE KEYS THEN md5(details::json ->> 'call_id')
        WHEN details IS JSON OBJECT THEN '!'
    END AS call_key
    FROM loop_progress WHERE session_id = $1 AND progress_type = $2
) AS progress
WHERE call_key IS NOT NULL AND call_key = ANY (ARRAY[md5($4::text), '!'])
  AND details LIKE $3 ESCAPE '\\'";

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProgressKind {
    ToolCall,
    ToolStarted,
    FileModified,
    FileRead,
    TaskStarted,
    TaskCompleted,
    TestPassed,
    TestFailed,
    BuildSucceeded,
    BuildFailed,
    CommitCreated,
    McpMutation,
    ErrorOccurred,
}

impl ProgressKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::ToolCall => "tool_call",
            Self::ToolStarted => "tool_started",
            Self::FileModified => "file_modified",
            Self::FileRead => "file_read",
            Self::TaskStarted => "task_started",
            Self::TaskCompleted => "task_completed",
            Self::TestPassed => "test_passed",
            Self::TestFailed => "test_failed",
            Self::BuildSucceeded => "build_succeeded",
            Self::BuildFailed => "build_failed",
            Self::CommitCreated => "commit_created",
            Self::McpMutation => "mcp_mutation",
            Self::ErrorOccurred => "error_occurred",
        }
    }

    fn is_high_value(self) -> bool {
        matches!(
            self,
            Self::FileModified
                | Self::TaskCompleted
                | Self::CommitCreated
                | Self::McpMutation
                | Self::TestPassed
                | Self::BuildSucceeded
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct ProgressEvent {
    pub kind: ProgressKind,
    pub tool_name: Option<String>,
    pub details: Value,
    pub recorded_at: DateTime<Utc>,
}

impl ProgressEvent {
    fn is_passive_wait(&self) -> bool {
        self.details["is_passive_wait"].as_bool() == Some(true)
    }
}

/// Record `event` for `session_id`. With a tool `call_id` the event is recorded once per call
/// id and progress type: a replay writes nothing, leaves the passive-wait streak alone, and
/// returns the stored row's `recorded_at`. Without one it records as Python does.
///
/// The check and the insert are one transaction under the session's streak lock, which serializes
/// the daemon's writers of that session and of no other; a second concurrent writer on the hub
/// would void the once-only guarantee. A failed or cancelled write leaves the streak alone. A
/// limit in force ([`Pool::limited_turn`]) covers the wait for the streak lock and the
/// transaction together. A row that PostgreSQL refuses for good is
/// [`DomainErrorClass::Validation`].
pub async fn record_event(
    pool: &Pool,
    session_id: Uuid,
    call_id: Option<&str>,
    mut event: ProgressEvent,
) -> Result<ProgressEvent, DomainError> {
    let streak_use = StreakUse::of(session_id);
    let turn = pool.limited_turn().map_err(DomainError::internal)?;
    let limit = turn.deadline();
    let mut waits = match limit {
        Some(limit) => tokio::time::timeout_at(limit, streak_use.streak.lock())
            .await
            .map_err(DomainError::internal)?,
        None => streak_use.streak.lock().await,
    };
    let call_id = call_id.filter(|id| !id.is_empty());
    if let Some(id) = call_id {
        event.details["call_id"] = json!(id);
    }
    let passive = event.is_passive_wait();
    let completed = event.kind != ProgressKind::ToolStarted;
    let streak = passive.then(|| *waits + u64::from(completed));
    let mut stored = event.details.clone();
    if let Some(count) = streak {
        stored["consecutive_passive_waits"] = json!(count);
    }
    let details = match stored.as_object() {
        Some(fields) if fields.is_empty() => None,
        _ => Some(stored.to_string()),
    };
    // The stored details carry the id JSON-encoded; LIKE only prefilters, the parse decides.
    let pattern = call_id.map(|id| format!("%{}%", like_escape(&json!(id).to_string())));

    let write = async |txn: &Transaction<'_>| {
        if let (Some(id), Some(pattern)) = (call_id, &pattern) {
            // PostgreSQL text cannot carry NUL. Such stored IDs use the
            // exceptional bucket and still get the exact JSON comparison.
            let text_id = (!id.contains('\0')).then_some(id);
            let candidates = txn
                .query(
                    FIND_CALL,
                    &[&session_id, &event.kind.as_str(), pattern, &text_id],
                )
                .await?;
            if let Some(row) = candidates
                .into_iter()
                .find(|row| stored_call_id(row).as_deref() == Some(id))
            {
                return Ok((row, false));
            }
        }
        let row = txn
            .query_one(
                "INSERT INTO loop_progress
                 (session_id, progress_type, tool_name, details, recorded_at, is_high_value)
                 VALUES ($1, $2, $3, $4, $5, $6) RETURNING recorded_at",
                &[
                    &session_id,
                    &event.kind.as_str(),
                    &event.tool_name,
                    &details,
                    &event.recorded_at,
                    &event.kind.is_high_value(),
                ],
            )
            .await?;
        Ok::<_, TransactionError>((row, true))
    };
    let (row, inserted) = match limit {
        Some(limit) => turn.scope(pool.transaction_until(limit, None, write)).await,
        None => pool.transaction(None, write).await,
    }
    .map_err(unrecorded)?;
    event.recorded_at = row.try_get("recorded_at").map_err(DomainError::internal)?;
    if !inserted {
        return Ok(event);
    }
    event.details = stored;

    match streak {
        Some(count) if completed => *waits = count,
        None => *waits = 0,
        Some(_) => {}
    }
    Ok(event)
}

/// PostgreSQL's data (22) and integrity (23) errors refuse the row itself, for example because its
/// session is gone, so the same write can never be stored: [`DomainErrorClass::Validation`].
fn unrecorded(error: TransactionError) -> DomainError {
    let refused = matches!(&error, TransactionError::Server(error)
        if error.code().is_some_and(|code| matches!(code.code().get(..2), Some("22" | "23"))));
    if refused {
        DomainError::new(DomainErrorClass::Validation, "the progress row was refused")
    } else {
        DomainError::internal(error)
    }
}

/// Escape `\`, `%` and `_` for a LIKE pattern with `ESCAPE '\'`.
fn like_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        if matches!(character, '\\' | '%' | '_') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

/// The `call_id` string a stored row's JSON details carry; other details carry none.
fn stored_call_id(row: &Row) -> Option<String> {
    let details: Option<&str> = row.try_get("details").ok()?;
    match serde_json::from_str::<Value>(details?).ok()? {
        Value::Object(mut fields) => match fields.remove("call_id")? {
            Value::String(id) => Some(id),
            _ => None,
        },
        _ => None,
    }
}

pub async fn recent_events(
    pool: &Pool,
    session_id: Uuid,
    limit: u32,
) -> Result<Vec<ProgressEvent>, DomainError> {
    let client = pool.get().await.map_err(DomainError::internal)?;
    let rows = client
        .query(
            "SELECT progress_type, tool_name, details, recorded_at FROM loop_progress
             WHERE session_id = $1 ORDER BY recorded_at DESC, id DESC LIMIT $2",
            &[&session_id, &i64::from(limit)],
        )
        .await
        .map_err(DomainError::internal)?;
    rows.iter()
        .map(|row| {
            let kind: &str = row
                .try_get("progress_type")
                .map_err(DomainError::internal)?;
            let details: Option<&str> = row.try_get("details").map_err(DomainError::internal)?;
            let details = details
                .filter(|value| !value.is_empty())
                .map(serde_json::from_str)
                .transpose()
                .map_err(DomainError::internal)?
                .unwrap_or_else(|| json!({}));
            Ok(ProgressEvent {
                kind: ProgressKind::deserialize(StrDeserializer::<DecodeError>::new(kind))
                    .map_err(DomainError::internal)?,
                tool_name: row.try_get("tool_name").map_err(DomainError::internal)?,
                details,
                recorded_at: row.try_get("recorded_at").map_err(DomainError::internal)?,
            })
        })
        .collect()
}

pub fn is_stagnant(
    last_event: Option<&ProgressEvent>,
    progress_since: Option<DateTime<Utc>>,
    threshold_seconds: f64,
    awake_seconds_since: impl FnOnce(DateTime<Utc>) -> f64,
) -> bool {
    let baseline = last_event
        .map(|event| event.recorded_at)
        .into_iter()
        .chain(progress_since)
        .max();
    let Some(baseline) = baseline else {
        return false;
    };
    if last_event.is_some_and(|event| {
        event.recorded_at == baseline
            && event.kind == ProgressKind::ToolStarted
            && !event.is_passive_wait()
    }) {
        return false;
    }
    awake_seconds_since(baseline) > threshold_seconds
}

pub async fn prune_older_than(pool: &Pool, cutoff: DateTime<Utc>) -> Result<u64, DomainError> {
    pool.transaction(None, async |txn| {
        txn.execute(
            "DELETE FROM loop_progress WHERE recorded_at < $1",
            &[&cutoff],
        )
        .await
    })
    .await
    .map_err(DomainError::internal)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::context_reuse::support::{SESSION, with_fixture};
    use chrono::TimeDelta;
    use gobby_core::postgres::connect_readwrite_without_grant;
    use gobby_core::schema::SchemaRunner;

    async fn progress_rows_read(pool: &Pool) -> anyhow::Result<(i32, i64)> {
        let client = pool.get().await?;
        client
            .simple_query("SELECT pg_stat_force_next_flush()")
            .await?;
        let stats = client
            .query_one(
                "SELECT pg_backend_pid(), seq_tup_read + idx_tup_fetch FROM pg_stat_user_tables
                 WHERE schemaname = 'public' AND relname = 'loop_progress'",
                &[],
            )
            .await?;
        Ok((stats.try_get(0)?, stats.try_get(1)?))
    }

    #[test]
    fn records_tool_calls_without_reading_old_history() -> anyhow::Result<()> {
        with_fixture("active", async |pool, _| {
            // Reserve one slot of the two-connection fixture so the lookup
            // and statistics flush use the same PostgreSQL backend.
            let _reserved = pool.get().await?;
            let now = Utc::now();
            let tool_call = |at| classify_tool_call("Read", &json!({}), &json!("ok"), at);
            let old = tool_call(now - TimeDelta::days(6));
            let stored = record_event(&pool, SESSION, Some("old-call"), old).await?;
            let client = pool.get().await?;
            client
                .execute(
                    "INSERT INTO loop_progress (session_id, progress_type, details, recorded_at)
                     SELECT $1, $2, json_build_object('call_id', 'old-' || n)::text, $3
                     FROM generate_series(1, 8192) AS n",
                    &[&SESSION, &stored.kind.as_str(), &stored.recorded_at],
                )
                .await?;
            client.batch_execute("ANALYZE loop_progress").await?;
            drop(client);

            let (backend, before) = progress_rows_read(&pool).await?;
            record_event(&pool, SESSION, Some("new-call"), tool_call(now)).await?;
            let (after_backend, after) = progress_rows_read(&pool).await?;
            assert_eq!(
                backend, after_backend,
                "read sample changed PostgreSQL backends"
            );
            let rows_read = after - before;
            let replay = record_event(&pool, SESSION, Some("old-call"), tool_call(now)).await?;

            assert_eq!(replay.recorded_at, stored.recorded_at);
            eprintln!("recording a new call read {rows_read} loop_progress rows");
            assert!(
                (0..=32).contains(&rows_read),
                "recording a new call read {rows_read} loop_progress rows"
            );
            Ok(())
        })
    }

    async fn insert_progress_details(pool: &Pool) -> anyhow::Result<()> {
        let long_id = json!({"call_id": "x".repeat(8192)}).to_string();
        let details = [
            None,
            Some("broken JSON"),
            Some(r#"["call_id"]"#),
            Some(r#"{"call_id":12}"#),
            Some(r#"{"call_id":"first","call_id":"duplicate"}"#),
            Some(r#"{"call_id":"bad-surrogate","extra":"\ud800"}"#),
            Some(r#"{"call_id":"null\u0000byte"}"#),
            Some(long_id.as_str()),
        ];
        let client = pool.get().await?;
        for detail in details {
            client
                .execute(
                    "INSERT INTO loop_progress (session_id, progress_type, details, recorded_at)
                     VALUES ($1, 'file_read', $2, now() - interval '6 days')",
                    &[&SESSION, &detail],
                )
                .await?;
        }
        Ok(())
    }

    #[test]
    fn progress_call_index_upgrades_existing_rows_and_accepts_new_rows() -> anyhow::Result<()> {
        with_fixture("active", async |pool, url| {
            let setup_url = url.to_owned();
            tokio::task::spawn_blocking(move || {
                let mut client = connect_readwrite_without_grant(&setup_url)?;
                client.batch_execute(
                    "DROP INDEX IF EXISTS idx_loop_progress_call;
                     DELETE FROM schema_migrations WHERE version = 517;",
                )?;
                Ok::<_, anyhow::Error>(())
            })
            .await??;
            insert_progress_details(&pool).await?;
            let tool_call = |at| classify_tool_call("Read", &json!({}), &json!("ok"), at);
            let now = Utc::now();
            let stored = record_event(
                &pool,
                SESSION,
                Some("before-upgrade"),
                tool_call(now - TimeDelta::days(6)),
            )
            .await?;

            let url = url.to_owned();
            let report = tokio::task::spawn_blocking(move || {
                let mut client = connect_readwrite_without_grant(&url)?;
                let mut runner = SchemaRunner::new(&mut client, "public")?;
                let report = runner.apply()?;
                runner.verify()?;
                Ok::<_, anyhow::Error>(report)
            })
            .await??;
            assert_eq!(report.migrations_applied, 1);
            assert!(!report.baseline_applied);

            let replay =
                record_event(&pool, SESSION, Some("before-upgrade"), tool_call(now)).await?;
            assert_eq!(replay.recorded_at, stored.recorded_at);
            let replay = record_event(&pool, SESSION, Some("null\0byte"), tool_call(now)).await?;
            assert!(replay.recorded_at < now - TimeDelta::days(5));
            insert_progress_details(&pool).await?;
            let count: i64 = pool
                .get()
                .await?
                .query_one(
                    "SELECT count(*) FROM loop_progress WHERE session_id = $1",
                    &[&SESSION],
                )
                .await?
                .try_get(0)?;
            assert_eq!(
                count, 17,
                "both upgrade and new INSERTs must preserve all rows"
            );
            Ok(())
        })
    }

    fn kept(session_id: Uuid) -> bool {
        passive_waits().contains_key(&session_id)
    }

    /// One session has one lock while any write holds it or waits for it, also when the holder
    /// ends first or a waiter is cancelled. The entry outlives its writes only with a streak.
    #[tokio::test]
    async fn a_sessions_lock_lasts_while_it_is_used_or_counts() {
        let session_id = Uuid::from_u128(0x32000000000040008000000000000021);

        let holder = StreakUse::of(session_id);
        let mut held = holder.streak.lock().await;
        let waiter = StreakUse::of(session_id);
        assert!(Arc::ptr_eq(&holder.streak, &waiter.streak), "two locks");
        let cancelled = tokio::time::timeout(Duration::ZERO, waiter.streak.lock())
            .await
            .is_err();
        assert!(cancelled, "the waiter passed the holder");
        drop(waiter);
        assert!(kept(session_id), "a cancelled wait took the held lock away");

        let next = StreakUse::of(session_id);
        *held = 1;
        drop(held);
        drop(holder);
        assert!(kept(session_id), "the holder took its waiter's lock away");
        assert_eq!(*next.streak.lock().await, 1);
        drop(next);
        assert!(kept(session_id), "a streak was lost with its last write");

        let active = StreakUse::of(session_id);
        *active.streak.lock().await = 0;
        drop(active);
        assert!(!kept(session_id), "an entry without a streak stayed");
    }
}
