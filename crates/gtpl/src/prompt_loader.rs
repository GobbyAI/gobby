//! DB-backed prompt resolution and renderer admission.

use std::fmt;

use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value};

use crate::sync::revisions::database_error;

/// Resolved prompt metadata and body.
#[derive(Debug)]
pub struct PromptTemplate {
    pub name: String,
    pub description: String,
    pub content: String,
    pub version: String,
    pub variables: Option<Value>,
    pub source_path: Option<String>,
    pub scope: String,
}

/// A prompt cannot be loaded or rendered.
#[derive(Debug, PartialEq, Eq)]
pub enum PromptError {
    Database(String),
    NotFound(String),
    RendererUnavailable,
    Validation(String),
    Rendering(String),
}

impl fmt::Display for PromptError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Database(reason) => write!(formatter, "Prompt registry error: {reason}"),
            Self::NotFound(path) => write!(formatter, "Prompt template not found: {path}"),
            Self::RendererUnavailable => formatter.write_str("Prompt renderer unavailable"),
            Self::Validation(reason) => write!(formatter, "Template validation failed: {reason}"),
            Self::Rendering(reason) => formatter.write_str(reason),
        }
    }
}

impl std::error::Error for PromptError {}

/// Renderer supplied by the sandboxed Jinja implementation.
pub type PromptRenderer<'a> = dyn Fn(&str, &Map<String, Value>) -> Result<String, String> + 'a;

impl PromptTemplate {
    /// Render only with an injected sandboxed renderer.
    pub fn render(
        &self,
        context: &Map<String, Value>,
        _strict: bool,
        renderer: Option<&PromptRenderer<'_>>,
    ) -> Result<String, PromptError> {
        let renderer = renderer.ok_or(PromptError::RendererUnavailable)?;
        let mut merged = match self.variables.as_ref() {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(variables)) => variables
                .iter()
                .map(|(name, spec)| {
                    let default = match spec {
                        Value::Object(spec) => spec.get("default").cloned().unwrap_or(Value::Null),
                        bare => bare.clone(),
                    };
                    (name.clone(), default)
                })
                .collect(),
            Some(_) => {
                return Err(PromptError::Validation(
                    "variables must be an object".to_owned(),
                ));
            }
        };
        // Python merges a default for every declared variable, including null
        // for declarations without defaults. Strict validation sees all keys.
        merged.extend(
            context
                .iter()
                .map(|(key, value)| (key.clone(), value.clone())),
        );
        renderer(&self.content, &merged).map_err(PromptError::Rendering)
    }
}

/// Resolve a single enabled prompt for the given project.
pub async fn load_prompt(
    pool: &Pool,
    path: &str,
    project_id: Option<&str>,
) -> Result<PromptTemplate, PromptError> {
    let project_id = project_id.filter(|id| !id.is_empty());
    let client = pool
        .get()
        .await
        .map_err(|error| PromptError::Database(error.to_string()))?;
    let row = client
        .query_opt(
            "SELECT name, description, content, COALESCE(NULLIF(version, ''), '1.0'),
                variables::text, source_path, scope
         FROM prompts WHERE name = $1 AND enabled = TRUE
           AND (project_id = $2::text::uuid OR project_id IS NULL)
         ORDER BY CASE scope WHEN 'project' THEN 1 WHEN 'global' THEN 2 WHEN 'bundled' THEN 3 END
         LIMIT 1",
            &[&path, &project_id],
        )
        .await
        .map_err(|error| PromptError::Database(database_error(&error)))?
        .ok_or_else(|| PromptError::NotFound(path.to_owned()))?;
    let variables = row
        .get::<_, Option<&str>>(4)
        .map(serde_json::from_str)
        .transpose()
        .map_err(|error| PromptError::Validation(format!("invalid stored variables: {error}")))?;
    Ok(PromptTemplate {
        name: row.get(0),
        description: row.get(1),
        content: row.get(2),
        version: row.get(3),
        variables,
        source_path: row.get(5),
        scope: row.get(6),
    })
}

/// List matching enabled prompt names in display order.
pub async fn list_prompt_names(
    pool: &Pool,
    project_id: Option<&str>,
    category: Option<&str>,
) -> Result<Vec<String>, PromptError> {
    let project_id = project_id.filter(|id| !id.is_empty());
    let client = pool
        .get()
        .await
        .map_err(|error| PromptError::Database(error.to_string()))?;
    let rows = client
        .query(
            "SELECT name FROM prompts
         WHERE enabled = TRUE AND (project_id = $1::text::uuid OR project_id IS NULL)
           AND ($2::text IS NULL OR left(name, char_length($2) + 1) = $2 || '/')
         ORDER BY name, scope LIMIT 500",
            &[&project_id, &category],
        )
        .await
        .map_err(|error| PromptError::Database(database_error(&error)))?;
    let mut names: Vec<String> = rows.into_iter().map(|row| row.get(0)).collect();
    names.sort_unstable();
    names.dedup();
    Ok(names)
}
