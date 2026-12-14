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
    tx: &Transaction<'_>,
    candidates: &[HandoffTerminal],
) -> Result<Vec<Uuid>, TransactionError> {
    let column = |pick: fn(&HandoffTerminal) -> Uuid| candidates.iter().map(pick).collect();
    let sessions: Vec<Uuid> = column(|candidate| candidate.session_id);
    let projects: Vec<Uuid> = column(|candidate| candidate.project_id);
    let machines: Vec<Uuid> = column(|candidate| candidate.machine_id);
    let terminals: Vec<&str> = candidates
        .iter()
        .map(|candidate| candidate.terminal_id.as_str())
        .collect();
    // The terminal IDs compare as text, so one that is no UUID matches nothing.
    tx.query(
        "SELECT c.session_id
         FROM unnest($1::uuid[], $2::text[], $3::uuid[], $4::uuid[])
             AS c(session_id, terminal_id, project_id, machine_id)
         WHERE EXISTS (
                 SELECT 1 FROM terminals t
                 WHERE t.id::text = c.terminal_id AND t.project_id = c.project_id
                   AND t.machine_id = c.machine_id AND t.backend = 'native'
                   AND t.state = 'exited')
           AND NOT EXISTS (
                 SELECT 1 FROM terminals live
                 WHERE live.session_id = c.session_id AND live.state IN ('pending', 'live'))",
        &[&sessions, &terminals, &projects, &machines],
    )
    .await?
    .iter()
    .map(|row| Ok(row.try_get(0)?))
    .collect()
}
