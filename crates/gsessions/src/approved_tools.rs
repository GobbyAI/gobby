//! The session's "approve always" tool set, `sessions.approved_tools_json`.
//!
//! Python's hold-open reads the set before the operator decides and later writes
//! `session_rules | {key}` (src/gobby/servers/routes/mcp/hook_hold_open.py:154-159, 185-190,
//! through `update_approved_tools`, src/gobby/storage/sessions/_session_metadata_update.py:77-87).
//! The native write takes the union under the row lock instead, so two approvals that overlap
//! both persist.

use std::collections::BTreeSet;

use chrono::Utc;
use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::Value;
use uuid::Uuid;

/// Add `key` to the session's approved tools, in the caller's transaction.
///
/// The stored array's string entries pass through `normalize` (Python's
/// `normalize_approved_tool_keys`): `Some` keeps the normalized key and `None` drops it. NULL,
/// any other root and non-string entries read as no entries. `key` is added as given, and the
/// sorted array is written with `updated_at`. An unknown session changes nothing.
pub async fn add_approved_tool_in(
    tx: &Transaction<'_>,
    session_id: Uuid,
    key: &str,
    normalize: &(dyn Fn(&str) -> Option<String> + Sync),
) -> Result<(), TransactionError> {
    let Some(row) = tx
        .query_opt(
            "SELECT approved_tools_json FROM sessions WHERE id = $1 FOR UPDATE",
            &[&session_id],
        )
        .await?
    else {
        return Ok(());
    };
    let stored: Option<Value> = row.try_get(0)?;
    let mut approved: BTreeSet<String> = match stored {
        Some(Value::Array(entries)) => entries
            .iter()
            .filter_map(Value::as_str)
            .filter_map(normalize)
            .collect(),
        _ => BTreeSet::new(),
    };
    approved.insert(key.to_string());
    let approved = Value::Array(approved.into_iter().map(Value::String).collect());
    tx.execute(
        "UPDATE sessions SET approved_tools_json = $2, updated_at = $3 WHERE id = $1",
        &[&session_id, &approved, &Utc::now()],
    )
    .await?;
    Ok(())
}
