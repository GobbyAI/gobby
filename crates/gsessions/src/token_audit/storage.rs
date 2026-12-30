use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use uuid::Uuid;

use crate::transcripts::protocol::TokenUsage;
use crate::usage_ledger::{ReportedRun, TokenEvent};

pub(super) struct StoredEvent {
    pub id: i32,
    pub message_id: Option<String>,
    pub event_at: DateTime<Utc>,
    usage: TokenUsage,
    api_calls: Option<i32>,
}

impl StoredEvent {
    pub(super) fn differs(&self, event: &TokenEvent) -> bool {
        self.api_calls != event.api_calls
            || self.usage.input_tokens != event.input_tokens
            || self.usage.output_tokens != event.output_tokens
            || self.usage.cache_creation_tokens != event.cache_creation_tokens
            || self.usage.cache_read_tokens != event.cache_read_tokens
    }
}

pub(super) async fn events(
    tx: &Transaction<'_>,
    id: Uuid,
) -> Result<Vec<StoredEvent>, TransactionError> {
    tx.query(
        "SELECT id, message_id, event_at, api_calls,
             input_tokens::bigint AS input_tokens, output_tokens::bigint AS output_tokens,
             cache_creation_tokens::bigint AS cache_creation_tokens,
             cache_read_tokens::bigint AS cache_read_tokens
         FROM token_events WHERE session_id = $1",
        &[&id],
    )
    .await?
    .iter()
    .map(|row| {
        Ok(StoredEvent {
            id: row.try_get("id")?,
            message_id: row.try_get("message_id")?,
            event_at: row.try_get("event_at")?,
            api_calls: row.try_get("api_calls")?,
            usage: TokenUsage {
                input_tokens: row.try_get("input_tokens")?,
                output_tokens: row.try_get("output_tokens")?,
                cache_creation_tokens: row.try_get("cache_creation_tokens")?,
                cache_read_tokens: row.try_get("cache_read_tokens")?,
            },
        })
    })
    .collect()
}

pub(super) async fn runs(
    tx: &Transaction<'_>,
    id: Uuid,
) -> Result<HashMap<String, DateTime<Utc>>, TransactionError> {
    tx.query(
        "SELECT run_key, observed_at FROM session_reported_usage WHERE session_id = $1",
        &[&id],
    )
    .await?
    .iter()
    .map(|row| Ok((row.try_get(0)?, row.try_get(1)?)))
    .collect()
}

pub(super) async fn archived_keys(
    tx: &Transaction<'_>,
    id: Uuid,
) -> Result<HashSet<String>, TransactionError> {
    tx.query(
        "SELECT message_key FROM token_event_retention_totals WHERE session_id = $1",
        &[&id],
    )
    .await?
    .iter()
    .map(|row| row.try_get(0).map_err(TransactionError::from))
    .collect()
}

pub(super) async fn delete_events(
    tx: &Transaction<'_>,
    id: Uuid,
    rows: &[i32],
) -> Result<(), TransactionError> {
    if !rows.is_empty() {
        tx.execute(
            "DELETE FROM token_events WHERE session_id = $1 AND id = ANY($2)",
            &[&id, &rows],
        )
        .await?;
    }
    Ok(())
}

pub(super) async fn delete_runs(
    tx: &Transaction<'_>,
    id: Uuid,
    runs: &[(&String, &DateTime<Utc>)],
) -> Result<(), TransactionError> {
    if !runs.is_empty() {
        let (keys, observed): (Vec<&String>, Vec<&DateTime<Utc>>) = runs.iter().copied().unzip();
        tx.execute(
            "DELETE FROM session_reported_usage AS stored
             USING unnest($2::text[], $3::timestamptz[]) AS prior(run_key, observed_at)
             WHERE stored.session_id = $1 AND stored.run_key = prior.run_key
               AND stored.observed_at = prior.observed_at",
            &[&id, &keys, &observed],
        )
        .await?;
    }
    Ok(())
}

pub(super) async fn lock_repair_scope(
    tx: &Transaction<'_>,
    id: Uuid,
    project: Uuid,
    machine: Uuid,
) -> Result<bool, TransactionError> {
    Ok(tx
        .query_opt(
            "SELECT id FROM sessions WHERE id = $1 AND project_id = $2 AND machine_id = $3
             FOR NO KEY UPDATE SKIP LOCKED",
            &[&id, &project, &machine],
        )
        .await?
        .is_some())
}

pub(super) async fn machine_name(
    tx: &Transaction<'_>,
    id: Uuid,
) -> Result<String, TransactionError> {
    let row = tx
        .query_opt(
            "SELECT COALESCE(NULLIF(btrim(hostname), ''), id::text) FROM machines WHERE id = $1",
            &[&id],
        )
        .await?;
    match row {
        Some(row) => Ok(row.try_get(0)?),
        None => Ok(id.to_string()),
    }
}

pub(super) async fn run_summary(
    tx: &Transaction<'_>,
    runs: &[ReportedRun],
) -> Result<String, TransactionError> {
    let mut summary = format!("runs={}", runs.len());
    let (units, costs): (Vec<_>, Vec<_>) = runs
        .iter()
        .filter_map(|run| run.cost.as_ref())
        .map(|(unit, cost)| (*unit, cost.as_str()))
        .unzip();
    if !units.is_empty() {
        // Keep the provider amounts exact by summing numeric values in Postgres.
        for row in tx
            .query(
                "SELECT unit, SUM(amount::numeric)::text
             FROM unnest($1::text[], $2::text[]) AS costs(unit, amount)
             GROUP BY unit ORDER BY unit",
                &[&units, &costs],
            )
            .await?
        {
            let unit: &str = row.try_get(0)?;
            let amount: &str = row.try_get(1)?;
            let _ = write!(summary, " {unit}={amount}");
        }
    }
    Ok(summary)
}
