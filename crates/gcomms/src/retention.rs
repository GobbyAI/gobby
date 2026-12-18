//! Communications message retention: the two COMMS-1 steps of the `comms-message-cleanup`
//! row (`src/gobby/worker/periodic/messaging.py`, `_Comms.comms_messages` and
//! `_Comms.comms_message_attachment_files`).

use std::path::Path;

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use crate::store::StoreError;

/// Python's `_COMMS_CLEANUP_BATCH_LIMIT` (`src/gobby/runner_maintenance/messaging.py:15`).
pub const BATCH_LIMIT: i64 = 500;

/// Python's `COMMS_RETENTION_DAYS` (`src/gobby/worker/periodic/messaging.py:48`).
pub const RETENTION_DAYS: i64 = 30;

/// `LocalCommunicationsStore.delete_messages_before` (`src/gobby/storage/communications.py`).
pub async fn delete_messages_before(
    pool: &Pool,
    cutoff: DateTime<Utc>,
    limit: i64,
    machine_id: Uuid,
) -> Result<(u64, Vec<String>), StoreError> {
    let _ = (pool, cutoff, limit, machine_id);
    // RED stub (order 4868): no count Python can answer.
    Ok((u64::MAX, Vec::new()))
}

/// `AttachmentManager.delete_paths` (`src/gobby/communications/attachments.py`).
pub fn delete_paths(storage_dir: &Path, paths: &[String]) -> usize {
    let _ = (storage_dir, paths);
    // RED stub (order 4868): removes nothing.
    0
}
