//! Metadata-only resolution for the native Skill hook.

use gobby_core::route_family::BoxFut;
use gobby_workflows::event::HookResponse;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::seams::HandlerError;

/// The hook either falls back on source unavailability or propagates a handler fault.
#[derive(Debug, PartialEq, Eq)]
pub enum SkillInterceptionError {
    Unavailable,
    Handler(HandlerError),
}

/// Installed metadata needed for routing. Skill bodies are loaded visibly by the client.
pub struct InstalledSkill {
    pub name: String,
    pub description: String,
    pub internal: bool,
    pub metadata: Option<Value>,
}

/// Supplies project-visible skills and admitted-session menu exclusions.
pub trait SkillMetadataSource: Send + Sync {
    fn installed(
        &self,
        project: Option<Uuid>,
        require_complete: bool,
    ) -> BoxFut<'_, Result<Vec<InstalledSkill>, SkillInterceptionError>>;

    fn exclusions(
        &self,
        session: Uuid,
        project: Option<Uuid>,
    ) -> BoxFut<'_, Result<Vec<String>, HandlerError>>;
}

/// Resolve an admitted Skill request without fetching a skill body.
pub async fn resolve_skill(
    _tool_input: &Map<String, Value>,
    _project: Option<&str>,
    _session: Option<Uuid>,
    _catalog_json: Option<&str>,
    _source: Option<&dyn SkillMetadataSource>,
) -> Result<Option<HookResponse>, SkillInterceptionError> {
    Ok(None)
}

#[cfg(test)]
#[path = "skill_interceptor/tests.rs"]
mod tests;
