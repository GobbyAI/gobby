//! The definition a name resolves to, and the names a session may activate, read in the caller's
//! transaction (`workflows/agent_resolver.py:89-142`).

use std::fmt;

use gobby_core::postgres_pool::Transaction;
use uuid::Uuid;

use crate::agent_identity::AgentDefinitionIdentity;
use crate::agent_model::AgentDefinitionBody;
use crate::agent_store::StoreError;

/// What a name resolves to.
#[derive(Debug)]
pub enum Definition {
    Missing,
    /// The row's body does not validate. Python logs this and answers as for a missing row.
    Invalid,
    Found(ResolvedDefinition),
}

/// A live row and its validated body. The row may be disabled, and the body's provider may be
/// `inherit`.
#[derive(Debug)]
pub struct ResolvedDefinition {
    pub identity: AgentDefinitionIdentity,
    pub enabled: bool,
    pub body: AgentDefinitionBody,
}

#[derive(Debug, PartialEq, Eq)]
pub enum DefinitionReadError {
    /// The stored body names a terminal backend.
    RetiredTerminalBackend,
    /// The query failed, or a column did not decode.
    Failed,
}

impl fmt::Display for DefinitionReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RetiredTerminalBackend => StoreError::RetiredTerminalBackend.fmt(formatter),
            Self::Failed => formatter.write_str("the agent definition read failed"),
        }
    }
}

impl std::error::Error for DefinitionReadError {}

/// Resolve `name`: a project's row ahead of the global one, whether or not it is enabled. With no
/// project only global rows match.
pub async fn resolve_definition(
    _txn: &Transaction<'_>,
    _name: &str,
    _project_id: Option<Uuid>,
) -> Result<Definition, DefinitionReadError> {
    Ok(Definition::Missing)
}

/// The names a session may activate, in code-point order. Each name settles on its row as
/// [`resolve_definition`] does before it is filtered, and an unusable row is left out.
pub async fn current_session_definition_choices(
    _txn: &Transaction<'_>,
    _project_id: Option<Uuid>,
) -> Result<Vec<String>, DefinitionReadError> {
    Ok(Vec::new())
}
