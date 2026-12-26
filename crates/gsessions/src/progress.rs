//! Stored autonomous loop progress.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, TransactionError};
use serde::Deserialize;
use serde::de::value::{Error as DecodeError, StrDeserializer};
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tokio_postgres::Row;
use uuid::Uuid;

#[path = "progress_classify.rs"]
mod classify;
pub mod hook_tools;
pub use classify::{classify_tool_call, classify_tool_start};

// As in the Python tracker, an event and its in-process streak transition are
// serialized together. Persisted history is not a streak after a restart.
static PASSIVE_WAITS: Mutex<BTreeMap<Uuid, u64>> = Mutex::const_new(BTreeMap::new());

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
/// The check and the insert are one transaction under `PASSIVE_WAITS`, which serializes the
/// daemon's writers; a second concurrent writer on the hub would void the once-only guarantee.
pub async fn record_event(
    pool: &Pool,
    session_id: Uuid,
    call_id: Option<&str>,
    mut event: ProgressEvent,
) -> Result<ProgressEvent, DomainError> {
    let mut streaks = PASSIVE_WAITS.lock().await;
    let call_id = call_id.filter(|id| !id.is_empty());
    if let Some(id) = call_id {
        event.details["call_id"] = json!(id);
    }
    let passive = event.is_passive_wait();
    let completed = event.kind != ProgressKind::ToolStarted;
    let streak = passive
        .then(|| streaks.get(&session_id).copied().unwrap_or_default() + u64::from(completed));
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

    let (row, inserted) = pool
        .transaction(None, async |txn| {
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
        })
        .await
        .map_err(DomainError::internal)?;
    event.recorded_at = row.try_get("recorded_at").map_err(DomainError::internal)?;
    if !inserted {
        return Ok(event);
    }
    event.details = stored;

    match streak {
        Some(count) if completed => {
            streaks.insert(session_id, count);
        }
        None => {
            streaks.remove(&session_id);
        }
        Some(_) => {}
    }
    Ok(event)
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
#[path = "../tests/support/mod.rs"]
pub mod test_support;

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;
    use gobby_core::postgres::connect_readwrite_without_grant;
    use gobby_core::schema::SchemaRunner;
    use test_support::{SESSION, with_fixture};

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
}
