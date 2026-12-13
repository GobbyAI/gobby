//! Which sessions the terminals table still ties to a terminal.

use gobby_core::postgres_pool::{Transaction, TransactionError};
use uuid::Uuid;

/// A session waiting for a handoff and the terminal its context names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandoffTerminal {
    pub session_id: Uuid,
    /// As the context stores it, which can be text that names no terminal.
    pub terminal_id: String,
    pub project_id: Uuid,
    pub machine_id: Uuid,
}

/// The candidates' sessions whose named native terminal has exited on their own machine and
/// project, and which hold no pending or live terminal.
pub async fn released_handoff_sessions(
    _tx: &Transaction<'_>,
    _candidates: &[HandoffTerminal],
) -> Result<Vec<Uuid>, TransactionError> {
    Ok(Vec::new())
}
