//! Session persona activation.

use std::{error::Error, fmt};

use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::session_variables::SessionVariableError;
use gobby_templates::DefinitionReadError;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::activation_reads::ActivationReadError;
use crate::apply_definition::ActivationTask;

pub struct ApplyPersonaInput<'a> {
    pub session_id: Uuid,
    pub agent: &'a str,
    pub variables: Option<&'a Map<String, Value>>,
    pub task: ActivationTask<'a>,
}

pub struct ApplyPersonaAnswer {
    pub answer: Value,
    pub invalid_definition: Option<String>,
}

pub enum ApplyPersonaError {
    Transaction(TransactionError),
    Variables(SessionVariableError),
    Definition(DefinitionReadError),
    Rows(ActivationReadError),
}

impl fmt::Display for ApplyPersonaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transaction(error) => error.fmt(formatter),
            Self::Variables(error) => error.fmt(formatter),
            Self::Definition(error) => error.fmt(formatter),
            Self::Rows(ActivationReadError::MalformedSkillRow { .. }) => {
                formatter.write_str("A skill has malformed metadata")
            }
            Self::Rows(error) => error.fmt(formatter),
        }
    }
}

impl fmt::Debug for ApplyPersonaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("ApplyPersonaError")
            .field(&self.to_string())
            .finish()
    }
}

impl Error for ApplyPersonaError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Transaction(error) => Some(error),
            Self::Variables(error) => Some(error),
            Self::Definition(error) => Some(error),
            Self::Rows(ActivationReadError::MalformedSkillRow { .. }) => None,
            Self::Rows(error) => Some(error),
        }
    }
}

pub async fn apply_persona(
    _pool: &Pool,
    _input: ApplyPersonaInput<'_>,
) -> Result<ApplyPersonaAnswer, ApplyPersonaError> {
    Ok(ApplyPersonaAnswer {
        answer: Value::Null,
        invalid_definition: None,
    })
}
