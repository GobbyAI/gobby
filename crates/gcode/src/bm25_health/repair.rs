//! Targeted BM25 recovery: the port of `repair_bm25_indexes`
//! (src/gobby/code_index/bm25_health.py:72-139). Dormant: nothing calls it until the
//! code-index family's start hook and the repair verb are activated.

use std::collections::BTreeMap;
use std::time::Duration;

use gobby_core::write_fence::{StaleAuthority, WriteFence};
use postgres::Client;

use super::{Bm25Health, unavailable};

/// The advisory lock one repair holds, keyed as Python keys it.
pub const REPAIR_LOCK_NAME: &str = "gobby:code-index-bm25-repair";

/// Python's `lock_poll_seconds` default.
pub const DEFAULT_LOCK_POLL: Duration = Duration::from_millis(250);

/// What one repair runs under.
pub struct RepairOptions<'a> {
    /// The statement timeout and the lock wait (Python's `timeout_seconds`).
    pub timeout: Duration,
    /// The pause between lock attempts (Python's `lock_poll_seconds`).
    pub lock_poll: Duration,
    /// The lease's write fence; each REINDEX runs in its own guarded transaction when set.
    pub fence: Option<&'a WriteFence>,
}

/// Why one REINDEX did not run.
#[derive(Debug)]
pub(super) enum ReindexError {
    /// The fence refused: the whole repair stops, as Python's `StaleDeploymentAuthority` does.
    Stale(StaleAuthority),
    /// PostgreSQL refused the statement; the text Python records for it.
    Failed(String),
}

/// Verify the required BM25 indexes and rebuild only the damaged ones.
pub fn repair(
    _database_url: &str,
    _options: &RepairOptions<'_>,
) -> Result<Bm25Health, StaleAuthority> {
    Ok(unavailable("BM25 repair is not built"))
}

/// `REINDEX INDEX` for one `schema.index` name, each part quoted as an identifier.
pub(super) fn reindex_statement(_name: &str) -> String {
    String::new()
}

/// Rebuild one index, in a guarded transaction when the repair carries a fence.
pub(super) fn reindex(
    _conn: &mut Client,
    _name: &str,
    _fence: Option<&WriteFence>,
) -> Result<(), ReindexError> {
    Ok(())
}

/// Mark what the rebuild changed on the status read after it.
pub(super) fn settle(
    after: Bm25Health,
    _damaged: &[String],
    _rebuild_errors: &BTreeMap<String, String>,
) -> Bm25Health {
    after
}

/// Append `error` to every index that is not healthy (`_with_status_error`).
pub(super) fn with_status_error(status: Bm25Health, _error: &str) -> Bm25Health {
    status
}

/// The text Python appends when the lock wait runs out.
pub(super) fn lock_timeout_error(_timeout: Duration) -> String {
    String::new()
}
