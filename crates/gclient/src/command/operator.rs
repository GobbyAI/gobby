//! Shared HTTP and output boundary for dormant operator verbs.

use std::path::Path;

use reqwest::{Method, StatusCode};
use serde_json::Value;

use super::CommandError;

#[path = "tasks.rs"]
pub mod tasks;

#[cfg(test)]
#[path = "../../tests/tasks_verb.rs"]
mod tests;

pub struct OperatorClient;

pub struct OperatorReply {
    pub status: StatusCode,
    pub body: Option<Value>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct OperatorOutput {
    pub exit: i32,
    pub stdout: String,
    pub stderr: String,
}

impl OperatorClient {
    pub fn new(_base_url: &str, _token: Option<&str>) -> Result<Self, CommandError> {
        Ok(Self)
    }

    pub async fn request(
        &self,
        _method: Method,
        _path: &[&str],
        _query: &[(&str, &str)],
        _project: Option<&str>,
        _body: Option<&Value>,
    ) -> Result<OperatorReply, CommandError> {
        Err(CommandError::connection("operator HTTP is unavailable"))
    }

    pub async fn resolve_project(
        &self,
        _cwd: &Path,
        _explicit: Option<&str>,
    ) -> Result<Option<String>, CommandError> {
        Err(CommandError::connection(
            "project resolution is unavailable",
        ))
    }
}

impl OperatorReply {
    pub fn into_json(self) -> Result<Value, CommandError> {
        Err(CommandError::connection(
            "operator response handling is unavailable",
        ))
    }
}

impl OperatorOutput {
    pub fn json(_value: &Value) -> Result<Self, CommandError> {
        Err(CommandError::connection(
            "operator JSON output is unavailable",
        ))
    }

    pub fn from_error(error: CommandError) -> Self {
        Self {
            exit: error.code,
            stderr: format!("{}\n", error.message),
            ..Self::default()
        }
    }
}
