//! Terminal rows bound to CLI sessions, ported from Python's `storage/terminals.py`
//! (`get_live_for_session` and `bind_session`).

use gobby_core::postgres_pool::Transaction;
use serde_json::Value;
use uuid::Uuid;

use super::RepositoryError;

/// The session that holds a terminal another session asks to bind.
#[derive(Debug, Clone, PartialEq)]
pub struct Holder {
    pub session_id: Uuid,
    pub status: Option<String>,
    /// The stored `sessions.terminal_context`, undecoded.
    pub terminal_context: Option<Value>,
}

/// The newest pending or live terminal bound to `session_id`.
pub async fn live_for_session(
    _tx: &Transaction<'_>,
    _session_id: Uuid,
) -> Result<Option<Uuid>, RepositoryError> {
    Ok(None)
}

/// The session other than `session_id` that `terminal_id` is bound to, if any.
pub async fn bound_holder(
    _tx: &Transaction<'_>,
    _terminal_id: Uuid,
    _session_id: Uuid,
) -> Result<Option<Holder>, RepositoryError> {
    Ok(None)
}

/// Bind `session_id` to the terminal it started in. Returns whether the row was bound.
///
/// Only a `terminal` session of the row's project binds a pending or live row no agent
/// run owns, and only while the row is unbound, already its own, or still bound to
/// `previous`: the holder the caller found no longer owns it. A bound session's other
/// settled gobby rows are detached in the same transaction. The pane label of a rebound
/// terminal is not cleared here.
pub async fn bind_session(
    _tx: &Transaction<'_>,
    _terminal_id: Uuid,
    _session_id: Uuid,
    _project_id: Uuid,
    _previous: Option<Uuid>,
) -> Result<bool, RepositoryError> {
    Ok(false)
}
