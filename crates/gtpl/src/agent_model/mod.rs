//! The validated agent definition body shared by each publication and check path.

use std::io;
use std::path::Path;

use serde_json::Value;

#[derive(Debug, Clone, Copy)]
pub enum InputMode {
    IgnoreExtras,
    RejectExtras,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ValidationIssue {
    pub location: Vec<String>,
    pub message: String,
}

#[derive(Debug)]
pub struct AgentDefinitionBody {
    normalized: Value,
}

impl AgentDefinitionBody {
    pub fn validate(_raw: Value, _mode: InputMode) -> Result<Self, Vec<ValidationIssue>> {
        Err(Vec::new())
    }

    pub fn normalized(&self) -> &Value {
        &self.normalized
    }

    pub fn holds(&self, _capability: &str) -> bool {
        false
    }

    pub fn declares(&self, _capability: &str) -> bool {
        false
    }
}

#[derive(Debug)]
pub enum FileCheckError {
    Read(io::Error),
    Decode(String),
    Invalid(Vec<ValidationIssue>),
}

pub fn check_file(_path: &Path) -> Result<AgentDefinitionBody, FileCheckError> {
    Err(FileCheckError::Invalid(Vec::new()))
}
