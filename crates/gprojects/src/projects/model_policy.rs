//! Project-scoped model defaults for spawn selection.

use std::{collections::BTreeMap, fmt};

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_workflows::definitions::{
    InstalledProjectPolicyError, read_installed_project_policy, read_installed_project_policy_in,
};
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
    InvalidModelDefaults(String),
}

impl fmt::Display for ProjectModelPolicyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Unavailable => "project policy is unavailable",
            Self::InvalidPolicy => "installed project policy writers conflict or are malformed",
            Self::InvalidModelDefaults(message) => message,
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
        .map_err(policy_error)?;
    model_defaults(&policy)
}

/// Resolve the launch model policy in the caller's transaction snapshot.
pub async fn read_model_policy_in(
    tx: &Transaction<'_>,
    project_id: Option<Uuid>,
) -> Result<ProjectModelPolicy, ProjectModelPolicyError> {
    let policy = read_installed_project_policy_in(tx, project_id)
        .await
        .map_err(policy_error)?;
    model_defaults(&policy)
}

fn policy_error(error: InstalledProjectPolicyError) -> ProjectModelPolicyError {
    match error {
        InstalledProjectPolicyError::Unavailable => ProjectModelPolicyError::Unavailable,
        InstalledProjectPolicyError::InvalidPolicy => ProjectModelPolicyError::InvalidPolicy,
    }
}

fn model_defaults(
    policy: &Map<String, Value>,
) -> Result<ProjectModelPolicy, ProjectModelPolicyError> {
    let entries = policy
        .get("agent_model_defaults")
        .map(|value| {
            value.as_object().ok_or_else(|| {
                InvalidModelDefaults("agent_model_defaults must map agent names to entries".into())
            })
        })
        .transpose()?;
    let mut denylist = Vec::new();
    if let Some(value) = policy.get("default_model_denylist") {
        let invalid = || {
            InvalidModelDefaults(
                "default_model_denylist must be a list of model name tokens".into(),
            )
        };
        for term in value.as_array().ok_or_else(invalid)? {
            let term = policy_strip(term.as_str().ok_or_else(invalid)?);
            if !term.is_empty() {
                denylist.push(term.to_lowercase());
            }
        }
    }
    let defaults = entries
        .into_iter()
        .flatten()
        .map(|(agent, entry)| Ok((agent.clone(), model_default(agent, entry)?)))
        .collect::<Result<BTreeMap<_, _>, ProjectModelPolicyError>>()?;
    Ok(ProjectModelPolicy { defaults, denylist })
}

fn model_default(
    agent: &str,
    entry: &Value,
) -> Result<ProjectModelDefault, ProjectModelPolicyError> {
    let field = format!("agent_model_defaults.{agent}");
    let entry = model_fields(entry, &field, true)?;
    let fallbacks = entry
        .get("fallbacks")
        .map(|value| {
            value
                .as_array()
                .ok_or_else(|| InvalidModelDefaults(format!("{field}.fallbacks must be a list")))
        })
        .transpose()?;
    let primary = model_choice(entry, &field)?;
    let fallbacks = fallbacks
        .into_iter()
        .flatten()
        .enumerate()
        .map(|(index, choice)| {
            let field = format!("{field}.fallbacks[{index}]");
            model_choice(model_fields(choice, &field, false)?, &field)
        })
        .collect::<Result<_, _>>()?;
    Ok(ProjectModelDefault { primary, fallbacks })
}

fn model_fields<'a>(
    entry: &'a Value,
    field: &str,
    primary: bool,
) -> Result<&'a Map<String, Value>, ProjectModelPolicyError> {
    let entry = entry
        .as_object()
        .ok_or_else(|| InvalidModelDefaults(format!("{field} must be a mapping")))?;
    let mut unknown: Vec<_> = entry
        .keys()
        .map(String::as_str)
        .filter(|key| match *key {
            "provider" | "model" | "reasoning_effort" => false,
            "fallbacks" => !primary,
            _ => true,
        })
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        return Err(InvalidModelDefaults(format!(
            "{field} has unknown keys: {}",
            unknown.join(", ")
        )));
    }
    Ok(entry)
}

fn model_choice(
    entry: &Map<String, Value>,
    field: &str,
) -> Result<ProjectModelChoice, ProjectModelPolicyError> {
    let (Some(provider), Some(model)) = (
        model_name(entry.get("provider")),
        model_name(entry.get("model")),
    ) else {
        return Err(InvalidModelDefaults(format!(
            "{field} needs a provider and a model"
        )));
    };
    let reasoning_effort = match entry.get("reasoning_effort") {
        None | Some(Value::Null) => None,
        value => Some(model_name(value).ok_or_else(|| {
            InvalidModelDefaults(format!(
                "{field}.reasoning_effort must be a non-empty string"
            ))
        })?),
    };
    Ok(ProjectModelChoice {
        provider,
        model,
        reasoning_effort,
    })
}

fn model_name(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|value| !policy_strip(value).is_empty())
        .map(str::to_owned)
}

fn policy_strip(value: &str) -> &str {
    value.trim_matches(|ch: char| ch.is_whitespace() || matches!(ch, '\u{1c}'..='\u{1f}'))
}
