//! Recovery of missing session step instances.

use std::fmt;

use gobby_core::postgres_pool::Pool;
use gobby_core::session_variables::SessionVariableError;
use gobby_templates::DefinitionReadError;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::step_instances::StepInstanceError;

#[derive(Debug, PartialEq, Eq)]
pub enum StepRecovery {
    /// Nothing to insert.
    Unchanged,
    /// The definition's body did not validate.
    InvalidDefinition { agent_name: String },
    Recovered {
        agent_name: String,
        definition_id: String,
        step_workflow_id: Option<Uuid>,
    },
}

#[derive(Debug)]
pub enum StepRecoveryError {
    Variables(SessionVariableError),
    Definition(DefinitionReadError),
    Instance(StepInstanceError),
    /// A row exists with a snapshot that is not a valid step workflow.
    CorruptInstance,
}

impl fmt::Display for StepRecoveryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Variables(_) => formatter.write_str("could not read the session's agent type"),
            Self::Definition(error) => fmt::Display::fmt(error, formatter),
            Self::Instance(error) => fmt::Display::fmt(error, formatter),
            Self::CorruptInstance => formatter.write_str("the stored step instance is corrupt"),
        }
    }
}

impl std::error::Error for StepRecoveryError {}

pub async fn recover_step_instance(
    _pool: &Pool,
    _session_id: Uuid,
    _project_id: Option<Uuid>,
    _variables: &Map<String, Value>,
) -> Result<StepRecovery, StepRecoveryError> {
    Ok(StepRecovery::Unchanged)
}
