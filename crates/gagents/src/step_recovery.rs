//! Recovery of missing session step instances.

use std::fmt;

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::session_variables::SessionVariableError;
use gobby_sessions::variables::{StepInstanceMutation, stored_or_default};
use gobby_templates::{Definition, DefinitionReadError, resolve_definition};
use gobby_workflows::matching::selectors::binds_named_definition;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::step_instances::{
    StepInstanceError, StepInstanceState, insert_step_instance, step_instance_state,
};

const AGENT_TYPE: &str = "_agent_type";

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
            Self::Variables(error) => fmt::Display::fmt(error, formatter),
            Self::Definition(error) => fmt::Display::fmt(error, formatter),
            Self::Instance(error) => fmt::Display::fmt(error, formatter),
            Self::CorruptInstance => formatter.write_str("the stored step instance is corrupt"),
        }
    }
}

impl std::error::Error for StepRecoveryError {}

impl From<TransactionError> for StepRecoveryError {
    fn from(error: TransactionError) -> Self {
        Self::Variables(error.into())
    }
}

/// Recover a missing step instance using the identity read under the session's step lock.
pub async fn recover_step_instance(
    pool: &Pool,
    session_id: Uuid,
    project_id: Option<Uuid>,
    variables: &Map<String, Value>,
) -> Result<StepRecovery, StepRecoveryError> {
    if !binds_named_definition(variables.get(AGENT_TYPE).and_then(Value::as_str)) {
        return Ok(StepRecovery::Unchanged);
    }

    pool.transaction(Some(&StepInstanceMutation::new(session_id)), async |txn| {
        recover_step_instance_in(txn, session_id, project_id, variables).await
    })
    .await
}

/// [`recover_step_instance`] in the caller's transaction, which must hold the session's
/// [`StepInstanceMutation`], so the caller can check its own preconditions under that lock.
pub async fn recover_step_instance_in(
    txn: &Transaction<'_>,
    session_id: Uuid,
    project_id: Option<Uuid>,
    variables: &Map<String, Value>,
) -> Result<StepRecovery, StepRecoveryError> {
    if !binds_named_definition(variables.get(AGENT_TYPE).and_then(Value::as_str)) {
        return Ok(StepRecovery::Unchanged);
    }
    let state = step_instance_state(txn, session_id)
        .await
        .map_err(StepRecoveryError::Instance)?;
    if matches!(state, StepInstanceState::Present { .. }) {
        return Ok(StepRecovery::Unchanged);
    }

    let stored = stored_or_default(txn, session_id, AGENT_TYPE)
        .await
        .map_err(StepRecoveryError::Variables)?;
    let Some(agent_name) = stored
        .as_ref()
        .and_then(Value::as_str)
        .filter(|name| binds_named_definition(Some(name)))
    else {
        return Ok(StepRecovery::Unchanged);
    };

    let definition = match resolve_definition(txn, agent_name, project_id)
        .await
        .map_err(StepRecoveryError::Definition)?
    {
        Definition::Found(definition) => definition,
        Definition::Missing => return Ok(StepRecovery::Unchanged),
        Definition::Invalid => {
            return Ok(StepRecovery::InvalidDefinition {
                agent_name: agent_name.to_owned(),
            });
        }
    };
    let body = definition.body.normalized();
    if body.pointer("/step_workflow/steps/0").is_none() {
        return Ok(StepRecovery::Unchanged);
    }
    if matches!(state, StepInstanceState::Corrupt) {
        return Err(StepRecoveryError::CorruptInstance);
    }

    let step_workflow_id = definition
        .identity
        .step_workflow_id
        .as_deref()
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|_| StepRecoveryError::Definition(DefinitionReadError::Failed))?;
    insert_step_instance(txn, session_id, body, step_workflow_id)
        .await
        .map_err(StepRecoveryError::Instance)?;
    Ok(StepRecovery::Recovered {
        agent_name: agent_name.to_owned(),
        definition_id: definition.identity.id,
        step_workflow_id,
    })
}
