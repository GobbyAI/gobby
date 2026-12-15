//! The enabled definition a name resolves to, read in the caller's transaction behind locks that
//! hold the answer until that transaction ends.
//!
//! Both definition tables are locked in SHARE mode before the name is resolved, parent then
//! child. SHARE conflicts with the lock each INSERT, UPDATE and DELETE takes, so no row the
//! answer rests on can change, appear or disappear until the caller commits or rolls back: a
//! project row that would shadow the answer, a step workflow the answer has none of, a restore,
//! a move or a sync. The selected row is then held FOR KEY SHARE, which a reference to it needs
//! and which an editor's FOR UPDATE refuses. Every lock is taken NOWAIT, so the read never waits
//! on a writer, whatever order that writer locks the tables in: contention answers Busy at once,
//! after which PostgreSQL has aborted the transaction and the caller rolls it back.
//!
//! Only a READ COMMITTED transaction is read, because each of its statements takes a fresh
//! snapshot, which then postdates the locks. Any other isolation may hold a snapshot from before
//! them, so it fails.

use std::fmt;

use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::{Map, Value};
use tokio_postgres::error::SqlState;
use uuid::Uuid;

use super::{StoredRow, resolved};
use crate::agent_identity::AgentDefinitionIdentity;
use crate::agent_model::{AgentDefinitionBody, InputMode};

/// The live, enabled row a name resolves to.
#[derive(Debug)]
pub struct FencedAgentDefinition {
    pub identity: AgentDefinitionIdentity,
    /// The row's body under the row's own name, validated as `enabled_definition` validates it.
    pub body: AgentDefinitionBody,
    /// The stored body with its step workflow read back into it, as the row holds it.
    pub hydrated: Map<String, Value>,
}

/// Why a fenced read yields no definition. Each fails closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FencedReadError {
    /// A lock was not granted at once. The transaction is aborted.
    Busy,
    /// The query failed, or a column did not decode.
    Failed,
    /// The row's whole body, step workflow included, is not a valid definition.
    Invalid,
}

impl fmt::Display for FencedReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Busy => "agent definitions are being written",
            Self::Failed => "agent definition read failed",
            Self::Invalid => "agent definition is invalid",
        })
    }
}

impl std::error::Error for FencedReadError {}

/// The live row `name` resolves to (a project's row ahead of the global one; with no project
/// only a global row), held until the caller's transaction ends. `None` when no row answers or
/// the row is disabled.
pub async fn read_enabled_agent_definition_fenced(
    txn: &Transaction<'_>,
    name: &str,
    project_id: Option<Uuid>,
) -> Result<Option<FencedAgentDefinition>, FencedReadError> {
    let isolation: String = txn
        .query_one("SELECT current_setting('transaction_isolation')", &[])
        .await
        .map_err(refused)?
        .try_get(0)
        .map_err(|_| FencedReadError::Failed)?;
    if isolation != "read committed" {
        return Err(FencedReadError::Failed);
    }
    for lock in [
        "LOCK TABLE agent_definitions IN SHARE MODE NOWAIT",
        "LOCK TABLE agent_step_workflows IN SHARE MODE NOWAIT",
    ] {
        txn.execute(lock, &[]).await.map_err(refused)?;
    }
    let Some(row) = resolved(txn, Some(name), project_id)
        .await
        .map_err(|_| FencedReadError::Failed)?
        .pop()
        .filter(|row| row.enabled)
    else {
        return Ok(None);
    };
    txn.query_opt(
        "SELECT 1 FROM agent_definitions WHERE id = $1::text::uuid FOR KEY SHARE NOWAIT",
        &[&row.id],
    )
    .await
    .map_err(refused)?;
    let StoredRow {
        id,
        project_id,
        name,
        body: hydrated,
        step_workflow_id,
        ..
    } = row;
    let mut named = hydrated.clone();
    named.insert("name".to_owned(), Value::String(name.clone()));
    let body = AgentDefinitionBody::validate(Value::Object(named), InputMode::IgnoreExtras)
        .map_err(|_| FencedReadError::Invalid)?;
    Ok(Some(FencedAgentDefinition {
        identity: AgentDefinitionIdentity {
            id,
            name,
            project_id,
            step_workflow_id,
        },
        body,
        hydrated,
    }))
}

/// A lock not granted at once is Busy; any other failure is Failed.
fn refused(error: TransactionError) -> FencedReadError {
    match error {
        TransactionError::Server(error) if error.code() == Some(&SqlState::LOCK_NOT_AVAILABLE) => {
            FencedReadError::Busy
        }
        _ => FencedReadError::Failed,
    }
}
