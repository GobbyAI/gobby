//! Fresh child sessions for agent spawn.
//!
//! Python's `create_child_session` registers the child and then merges its initial
//! variables. Here both run inside the caller's transaction, under an id the caller
//! chose. Unlike `register_session_in`, a fresh child never reuses, moves or overwrites
//! an existing row: a taken id or external identity is refused before anything is written.

use chrono::Utc;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::hub_identity::{system_session_external_id, system_session_id};
use gobby_core::postgres_pool::Transaction;
use gobby_core::project::PERSONAL_PROJECT_ID;
use gobby_core::session_variables::merge_variables_in;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::model::SessionRow;
use crate::mutate::{SessionLock, allocate_sequence};
use crate::store::session_row;

const TERMINAL: &str = "terminal";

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
        merge_variables_in(self.tx, self.row.id, variables)
            .await
            .map_err(DomainError::internal)
    }
}

/// Inserts the fresh child in the caller's transaction.
///
/// Refuses with `Missing` for an unregistered machine or a missing parent, and with
/// `Conflict` when the id or the external identity (external id, source, terminal type)
/// already exists in any project. A refusal writes nothing and leaves the transaction
/// usable.
///
/// The call takes the session registration lock, so a transaction creates at most one
/// fresh child and holds no session lock at or above that priority beforehand; the
/// transaction's lock order refuses a second call.
pub async fn create_fresh_child_in<'t, 'c>(
    tx: &'t Transaction<'c>,
    child: &FreshChild<'_>,
) -> Result<CreatedChild<'t, 'c>, DomainError> {
    let fallback = child.id.to_string();
    let external_id = child.external_id.unwrap_or(&fallback);
    // The machine row is locked before the registration lock, as native registration
    // takes it for its heartbeat and its system-session restore, so a fresh child and
    // a registration of the same identity cannot wait on each other. The lock writes
    // nothing, and it does not block the key-share locks of foreign-key checks.
    let machine = tx
        .query_opt(
            "SELECT 1 FROM machines WHERE id = $1 FOR NO KEY UPDATE",
            &[&child.machine_id],
        )
        .await
        .map_err(DomainError::internal)?;
    if machine.is_none() {
        return Err(DomainError::new(
            DomainErrorClass::Missing,
            format!(
                "Machine {} is not registered; run authenticated enrollment first",
                child.machine_id
            ),
        ));
    }
    tx.acquire_lock(&SessionLock::Registration {
        external_id,
        source: child.source,
        session_type: TERMINAL,
    })
    .await
    .map_err(DomainError::internal)?;
    // The machine's system session is restored when a child names it and its row is
    // gone; the daemon's start creates it, so this normally writes nothing.
    let system_parent = child.parent_session_id == system_session_id(child.machine_id);
    let parent_depth = match tx
        .query_opt(
            "SELECT agent_depth FROM sessions WHERE id = $1",
            &[&child.parent_session_id],
        )
        .await
        .map_err(DomainError::internal)?
    {
        Some(parent) => parent
            .try_get::<_, Option<i32>>(0)
            .map_err(DomainError::internal)?
            .unwrap_or(0),
        None if system_parent => 0,
        None => {
            return Err(DomainError::new(
                DomainErrorClass::Missing,
                format!("Parent session {} not found", child.parent_session_id),
            ));
        }
    };
    let taken = tx
        .query_opt(
            "SELECT 1 FROM sessions
             WHERE id = $1 OR (external_id = $2 AND source = $3 AND session_type = $4)",
            &[&child.id, &external_id, &child.source, &TERMINAL],
        )
        .await
        .map_err(DomainError::internal)?;
    if taken.is_some() {
        return Err(taken_identity(child.id));
    }
    let sequence = allocate_sequence(tx, child.project_id)
        .await
        .map_err(DomainError::internal)?;
    // Every write is one statement gated on the child's insert, so a refused child
    // leaves nothing in the caller's transaction. A writer outside the registration
    // lock can still take the id first; the insert then writes nothing and the child
    // is refused like any other taken identity. The parent reference is checked at the
    // end of the statement, after the system row it may name exists.
    let inserted: i64 = tx
        .query_one(
            "WITH child AS (
                 INSERT INTO sessions (id, external_id, machine_id, source, project_id,
                     git_branch, parent_session_id, agent_run_id, agent_depth,
                     spawned_by_agent_id, workflow_name, session_type, is_local,
                     sandbox_enabled, sandbox_policy_hash, workspace_path,
                     workspace_generation, reasoning_effort, status, seq_num, had_edits,
                     message_count, turn_count, tool_call_count)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15,
                     $16, CASE WHEN $16::text <> '' THEN 1 ELSE 0 END, $17, 'active', $18,
                     FALSE, 0, 0, 0)
                 ON CONFLICT DO NOTHING
                 RETURNING id
             ), system_parent AS (
                 INSERT INTO sessions
                     (id, external_id, machine_id, source, project_id, status, agent_depth)
                 SELECT $7, $19, $3, 'system', $20::text::uuid, 'active', 0
                 WHERE $21 AND EXISTS (SELECT 1 FROM child)
                 ON CONFLICT (id) DO NOTHING
             ), touch AS (
                 UPDATE machines SET last_seen = $22
                 WHERE id = $3 AND $22 >= last_seen + INTERVAL '5 minutes'
                     AND EXISTS (SELECT 1 FROM child)
             )
             SELECT count(*) FROM child",
            &[
                &child.id,
                &external_id,
                &child.machine_id,
                &child.source,
                &child.project_id,
                &child.git_branch,
                &child.parent_session_id,
                &child.agent_run_id,
                &(parent_depth + 1),
                &child.spawned_by_agent_id,
                &child.workflow_name,
                &TERMINAL,
                &child.is_local,
                &child.sandbox_enabled,
                &child.sandbox_policy_hash,
                &child.workspace_path,
                &child.reasoning_effort,
                &sequence,
                &system_session_external_id(child.machine_id),
                &PERSONAL_PROJECT_ID,
                &system_parent,
                &Utc::now(),
            ],
        )
        .await
        .map_err(DomainError::internal)?
        .try_get(0)
        .map_err(DomainError::internal)?;
    if inserted == 0 {
        return Err(taken_identity(child.id));
    }
    let row = session_row(tx, child.id)
        .await
        .map_err(DomainError::internal)?
        .ok_or_else(|| {
            DomainError::new(
                DomainErrorClass::Internal,
                "the fresh child session disappeared",
            )
        })?;
    Ok(CreatedChild { tx, row })
}

fn taken_identity(id: Uuid) -> DomainError {
    DomainError::new(
        DomainErrorClass::Conflict,
        format!("Session {id} or its external identity already exists"),
    )
}
