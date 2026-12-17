//! Dormant persistence for node-reported sandbox metadata.

use std::collections::BTreeMap;

use gobby_core::postgres_pool::{Pool, TransactionError};
use serde_json::Value;
use uuid::Uuid;

pub struct ReportedSandbox<'a> {
    pub run_id: &'a str,
    pub runtime_version: &'a str,
    pub policy_schema_version: u64,
    pub policy_hash: &'a str,
    pub violation_count: u64,
    pub violation_count_truncated: bool,
    pub denial_operations: &'a BTreeMap<String, u64>,
    pub recent_violations: Option<&'a [Value]>,
}

pub async fn apply_sandbox_records(
    _pool: &Pool,
    _machine: Uuid,
    _revision: u64,
    _entries: &[ReportedSandbox<'_>],
) -> Result<(), TransactionError> {
    Ok(())
}
