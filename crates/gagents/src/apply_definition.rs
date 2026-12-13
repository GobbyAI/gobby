//! Session definition activation.

use std::error::Error;
use std::fmt;

use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::session_variables::SessionVariableError;
use gobby_templates::DefinitionReadError;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::activation::ActivationError;
use crate::activation_reads::ActivationReadError;
use crate::step_instances::StepInstanceError;
use crate::step_recovery::{StepRecovery, StepRecoveryError};
use crate::workspaces::definition_binding::DefinitionWorkspaceBinding;

pub enum ActivationTask<'a> {
    None,
    Resolved { reference: &'a str },
    Refused,
}

pub struct ApplyDefinitionInput<'a> {
    pub session_id: Uuid,
    pub agent: &'a str,
    pub variables: Option<&'a Map<String, Value>>,
    pub cli_source: Option<&'a str>,
    pub relaunch: bool,
    pub configured_base: Option<&'a str>,
    pub task: ActivationTask<'a>,
}

pub struct ApplyDefinitionAnswer {
    pub answer: Value,
    pub invalid_definition: Option<String>,
    pub malformed_skill: Option<String>,
    pub step_recovery: Option<Result<StepRecovery, StepRecoveryError>>,
    pub step_read_error: Option<StepInstanceError>,
    pub cleared_panes: Vec<Uuid>,
}

#[derive(Debug)]
pub enum ApplyDefinitionError {
    Transaction(TransactionError),
    Variables(SessionVariableError),
    Definition(DefinitionReadError),
    Rows(ActivationReadError),
    Pin,
    Commit(ActivationError),
}

impl fmt::Display for ApplyDefinitionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.source() {
            Some(error) => fmt::Display::fmt(error, formatter),
            None => formatter.write_str("could not compute agent definition pin"),
        }
    }
}

impl Error for ApplyDefinitionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Transaction(error) => Some(error),
            Self::Variables(error) => Some(error),
            Self::Definition(error) => Some(error),
            Self::Rows(error) => Some(error),
            Self::Pin => None,
            Self::Commit(error) => Some(error),
        }
    }
}

pub async fn apply_agent_definition<B: DefinitionWorkspaceBinding>(
    _pool: &Pool,
    _binding: &B,
    _input: ApplyDefinitionInput<'_>,
) -> Result<ApplyDefinitionAnswer, ApplyDefinitionError> {
    Ok(ApplyDefinitionAnswer {
        answer: Value::Null,
        invalid_definition: None,
        malformed_skill: None,
        step_recovery: None,
        step_read_error: None,
        cleared_panes: Vec::new(),
    })
}
