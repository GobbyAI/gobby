//! Writes to the usage ledger, ported from Python's `TokenEventStore.record_batch`
//! (storage/token_events.py) and `ReportedUsageStore` (storage/reported_usage.py), and to the
//! session's own totals (storage/sessions/_usage.py).

use std::collections::HashSet;
use std::sync::LazyLock;

use chrono::{DateTime, Utc};
use gobby_core::admission::py_strip;
use gobby_core::postgres_pool::{Transaction, TransactionError};
use regex::Regex;
use serde_json::{Map, Value};
use tokio_postgres::Row;
use uuid::Uuid;

use crate::hook_rows::{HookContextUsage, HookUsage};
use crate::transcripts::protocol::TokenUsage;

const BATCH: usize = 500;

static TRAILING_AUTH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\([^)]*\)$").expect("valid pattern"));
static TRAILING_DATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-(?:19|20)\d{6}$").expect("valid pattern"));
static TRAILING_PREVIEW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"-(?:preview(?:-\d{2}-\d{2})?|experimental|exp|latest)$").expect("valid pattern")
});

/// One usage-bearing call of a session.
#[derive(Clone, Debug, PartialEq)]
pub struct TokenEvent {
    pub session_id: Uuid,
    pub project_id: Option<Uuid>,
    /// An event without one never conflicts with another.
    pub message_id: Option<String>,
    pub source: String,
    pub origin: String,
    pub model: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_read_tokens: i64,
    pub context_window: Option<i32>,
    /// In whole seconds, as `event_timestamp` reads it from a transcript.
    pub event_at: DateTime<Utc>,
    pub metadata: Option<Value>,
    /// None when the provider does not state a call count.
    pub api_calls: Option<i32>,
}

