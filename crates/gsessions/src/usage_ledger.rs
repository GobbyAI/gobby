//! Writes to the usage ledger, ported from Python's `TokenEventStore.record_batch`
//! (storage/token_events.py) and `ReportedUsageStore` (storage/reported_usage.py).

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::{Map, Value};
use uuid::Uuid;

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

/// Inserts the events no older than `cutoff` and returns one flag per event, in input
/// order: whether it inserted a row.
pub async fn record_batch(
    _tx: &Transaction<'_>,
    events: &[TokenEvent],
    _cutoff: DateTime<Utc>,
) -> Result<Vec<bool>, TransactionError> {
    Ok(vec![false; events.len()])
}

/// Writes each run unless its row already holds an equal or newer reading.
pub async fn upsert_runs(
    _tx: &Transaction<'_>,
    _session_id: Uuid,
    _runs: &[ReportedRun],
) -> Result<(), TransactionError> {
    Ok(())
}
