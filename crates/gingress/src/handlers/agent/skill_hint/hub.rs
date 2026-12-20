use std::sync::Arc;

use gobby_core::{postgres_pool::Pool, route_family::BoxFut};
use gobby_skills::registry::installed_trigger_metadata;
use gobby_templates::prompt_loader::load_prompt;
use gobby_workflows::templates::{TemplateMode, Templates};
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{InstalledSkillTriggers, SkillHintSource};
use crate::seams::HandlerError;

/// Installed registry and prompt reads for a future admitted BeforeAgent caller.
pub struct HubSkillHintSource {
    pool: Arc<Pool>,
    templates: Templates,
}

impl HubSkillHintSource {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self {
            pool,
            templates: Templates::new(),
        }
    }
}

impl SkillHintSource for HubSkillHintSource {
    fn installed_skills(
        &self,
        project: Option<Uuid>,
    ) -> BoxFut<'_, Result<Vec<InstalledSkillTriggers>, HandlerError>> {
        Box::pin(async move {
            let rows = installed_trigger_metadata(&self.pool, project)
                .await
                .map_err(handler_error)?;
            Ok(rows
                .into_iter()
                .map(|(name, metadata)| InstalledSkillTriggers {
                    name,
                    triggers: Vec::new(),
                    metadata,
                })
                .collect())
        })
    }

    fn render_hint<'a>(
        &'a self,
        project: Option<Uuid>,
        skill_name: &'a str,
    ) -> BoxFut<'a, Result<String, HandlerError>> {
        Box::pin(async move {
            let project = project.map(|project| project.to_string());
            let prompt = load_prompt(&self.pool, "agent/skill-hint", project.as_deref())
                .await
                .map_err(handler_error)?;
            let context = Map::from_iter([("skill_name".to_owned(), Value::from(skill_name))]);
            let render = |text: &str, values: &Map<String, Value>| {
                self.templates
                    .render(TemplateMode::Prompt, text, values)
                    .map_err(|error| error.to_string())
            };
            prompt
                .render(&context, false, Some(&render))
                .map_err(handler_error)
        })
    }
}

fn handler_error(error: impl std::fmt::Display) -> HandlerError {
    HandlerError::Handler {
        message: error.to_string(),
    }
}
