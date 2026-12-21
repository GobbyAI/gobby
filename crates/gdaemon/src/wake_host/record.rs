//! The wake record: `live_wake_sent_at`, the debounce stamp a delivered wake leaves.

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::Pool;
use gobby_core::session_variables::{SessionVariableError, merge_variables_in};
use gobby_terminals::ws_protocol::isoformat;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::TARGET;

/// `LIVE_WAKE_SENT_AT_VARIABLE` (wake.py:74); state.rs reads the same key.
const SENT_AT: &str = "live_wake_sent_at";

/// Python's `_record_live_wake` (wake.py:979-986): `live_wake_sent_at = sent_at.isoformat()`.
/// The wake is already delivered and the seam returns nothing, so a failed write is logged.
pub(super) async fn record_wake(pool: &Pool, session: Uuid, sent_at: DateTime<Utc>) {
    let updates = Map::from_iter([(SENT_AT.to_owned(), Value::String(isoformat(&sent_at)))]);
    let written: Result<(), SessionVariableError> = pool
        .transaction(None, async |txn| {
            merge_variables_in(txn, session, &updates).await
        })
        .await;
    if let Err(error) = written {
        tracing::warn!(target: TARGET, %session, %error, "live wake record not written");
    }
}
