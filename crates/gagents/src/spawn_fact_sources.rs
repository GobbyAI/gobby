//! Read native definition and session facts for spawn evaluation.

use std::{error::Error, fmt};

use gobby_core::postgres_pool::{Transaction, TransactionError};
use gobby_templates::{Definition, DefinitionReadError};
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

/// Keep the definition outcome and each admitted session source separate for the resolver.
pub async fn read_spawn_fact_sources(
    _tx: &Transaction<'_>,
    _agent_name: &str,
    _project_id: Option<Uuid>,
    _caller_session_id: Option<Uuid>,
    _parent_session_id: Option<Uuid>,
) -> Result<SpawnFactSources, SpawnFactReadError> {
    Ok(SpawnFactSources {
        definition: Definition::Missing,
        caller_source: None,
        parent_source: None,
    })
}
