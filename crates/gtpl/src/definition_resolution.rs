//! The definition a name resolves to, and the names a session may activate, read in the caller's
//! transaction (`workflows/agent_resolver.py:89-142`).

use std::fmt;

use gobby_core::postgres_pool::Transaction;
use serde_json::Value;
use uuid::Uuid;

use crate::agent_identity::AgentDefinitionIdentity;
use crate::agent_model::{AgentDefinitionBody, InputMode};
use crate::agent_store::StoreError;
use crate::definition_store::{ReadFailed, StoredRow, resolved};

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

impl From<ReadFailed> for DefinitionReadError {
    fn from(_: ReadFailed) -> Self {
        Self::Failed
    }
}

/// Resolve `name`: a project's row ahead of the global one, whether or not it is enabled. With no
/// project only global rows match.
pub async fn resolve_definition(
    txn: &Transaction<'_>,
    name: &str,
    project_id: Option<Uuid>,
) -> Result<Definition, DefinitionReadError> {
    match resolved(txn, Some(name), project_id).await?.pop() {
        Some(row) => definition(row),
        None => Ok(Definition::Missing),
    }
}

/// The names a session may activate, in code-point order. Each name settles on its row as
/// [`resolve_definition`] does before it is filtered, and an unusable row is left out.
pub async fn current_session_definition_choices(
    txn: &Transaction<'_>,
    project_id: Option<Uuid>,
) -> Result<Vec<String>, DefinitionReadError> {
    let mut names = Vec::new();
    for row in resolved(txn, None, project_id).await? {
        if let Ok(Definition::Found(found)) = definition(row)
            && found.enabled
            && found.body.supports_current_session_activation()
        {
            names.push(found.identity.name);
        }
    }
    names.sort_unstable();
    Ok(names)
}

/// The retired key is refused before the body is validated, and a body without a name takes the
/// row's.
fn definition(row: StoredRow) -> Result<Definition, DefinitionReadError> {
    if !row.body_is_object {
        return Ok(Definition::Invalid);
    }
    let mut body = row.body;
    if body.contains_key("terminal_backend") {
        return Err(DefinitionReadError::RetiredTerminalBackend);
    }
    body.entry("name")
        .or_insert_with(|| Value::String(row.name.clone()));
    let Ok(body) = AgentDefinitionBody::validate(Value::Object(body), InputMode::IgnoreExtras)
    else {
        return Ok(Definition::Invalid);
    };
    Ok(Definition::Found(ResolvedDefinition {
        identity: AgentDefinitionIdentity {
            id: row.id,
            name: row.name,
            project_id: row.project_id,
            step_workflow_id: row.step_workflow_id,
        },
        enabled: row.enabled,
        body,
    }))
}
