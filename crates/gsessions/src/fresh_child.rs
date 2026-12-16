//! Fresh child sessions for agent spawn.
//!
//! Python's `create_child_session` registers the child and then merges its initial
//! variables. Here both run inside the caller's transaction, under an id the caller
//! chose. Unlike `register_session_in`, a fresh child never reuses, moves or overwrites
//! an existing row: a taken id or external identity is refused before anything is written.

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Transaction;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::model::SessionRow;

/// The row Python's `create_child_session` stores for a spawned child.
///
/// The child's depth is the parent's plus one, as Python computes it; the caller owns
/// the maximum-depth policy.
pub struct FreshChild<'a> {
    pub id: Uuid,
    /// `None` stores the child's id, Python's fallback until the CLI reports its own.
    pub external_id: Option<&'a str>,
    pub machine_id: Uuid,
    pub source: &'a str,
    pub project_id: Uuid,
    pub parent_session_id: Uuid,
    pub agent_run_id: Option<Uuid>,
    pub git_branch: Option<&'a str>,
    pub spawned_by_agent_id: Option<&'a str>,
    pub workflow_name: Option<&'a str>,
    pub is_local: bool,
    pub sandbox_enabled: Option<bool>,
    pub sandbox_policy_hash: Option<&'a str>,
    pub workspace_path: Option<&'a str>,
    pub reasoning_effort: Option<&'a str>,
}

/// A child `create_fresh_child_in` inserted, bound to the transaction that inserted it.
pub struct CreatedChild<'t, 'c> {
    tx: &'t Transaction<'c>,
    row: SessionRow,
}

impl CreatedChild<'_, '_> {
    pub fn row(&self) -> &SessionRow {
        &self.row
    }

    pub fn into_row(self) -> SessionRow {
        self.row
    }

    /// Python's `merge_variables` for the new child: no defaults, and an empty map
    /// writes nothing. Only a child created in this transaction can be seeded, so the
    /// variable-authority checks that guard existing sessions are not bypassed.
    pub async fn seed_variables(&self, variables: &Map<String, Value>) -> Result<(), DomainError> {
        let _ = (self.tx, variables);
        Err(unimplemented_seam())
    }
}

/// Inserts the fresh child in the caller's transaction.
///
/// Refuses with `Missing` for an unregistered machine or a missing parent, and with
/// `Conflict` when the id or the external identity (external id, source, terminal type)
/// already exists in any project. A refusal writes nothing and leaves the transaction
/// usable.
pub async fn create_fresh_child_in<'t, 'c>(
    tx: &'t Transaction<'c>,
    child: &FreshChild<'_>,
) -> Result<CreatedChild<'t, 'c>, DomainError> {
    let _ = (tx, child);
    Err(unimplemented_seam())
}

fn unimplemented_seam() -> DomainError {
    DomainError::new(
        DomainErrorClass::Unavailable,
        "fresh child sessions are not implemented",
    )
}
