//! Hub reads behind prompt-surface `/gobby` and `$gobby` commands: bounded help and
//! skill interception for an admitted project and session. Dormant: an owner constructs
//! it later.

use std::sync::Arc;

use gobby_core::{postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::seams::HandlerError;
use gobby_sessions::model::SessionRow;
use gobby_workflows::event::HookEvent;
use gobby_workflows::templates::Templates;
use uuid::Uuid;

use crate::hook_handlers::agent::AgentPrompts;
use crate::hook_skill_metadata::HubSkillMetadata;

/// The stored prompt that renders help. The daemon loads it by this name.
pub const HELP_CONTENT_PROMPT: &str = "agent/help-content";
/// The stored prompt that renders an unknown skill name. The daemon loads it by this name.
pub const SKILL_NOT_FOUND_PROMPT: &str = "agent/skill-not-found";

pub struct HubAgentPrompts {
    pool: Arc<Pool>,
    skills: HubSkillMetadata,
    templates: Templates,
    catalog: Option<String>,
}

impl HubAgentPrompts {
    /// `catalog_json` is the installed capability catalog, if one is installed.
    pub fn new(pool: Arc<Pool>, catalog_json: Option<String>) -> Self {
        Self {
            skills: HubSkillMetadata::new(Arc::clone(&pool)),
            pool,
            templates: Templates::new(),
            catalog: catalog_json,
        }
    }

    /// Help for `prefix` in the admitted scope. Any failed read is an error.
    pub async fn help_text(
        &self,
        _project: Option<Uuid>,
        _session: Option<Uuid>,
        _prefix: &str,
    ) -> Result<String, HandlerError> {
        let _ = (&self.pool, &self.skills, &self.templates, &self.catalog);
        Ok(String::new())
    }

    /// The context for a prompt command, or `None` when the prompt is not one.
    pub async fn intercept(
        &self,
        _project: Option<Uuid>,
        _session: Option<Uuid>,
        _prompt: &str,
    ) -> Result<Option<String>, HandlerError> {
        Ok(None)
    }
}

impl AgentPrompts for HubAgentPrompts {
    fn help<'a>(
        &'a self,
        _event: &'a HookEvent,
        project: Option<Uuid>,
        session: Option<&'a SessionRow>,
        prefix: &'a str,
    ) -> BoxFut<'a, Result<String, HandlerError>> {
        Box::pin(self.help_text(project, session.map(|row| row.id), prefix))
    }

    fn intercept_skill<'a>(
        &'a self,
        _event: &'a HookEvent,
        project: Option<Uuid>,
        session: Option<&'a SessionRow>,
        prompt: &'a str,
    ) -> BoxFut<'a, Result<Option<String>, HandlerError>> {
        Box::pin(self.intercept(project, session.map(|row| row.id), prompt))
    }
}