/// One provider-reported run total. A reading is cumulative, so the newest one stands.
#[derive(Clone, Debug, PartialEq)]
pub struct ReportedRun {
    pub run_key: String,
    pub source: String,
    /// The unit and the exact decimal amount, or None when the provider states no cost.
    pub cost: Option<(&'static str, String)>,
    pub cost_complete: bool,
    pub api_duration_ms: Option<i64>,
    pub wall_duration_ms: Option<i64>,
    pub started_at: DateTime<Utc>,
    pub observed_at: DateTime<Utc>,
    pub model_usage: Map<String, Value>,
}

/// Keeps the retention job out until the transaction ends, so it never archives a row that
/// is being replaced.
pub(crate) async fn hold_ledger(tx: &Transaction<'_>) -> Result<(), TransactionError> {
    tx.execute(
        "SELECT pg_advisory_xact_lock_shared(hashtext('hub-retention:token-events'))",
        &[],
    )
    .await
    .map(drop)
}

/// Deletes what a transcript replaces: its own earlier events and synthetic ones. Rows older
/// than `cutoff` belong to the retention job.
pub(crate) async fn delete_replaced(
    tx: &Transaction<'_>,
    session_id: Uuid,
    cutoff: DateTime<Utc>,
) -> Result<(), TransactionError> {
    hold_ledger(tx).await?;
    tx.execute(
        "DELETE FROM token_events WHERE session_id = $1 AND origin IN ('backfill', 'transcript')
             AND event_at >= $2",
        &[&session_id, &cutoff],
    )
    .await
    .map(drop)
}

/// The session's lifetime usage, archived rows included.
pub(crate) async fn session_totals(
    tx: &Transaction<'_>,
    session_id: Uuid,
) -> Result<TokenUsage, TransactionError> {
    let row = tx
        .query_one(
            "SELECT COALESCE(SUM(input_tokens), 0)::bigint, COALESCE(SUM(output_tokens), 0)::bigint,
                 COALESCE(SUM(cache_creation_tokens), 0)::bigint,
                 COALESCE(SUM(cache_read_tokens), 0)::bigint
             FROM (SELECT input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens
                       FROM token_events WHERE session_id = $1
                   UNION ALL
                   SELECT input_tokens, output_tokens, cache_creation_tokens, cache_read_tokens
                       FROM token_event_retention_totals WHERE session_id = $1) AS lifetime",
            &[&session_id],
        )
        .await?;
    Ok(TokenUsage {
        input_tokens: row.try_get(0)?,
        output_tokens: row.try_get(1)?,
        cache_creation_tokens: row.try_get(2)?,
        cache_read_tokens: row.try_get(3)?,
    })
}

/// Inserts the events no older than `cutoff` and returns one flag per event, in input
/// order: whether it inserted a row.
pub async fn record_batch(
    tx: &Transaction<'_>,
    events: &[TokenEvent],
    cutoff: DateTime<Utc>,
) -> Result<Vec<bool>, TransactionError> {
    const CONFLICT: &str = "ON CONFLICT (session_id, message_id) WHERE message_id IS NOT NULL
                            DO NOTHING RETURNING session_id, message_id";
    hold_ledger(tx).await?;
    let mut flags = Vec::with_capacity(events.len());
    for chunk in events.chunks(BATCH) {
        let kept: Vec<_> = chunk.iter().filter(|e| e.event_at >= cutoff).collect();
        let rows = insert_events(tx, &kept, CONFLICT).await?;
        let mut inserted = HashSet::new();
        for row in rows {
            inserted.insert((row.try_get(0)?, row.try_get::<_, Option<String>>(1)?));
        }
        // Taking the key leaves a repeat in the same statement with nothing to find.
        flags.extend(chunk.iter().map(|e| {
            e.event_at >= cutoff
                && (e.message_id.is_none()
                    || inserted.remove(&(e.session_id, e.message_id.clone())))
        }));
    }
    Ok(flags)
}

/// Update the keyed events selected by audit while it holds the retention lock.
pub(crate) async fn repair_keyed_events(
    tx: &Transaction<'_>,
    events: &[&TokenEvent],
) -> Result<(), TransactionError> {
    const CONFLICT: &str = "ON CONFLICT (session_id, message_id) WHERE message_id IS NOT NULL
        DO UPDATE SET model = excluded.model, model_family = excluded.model_family,
            input_tokens = excluded.input_tokens, output_tokens = excluded.output_tokens,
            cache_creation_tokens = excluded.cache_creation_tokens,
            cache_read_tokens = excluded.cache_read_tokens,
            api_calls = excluded.api_calls, event_at = excluded.event_at";
    for batch in events.chunks(BATCH) {
        insert_events(tx, batch, CONFLICT).await?;
    }
    Ok(())
}

async fn insert_events(
    tx: &Transaction<'_>,
    events: &[&TokenEvent],
    conflict: &'static str,
) -> Result<Vec<Row>, TransactionError> {
    let sql = format!(
        "INSERT INTO token_events (session_id, project_id, message_id, source, origin,
             model, model_family, input_tokens, output_tokens, cache_creation_tokens,
             cache_read_tokens, context_window, event_at, metadata, api_calls)
         SELECT * FROM unnest($1::uuid[], $2::uuid[], $3::text[], $4::text[], $5::text[],
             $6::text[], $7::text[], $8::bigint[], $9::bigint[], $10::bigint[],
             $11::bigint[], $12::int[], $13::timestamptz[], $14::jsonb[], $15::int[])
         {conflict}"
    );
    macro_rules! column {
        ($value:expr) => {
            &events.iter().copied().map($value).collect::<Vec<_>>()
        };
    }
    tx.query(
        &sql,
        &[
            column!(|e: &TokenEvent| e.session_id),
            column!(|e: &TokenEvent| e.project_id),
            column!(|e: &TokenEvent| e.message_id.clone()),
            column!(|e: &TokenEvent| e.source.clone()),
            column!(|e: &TokenEvent| e.origin.clone()),
            column!(|e: &TokenEvent| e.model.clone()),
            column!(|e: &TokenEvent| e.model.as_deref().and_then(model_family)),
            column!(|e: &TokenEvent| e.input_tokens),
            column!(|e: &TokenEvent| e.output_tokens),
            column!(|e: &TokenEvent| e.cache_creation_tokens),
            column!(|e: &TokenEvent| e.cache_read_tokens),
            column!(|e: &TokenEvent| e.context_window),
            column!(|e: &TokenEvent| e.event_at),
            column!(|e: &TokenEvent| e.metadata.clone()),
            column!(|e: &TokenEvent| e.api_calls),
        ],
    )
    .await
}

/// Writes each run unless its row already holds an equal or newer reading.
pub async fn upsert_runs(
    tx: &Transaction<'_>,
    session_id: Uuid,
    runs: &[ReportedRun],
) -> Result<(), TransactionError> {
    hold_ledger(tx).await?;
    for run in runs {
        let (unit, amount) = run
            .cost
            .as_ref()
            .map(|(unit, amount)| (*unit, amount))
            .unzip();
        tx.execute(
            "INSERT INTO session_reported_usage (session_id, run_key, source, cost_unit,
                 cost_amount, cost_complete, api_duration_ms, wall_duration_ms, started_at,
                 observed_at, model_usage)
             VALUES ($1, $2, $3, $4, $5::text::numeric, $6, $7, $8, $9, $10, $11)
             ON CONFLICT (session_id, run_key) DO UPDATE SET source = excluded.source,
                 cost_unit = excluded.cost_unit, cost_amount = excluded.cost_amount,
                 cost_complete = excluded.cost_complete,
                 api_duration_ms = excluded.api_duration_ms,
                 wall_duration_ms = excluded.wall_duration_ms,
                 started_at = excluded.started_at, observed_at = excluded.observed_at,
                 model_usage = excluded.model_usage
             WHERE session_reported_usage.observed_at < excluded.observed_at",
            &[
                &session_id,
                &run.run_key,
                &run.source,
                &unit,
                &amount,
                &run.cost_complete,
                &run.api_duration_ms,
                &run.wall_duration_ms,
                &run.started_at,
                &run.observed_at,
                &Value::Object(run.model_usage.clone()),
            ],
        )
        .await?;
    }
    Ok(())
}

