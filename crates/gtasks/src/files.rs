//! Affected-file, overlap and artifact reads.
//!
//! Ports `get_affected_files` and `find_file_overlaps`
//! (`mcp_proxy/tools/tasks/_affected_files.py:250-310`, `storage/task_affected_files.py:120-200`)
//! and `get_artifacts` (`mcp_proxy/tools/tasks/_artifacts.py:47-51,293-299`).

use serde_json::{Value, json};
use tokio_postgres::{Client, Error};

/// Return `{"task_id", "count", "files"}` with files ordered by path.
pub async fn get_affected_files(client: &Client, task_id: &str) -> Result<Value, Error> {
    let _ = (client, task_id);
    Ok(json!({}))
}

/// Return `{"task_count", "overlapping_pairs", "overlaps"}` for resolved task ids.
pub async fn find_file_overlaps(client: &Client, task_ids: &[&str]) -> Result<Value, Error> {
    let _ = (client, task_ids);
    Ok(json!({}))
}

/// Return the stored artifact fields, or `{}` when the task has no artifact row.
pub async fn get_artifacts(client: &Client, task_id: &str) -> Result<Value, Error> {
    let _ = (client, task_id);
    Ok(json!(null))
}
