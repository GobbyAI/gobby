//! Session-owned narrow variable writers.

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use serde_json::Value;
use uuid::Uuid;

use crate::ports::DefinitionCapabilities;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VariableScope {
    Session,
    Step,
}

pub struct VariableWrite<'a> {
    pub name: &'a str,
    pub value: Value,
    pub target: Uuid,
    pub scope: VariableScope,
}

pub async fn set_variable(
    _pool: &Pool,
    _definitions: &dyn DefinitionCapabilities,
    _caller: Option<Uuid>,
    _write: VariableWrite<'_>,
) -> Result<Value, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Variable writer is unavailable",
    ))
}

pub async fn set_srt_run_socket_root(
    _pool: &Pool,
    _session_id: Uuid,
    _root: Option<&str>,
) -> Result<(), DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "SRT run socket root writer is unavailable",
    ))
}

pub async fn record_memory_review(
    _pool: &Pool,
    _session_id: Uuid,
    _record: Value,
) -> Result<Value, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Unavailable,
        "Memory review writer is unavailable",
    ))
}