/// The number of rows changed, which is zero for totals with a negative count.
pub(crate) async fn write_session_usage(
    tx: &Transaction<'_>,
    session_id: Uuid,
    usage: &HookUsage<'_>,
) -> Result<u64, TransactionError> {
    write_session_usage_in(
        tx,
        session_id,
        Some(usage),
        usage.context_window,
        usage.model,
    )
    .await
}

/// Write supplied absolute counters and metadata. An omitted counter set preserves every counter.
pub async fn write_session_usage_in(
    tx: &Transaction<'_>,
    session_id: Uuid,
    usage: Option<&HookUsage<'_>>,
    context_window: Option<i32>,
    model: Option<&str>,
) -> Result<u64, TransactionError> {
    if usage.is_none() && context_window.is_none() && model.is_none() {
        return Ok(0);
    }
    if usage.is_some_and(|usage| {
        [
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_creation_tokens,
            usage.cache_read_tokens,
        ]
        .into_iter()
        .any(|count| count < 0)
    }) {
        tracing::warn!(%session_id, "Rejected absolute usage update with negative token counts");
        return Ok(0);
    }
    tx.execute(
        "UPDATE sessions SET usage_input_tokens = COALESCE($2, usage_input_tokens),
             usage_output_tokens = COALESCE($3, usage_output_tokens),
             usage_cache_creation_tokens = COALESCE($4, usage_cache_creation_tokens),
             usage_cache_read_tokens = COALESCE($5, usage_cache_read_tokens),
             context_window = COALESCE($6, context_window), model = COALESCE($7, model),
             updated_at = CURRENT_TIMESTAMP WHERE id = $1",
        &[
            &session_id,
            &usage.map(|usage| usage.input_tokens),
            &usage.map(|usage| usage.output_tokens),
            &usage.map(|usage| usage.cache_creation_tokens),
            &usage.map(|usage| usage.cache_read_tokens),
            &context_window,
            &model,
        ],
    )
    .await
}

pub(crate) async fn write_context_usage(
    tx: &Transaction<'_>,
    session_id: Uuid,
    usage: &HookContextUsage<'_>,
) -> Result<u64, TransactionError> {
    tx.execute(
        "UPDATE sessions SET context_window = COALESCE($2, context_window),
             context_used_tokens = $3, context_usage_ratio = $4, context_usage_source = $5,
             context_usage_confidence = $6, context_usage_updated_at = $7,
             last_prompt_input_tokens = $8, last_prompt_uncached_input_tokens = $9,
             last_prompt_cache_read_tokens = $10, last_prompt_cache_creation_tokens = $11,
             last_completion_output_tokens = $12, model = COALESCE($13, model),
             updated_at = CURRENT_TIMESTAMP WHERE id = $1",
        &[
            &session_id,
            &usage.context_window,
            &usage.context_used_tokens,
            &usage.context_usage_ratio,
            &usage.source,
            &usage.confidence,
            &usage.timestamp,
            &usage.raw_prompt_footprint,
            &usage.uncached_prompt_tokens,
            &usage.cache_read_tokens,
            &usage.cache_creation_tokens,
            &usage.output_tokens,
            &usage.model,
        ],
    )
    .await
}

/// Python's `normalize_model` (sessions/model_family.py): `claude-opus-4-6` for
/// `anthropic/claude-opus-4-6-20260101`.
pub(crate) fn model_family(model: &str) -> Option<String> {
    let model = py_strip(model).to_lowercase();
    let bare = match model.split_once('/') {
        Some((
            "anthropic" | "openai" | "google" | "google-ai-studio" | "vertex" | "vertex-ai",
            bare,
        )) if !bare.is_empty() => bare,
        _ => &model,
    };
    let mut family = py_strip(&TRAILING_AUTH.replace(bare, "")).to_owned();
    loop {
        let undated = TRAILING_DATE.replace(&family, "");
        let shorter = TRAILING_PREVIEW.replace(&undated, "").into_owned();
        if shorter == family {
            break;
        }
        family = shorter;
    }
    let family = family.trim_end_matches('-');
    (!family.is_empty()).then(|| family.to_owned())
}
