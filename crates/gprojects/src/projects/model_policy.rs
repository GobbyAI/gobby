//! Project-scoped model defaults for spawn selection.

use std::{collections::BTreeMap, fmt};

use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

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

pub async fn read_model_policy(
    _pool: &Pool,
    _project_id: Option<Uuid>,
) -> Result<ProjectModelPolicy, ProjectModelPolicyError> {
    Ok(ProjectModelPolicy::default())
}
