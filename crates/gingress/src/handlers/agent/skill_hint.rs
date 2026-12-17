//! Dormant BeforeAgent skill hint handling.

use gobby_core::route_family::BoxFut;
use gobby_workflows::event::HookResponse;
use serde_json::Value;
use uuid::Uuid;

use crate::seams::HandlerError;

/// Trigger fields from an installed, enabled skill.
pub struct InstalledSkillTriggers {
    pub name: String,
    pub triggers: Vec<String>,
    pub metadata: Option<Value>,
}

/// Installed skills and prompt rendering available to the BeforeAgent handler.
pub trait SkillHintSource: Send + Sync {
    fn installed_skills(
        &self,
        project: Option<Uuid>,
    ) -> BoxFut<'_, Result<Vec<InstalledSkillTriggers>, HandlerError>>;

    fn render_hint<'a>(
        &'a self,
        project: Option<Uuid>,
        skill_name: &'a str,
    ) -> BoxFut<'a, Result<String, HandlerError>>;
}

/// Add the strongest available skill hint to a BeforeAgent response.
pub async fn add_skill_prompt_hint(
    _source: &dyn SkillHintSource,
    _project: Option<Uuid>,
    _prompt: &str,
    _intercepted: bool,
    _response: &mut HookResponse,
) {
}

#[cfg(test)]
mod tests;
