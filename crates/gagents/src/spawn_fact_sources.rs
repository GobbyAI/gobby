//! Read native definition and session facts for spawn evaluation.

use std::{error::Error, fmt};

use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_sessions::store::{RowLock, SessionSelector, session_rows};
use gobby_templates::{Definition, DefinitionReadError, resolve_definition};
use uuid::Uuid;

#[derive(Debug)]
pub struct SpawnFactSources {
    pub definition: Definition,
    pub caller_source: Option<String>,
    pub parent_source: Option<String>,
}

#[derive(Debug)]
pub enum SpawnFactReadError {
    Definition(DefinitionReadError),
    Session(TransactionError),
}

impl fmt::Display for SpawnFactReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Definition(error) => write!(formatter, "spawn definition lookup failed: {error}"),
            Self::Session(error) => write!(formatter, "spawn session lookup failed: {error}"),
        }
    }
}

impl Error for SpawnFactReadError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Definition(error) => Some(error),
            Self::Session(error) => Some(error),
        }
    }
}

/// Read the effective definition and the raw sources of previously admitted sessions.
/// The project ID is the target for definition lookup. The caller and parent are independent.
pub async fn read_spawn_fact_sources(
    tx: &Transaction<'_>,
    agent_name: &str,
    project_id: Option<Uuid>,
    caller_session_id: Option<Uuid>,
    parent_session_id: Option<Uuid>,
) -> Result<SpawnFactSources, SpawnFactReadError> {
    let definition = resolve_definition(tx, agent_name, project_id)
        .await
        .map_err(SpawnFactReadError::Definition)?;
    let session_ids: Vec<_> = [caller_session_id, parent_session_id]
        .into_iter()
        .flatten()
        .collect();
    let sessions = if session_ids.is_empty() {
        Vec::new()
    } else {
        session_rows(tx, SessionSelector::SessionIds(&session_ids), RowLock::None)
            .await
            .map_err(SpawnFactReadError::Session)?
    };
    let source = |session_id| {
        sessions
            .iter()
            .find(|session| Some(session.id) == session_id)
            .map(|session| session.source.clone())
    };
    Ok(SpawnFactSources {
        definition,
        caller_source: source(caller_session_id),
        parent_source: source(parent_session_id),
    })
}
