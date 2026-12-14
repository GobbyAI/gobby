//! What session expiry needs from the terminal family.

use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

/// A session waiting for a handoff whose context names a terminal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HandoffCandidate {
    pub session_id: Uuid,
    /// As the context stores it, which can be text that names no terminal.
    pub terminal_id: String,
    pub project_id: Uuid,
    pub machine_id: Uuid,
}

/// The terminal family's answer, read in the caller's transaction.
pub trait ReleasedTerminals: Send + Sync {
    /// The candidates' sessions whose terminal has exited and which hold no other terminal.
    fn released_handoff_sessions<'a>(
        &'a self,
        tx: &'a Transaction<'_>,
        candidates: &'a [HandoffCandidate],
    ) -> BoxFut<'a, Result<Vec<Uuid>, TransactionError>>;
}
