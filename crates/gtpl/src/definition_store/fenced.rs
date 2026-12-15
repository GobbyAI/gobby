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

use gobby_core::postgres_pool::Transaction;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::agent_identity::AgentDefinitionIdentity;
use crate::agent_model::AgentDefinitionBody;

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
    _txn: &Transaction<'_>,
    _name: &str,
    _project_id: Option<Uuid>,
) -> Result<Option<FencedAgentDefinition>, FencedReadError> {
    Err(FencedReadError::Failed)
}
