use std::time::Duration;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use serde_json::Value;
use tokio::sync::watch;
use uuid::Uuid;

use crate::model::RunStatus;
use crate::output_files::{CapturedOutput, OutputFiles};

#[derive(Debug, PartialEq, Eq)]
pub struct ActionResult {
    pub status: RunStatus,
    pub output: String,
    pub error: Option<String>,
}

pub fn normalize_handler_result(_value: Value) -> ActionResult {
    ActionResult {
        status: RunStatus::Completed,
        output: String::new(),
        error: None,
    }
}

pub fn action_timeout(
    _configured: Option<&Value>,
    default: Duration,
) -> Result<Duration, DomainError> {
    Ok(default)
}

#[derive(Debug)]
pub struct ShellResult {
    pub action: ActionResult,
    pub capture: CapturedOutput,
}

pub async fn run_shell(
    _config: &Value,
    _outer_default: Duration,
    _files: &OutputFiles,
    _run_id: Uuid,
    _stop: watch::Receiver<bool>,
) -> Result<ShellResult, DomainError> {
    Err(DomainError::new(
        DomainErrorClass::Internal,
        "shell executor is unavailable",
    ))
}
