//! Session usage projections.

use std::collections::BTreeMap;

use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde::Serialize;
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

pub async fn usage_breakdown(
    _tx: &Transaction<'_>,
    _project: Option<Uuid>,
    days: u32,
) -> Result<UsageBreakdown, TransactionError> {
    Ok(UsageBreakdown {
        period_days: days,
        ..UsageBreakdown::default()
    })
}
