//! Project-scoped model defaults for spawn selection.

use std::{collections::BTreeMap, fmt};

use gobby_core::postgres_pool::Pool;
use gobby_workflows::definitions::{InstalledProjectPolicyError, read_installed_project_policy};
use serde_json::{Map, Value};
use uuid::Uuid;

use ProjectModelPolicyError::InvalidModelDefaults;

#[derive(Debug, Default)]
pub struct ProjectModelPolicy {
    pub defaults: BTreeMap<String, ProjectModelDefault>,
    pub denylist: Vec<String>,
}

#[derive(Debug)]
pub struct ProjectModelDefault {
    pub primary: ProjectModelChoice,
    pub fallbacks: Vec<ProjectModelChoice>,
}

#[derive(Debug)]
pub struct ProjectModelChoice {
    pub provider: String,
    pub model: String,
    pub reasoning_effort: Option<String>,
}

#[derive(Debug)]
pub enum ProjectModelPolicyError {
    Unavailable,
    InvalidPolicy,
    InvalidModelDefaults,
}

impl fmt::Display for ProjectModelPolicyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Unavailable => "project policy is unavailable",
            Self::InvalidPolicy => "installed project policy writers conflict or are malformed",
            Self::InvalidModelDefaults => "project model defaults or denylist are malformed",
        })
    }
}

impl std::error::Error for ProjectModelPolicyError {}

/// Read model choices from the installed policy for the supplied project scope.
pub async fn read_model_policy(
    pool: &Pool,
    project_id: Option<Uuid>,
) -> Result<ProjectModelPolicy, ProjectModelPolicyError> {
    let policy = read_installed_project_policy(pool, project_id)
        .await
        .map_err(|error| match error {
            InstalledProjectPolicyError::Unavailable => ProjectModelPolicyError::Unavailable,
            InstalledProjectPolicyError::InvalidPolicy => ProjectModelPolicyError::InvalidPolicy,
        })?;
    model_defaults(&policy)
}

fn model_defaults(
    policy: &Map<String, Value>,
) -> Result<ProjectModelPolicy, ProjectModelPolicyError> {
    let defaults = match policy.get("agent_model_defaults") {
        Some(value) => value
            .as_object()
            .ok_or(InvalidModelDefaults)?
            .iter()
            .map(|(agent, entry)| Ok((agent.clone(), model_default(entry)?)))
            .collect::<Result<_, ProjectModelPolicyError>>()?,
        None => BTreeMap::new(),
    };
    let mut denylist = Vec::new();
    if let Some(value) = policy.get("default_model_denylist") {
        for term in value.as_array().ok_or(InvalidModelDefaults)? {
            let term = policy_strip(term.as_str().ok_or(InvalidModelDefaults)?);
            if !term.is_empty() {
                denylist.push(term.to_lowercase());
            }
        }
    }
    Ok(ProjectModelPolicy { defaults, denylist })
}

fn model_default(entry: &Value) -> Result<ProjectModelDefault, ProjectModelPolicyError> {
    let entry = entry.as_object().ok_or(InvalidModelDefaults)?;
    let primary = model_choice(entry, true)?;
    let fallbacks = match entry.get("fallbacks") {
        Some(value) => value
            .as_array()
            .ok_or(InvalidModelDefaults)?
            .iter()
            .map(|entry| model_choice(entry.as_object().ok_or(InvalidModelDefaults)?, false))
            .collect::<Result<_, _>>()?,
        None => Vec::new(),
    };
    Ok(ProjectModelDefault { primary, fallbacks })
}

fn model_choice(
    entry: &Map<String, Value>,
    primary: bool,
) -> Result<ProjectModelChoice, ProjectModelPolicyError> {
    if entry.keys().any(|key| match key.as_str() {
        "provider" | "model" | "reasoning_effort" => false,
        "fallbacks" => !primary,
        _ => true,
    }) {
        return Err(InvalidModelDefaults);
    }
    let reasoning_effort = match entry.get("reasoning_effort") {
        None | Some(Value::Null) => None,
        value => Some(model_name(value)?),
    };
    Ok(ProjectModelChoice {
        provider: model_name(entry.get("provider"))?,
        model: model_name(entry.get("model"))?,
        reasoning_effort,
    })
}

fn model_name(value: Option<&Value>) -> Result<String, ProjectModelPolicyError> {
    value
        .and_then(Value::as_str)
        .filter(|value| !policy_strip(value).is_empty())
        .map(str::to_owned)
        .ok_or(InvalidModelDefaults)
}

fn policy_strip(value: &str) -> &str {
    value.trim_matches(|ch: char| ch.is_whitespace() || matches!(ch, '\u{1c}'..='\u{1f}'))
}
