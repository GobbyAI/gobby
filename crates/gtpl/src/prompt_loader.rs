//! DB-backed prompt resolution and renderer admission.

use gobby_core::postgres_pool::Pool;
use serde_json::{Map, Value};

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

/// Renderer supplied by the sandboxed Jinja implementation.
pub type PromptRenderer<'a> = dyn Fn(&str, &Map<String, Value>) -> Result<String, String> + 'a;

impl PromptTemplate {
    /// Render the template after merging defaults and validating the context.
    pub fn render(
        &self,
        _context: &Map<String, Value>,
        _strict: bool,
        _renderer: Option<&PromptRenderer<'_>>,
    ) -> Result<String, PromptError> {
        Err(PromptError::RendererUnavailable)
    }
}

/// Resolve a single enabled prompt for the given project.
pub async fn load_prompt(
    _pool: &Pool,
    path: &str,
    _project_id: Option<&str>,
) -> Result<PromptTemplate, PromptError> {
    Err(PromptError::NotFound(path.to_owned()))
}

/// List matching enabled prompt names in display order.
pub async fn list_prompt_names(
    _pool: &Pool,
    _project_id: Option<&str>,
    _category: Option<&str>,
) -> Result<Vec<String>, PromptError> {
    Ok(Vec::new())
}
