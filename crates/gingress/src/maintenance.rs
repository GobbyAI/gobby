use std::path::Path;
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::Pool;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct DirectoryPrune {
    pub examined: usize,
    pub deleted: usize,
    pub truncated: bool,
}

pub fn prune_processed_markers(_dir: &Path, _now: SystemTime, _limit: usize) -> DirectoryPrune {
    DirectoryPrune::default()
}

pub fn prune_inbox_temps(_dir: &Path, _now: SystemTime, _limit: usize) -> DirectoryPrune {
    DirectoryPrune::default()
}

pub fn prune_quarantine(_dir: &Path, _now: SystemTime, _limit: usize) -> DirectoryPrune {
    DirectoryPrune::default()
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ReceiptPrune {
    pub deleted: u64,
    pub budgets_deleted: u64,
    pub truncated: bool,
}

pub async fn prune_hook_receipts(
    _pool: &Pool,
    _now: DateTime<Utc>,
    _limit: usize,
) -> anyhow::Result<ReceiptPrune> {
    Ok(ReceiptPrune::default())
}

pub async fn prune_thread_hosts(_pool: &Pool, _now: DateTime<Utc>) -> anyhow::Result<u64> {
    Ok(0)
}
