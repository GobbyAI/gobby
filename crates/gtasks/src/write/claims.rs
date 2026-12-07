//! Task claim writes (src/gobby/storage/tasks/_transitions.py:142-297).
//!
//! The public HTTP and MCP claim routes stay on Python. Two activation preconditions
//! hold them there: task 26195 (team claim refusals move into a rule) and the shared
//! edit-ledger contract (S8) for adopting a session's unclaimed edits
//! (src/gobby/workflows/task_claim_state.py:802-848). Until both land, the native claim
//! refuses a team-lineage claimant and a claimant with unadopted edits, writing nothing.

use gobby_core::postgres_pool::Pool;
use serde_json::Value;

use super::WriteError;

/// How the claim treats a current owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimMode<'a> {
    /// Claim only an unowned task, or one the claimant already holds.
    Guarded,
    /// Take the claim from any current owner.
    Force,
    /// Take the claim only from this owner (or re-claim one already held).
    ExpectedOwner(&'a str),
}

/// Which caller path the claim serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimPath {
    /// The HTTP claim route: no per-claimant claim lock.
    Http,
    /// The MCP claim tool and hand-off: the claimant's `agent_task_claim` lock first.
    Agent,
}

/// A claim of a resolved task by a resolved session.
#[derive(Debug, Clone)]
pub struct Claim<'a> {
    pub task_id: &'a str,
    pub session_id: &'a str,
    pub mode: ClaimMode<'a>,
    pub path: ClaimPath,
    /// The claim was handed over (`claim_handed` origin row).
    pub handed: bool,
}

/// Claim `claim.task_id` for `claim.session_id` and select it in the claimant's session
/// projection, in one fenced transaction. Returns the committed task row.
pub async fn claim_task(pool: &Pool, claim: &Claim<'_>) -> Result<Value, WriteError> {
    let _ = (pool, claim);
    Err(WriteError::NotImplemented("claim_task"))
}

/// Release the task's claim (the HTTP release route: no holder, authority or reason
/// guard) and the prior owner's projection of it. Returns the committed task row.
pub async fn release_task_claim(pool: &Pool, task_id: &str) -> Result<Value, WriteError> {
    let _ = (pool, task_id);
    Err(WriteError::NotImplemented("release_task_claim"))
}
