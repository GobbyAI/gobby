//! Session usage projections.

use std::collections::BTreeMap;

use gobby_core::postgres_pool::{RowError, Transaction, TransactionError};
use serde::Serialize;
use tokio_postgres::Row;
use uuid::Uuid;

#[derive(Debug, Default, Serialize)]
pub struct UsageBucket {
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cache_creation_tokens: i64,
    pub cache_read_tokens: i64,
    pub session_count: i64,
}

#[derive(Debug, Default, Serialize)]
pub struct UsageBreakdown {
    pub total_input_tokens: i64,
    pub total_output_tokens: i64,
    pub total_cache_creation_tokens: i64,
    pub total_cache_read_tokens: i64,
    pub session_count: i64,
    pub usage_by_model: BTreeMap<String, UsageBucket>,
    pub usage_by_source: BTreeMap<String, UsageBucket>,
    pub period_days: u32,
}

/// Python's `TokenEventStore.get_breakdown` over the last `days` of event time. One
/// statement reads the totals and both groupings, so they cover the same events. A
/// missing or empty source or model family counts as `unknown`.
pub async fn usage_breakdown(
    tx: &Transaction<'_>,
    project: Option<Uuid>,
    days: u32,
) -> Result<UsageBreakdown, TransactionError> {
    let rows = tx
        .query(
            "SELECT GROUPING(source_key) = 0 AS by_source, GROUPING(family) = 0 AS by_family,
                    COALESCE(source_key, family) AS name,
                    COALESCE(SUM(input_tokens), 0)::bigint AS input_tokens,
                    COALESCE(SUM(output_tokens), 0)::bigint AS output_tokens,
                    COALESCE(SUM(cache_creation_tokens), 0)::bigint AS cache_creation_tokens,
                    COALESCE(SUM(cache_read_tokens), 0)::bigint AS cache_read_tokens,
                    COUNT(DISTINCT session_id) AS session_count
             FROM (SELECT *, COALESCE(NULLIF(source, ''), 'unknown') AS source_key,
                          COALESCE(NULLIF(model_family, ''), 'unknown') AS family
                   FROM token_events
                   WHERE event_at >= NOW() - ($1::double precision * INTERVAL '1 day')
                     AND ($2::uuid IS NULL OR project_id = $2)) AS events
             GROUP BY GROUPING SETS ((), (source_key), (family))",
            &[&f64::from(days), &project],
        )
        .await?;
    let mut usage = UsageBreakdown {
        period_days: days,
        ..UsageBreakdown::default()
    };
    for row in &rows {
        add_bucket(&mut usage, row)?;
    }
    Ok(usage)
}

fn add_bucket(usage: &mut UsageBreakdown, row: &Row) -> Result<(), RowError> {
    let bucket = UsageBucket {
        input_tokens: row.try_get("input_tokens")?,
        output_tokens: row.try_get("output_tokens")?,
        cache_creation_tokens: row.try_get("cache_creation_tokens")?,
        cache_read_tokens: row.try_get("cache_read_tokens")?,
        session_count: row.try_get("session_count")?,
    };
    if row.try_get("by_source")? {
        usage.usage_by_source.insert(row.try_get("name")?, bucket);
    } else if row.try_get("by_family")? {
        usage.usage_by_model.insert(row.try_get("name")?, bucket);
    } else {
        usage.total_input_tokens = bucket.input_tokens;
        usage.total_output_tokens = bucket.output_tokens;
        usage.total_cache_creation_tokens = bucket.cache_creation_tokens;
        usage.total_cache_read_tokens = bucket.cache_read_tokens;
        usage.session_count = bucket.session_count;
    }
    Ok(())
}
