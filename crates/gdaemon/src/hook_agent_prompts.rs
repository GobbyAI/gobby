//! Hub reads behind prompt-surface `/gobby` and `$gobby` commands: bounded help and
//! skill interception for an admitted project and session. Dormant: an owner constructs
//! it later.
//!
//! Every read takes its scope from the admitted project and session the caller passes,
//! never from prompt text, and a failed read is an error rather than a wider read.

use std::sync::Arc;

use gobby_core::{postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::handlers::skill_interceptor::prompt::{
    PromptRoute, close_matches, help_content, help_unavailable, not_found_content, prompt_command,
    route_prompt,
};
use gobby_ingress::handlers::skill_interceptor::{
    InstalledSkill, SkillInterceptionError, SkillMetadataSource,
};
use gobby_ingress::seams::HandlerError;
use gobby_runtime::pystr::strip;
use gobby_sessions::model::SessionRow;
use gobby_templates::prompt_loader::{PromptError, load_prompt};
use gobby_workflows::event::HookEvent;
use gobby_workflows::templates::{TemplateMode, Templates};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::hook_handlers::agent::AgentPrompts;
use crate::hook_skill_metadata::HubSkillMetadata;

/// The stored prompt that renders help. The daemon loads it by this name.
pub const HELP_CONTENT_PROMPT: &str = "agent/help-content";
/// The stored prompt that renders an unknown skill name. The daemon loads it by this name.
pub const SKILL_NOT_FOUND_PROMPT: &str = "agent/skill-not-found";

const CEILING_KEY: &str = "skills.bundled_max_content_size";
/// The registered default of `skills.bundled_max_content_size`.
const DEFAULT_CEILING: usize = 15_000;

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
        project: Option<Uuid>,
        session: Option<Uuid>,
        prefix: &str,
    ) -> Result<String, HandlerError> {
        let ceiling = self.ceiling().await?;
        let skills = self.router_skills(project, session).await?;
        let template = self.template(HELP_CONTENT_PROMPT, project).await?;
        help_content(
            self.catalog.as_deref(),
            &skills,
            prefix,
            ceiling,
            &|values| self.render(template.as_deref(), values),
        )
        .map_err(interception_error)
    }

    /// The context for a prompt command, or `None` when the prompt is not one. A failed
    /// help read gives the unavailable text, as in Python; a failed name lookup, close
    /// match or not-found template read is an error.
    pub async fn intercept(
        &self,
        project: Option<Uuid>,
        session: Option<Uuid>,
        prompt: &str,
    ) -> Result<Option<String>, HandlerError> {
        let Some(command) = prompt_command(prompt) else {
            return Ok(None);
        };
        let route = route_prompt(
            &command,
            self.catalog.as_deref(),
            Some(&self.skills),
            project,
        )
        .await
        .map_err(interception_error)?;
        let context = match route {
            PromptRoute::Context(context) => context,
            PromptRoute::Help => {
                self.help_or_unavailable(project, session, command.prefix)
                    .await
            }
            PromptRoute::Unknown(name) => {
                let skills = self.router_skills(project, session).await?;
                let close = close_matches(&skills, &name);
                let template = self.template(SKILL_NOT_FOUND_PROMPT, project).await?;
                let text = not_found_content(&name, &close, command.prefix, &|values| {
                    self.render(template.as_deref(), values)
                });
                let help = self
                    .help_or_unavailable(project, session, command.prefix)
                    .await;
                format!("{text}\n\n{help}")
            }
        };
        Ok(Some(context))
    }

    async fn help_or_unavailable(
        &self,
        project: Option<Uuid>,
        session: Option<Uuid>,
        prefix: &str,
    ) -> String {
        self.help_text(project, session, prefix)
            .await
            .unwrap_or_else(|_| {
                tracing::warn!(?project, "Gobby help unavailable");
                help_unavailable()
            })
    }

    /// Python `_router_skills`: installed skills less this session's exclusions.
    async fn router_skills(
        &self,
        project: Option<Uuid>,
        session: Option<Uuid>,
    ) -> Result<Vec<InstalledSkill>, HandlerError> {
        let mut skills = self
            .skills
            .installed(project, true)
            .await
            .map_err(interception_error)?;
        if let Some(session) = session {
            let excluded = self.skills.exclusions(session, project).await?;
            skills.retain(|skill| !excluded.contains(&skill.name));
        }
        Ok(skills)
    }

    async fn ceiling(&self) -> Result<usize, HandlerError> {
        bundled_max_content_size(&self.pool).await.map_err(failed)
    }

    /// The enabled stored prompt for the admitted project, if one exists.
    async fn template(
        &self,
        name: &str,
        project: Option<Uuid>,
    ) -> Result<Option<String>, HandlerError> {
        let project = project.map(|project| project.to_string());
        match load_prompt(&self.pool, name, project.as_deref()).await {
            Ok(prompt) => Ok(Some(prompt.content)),
            Err(PromptError::NotFound(_)) => Ok(None),
            Err(error) => Err(failed(error)),
        }
    }

    /// Python `_load_agent_prompt`: the stripped text, rendered only when it holds a
    /// placeholder. A render failure selects the built-in text.
    fn render(&self, template: Option<&str>, values: &Map<String, Value>) -> Option<String> {
        let content = strip(template?);
        if !content.contains("{{") {
            return Some(content.to_owned());
        }
        self.templates
            .render(TemplateMode::Prompt, content, values)
            .ok()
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

fn interception_error(error: SkillInterceptionError) -> HandlerError {
    match error {
        SkillInterceptionError::Unreadable(error) | SkillInterceptionError::Handler(error) => error,
        SkillInterceptionError::Unavailable => failed("Gobby skill metadata is unavailable"),
    }
}

/// Python `resolve_bundled_max_content_size`: a stored positive integer, otherwise the default.
pub(crate) async fn bundled_max_content_size(pool: &Pool) -> anyhow::Result<usize> {
    let row = pool
        .get()
        .await?
        .query_opt(
            "SELECT value FROM config_store WHERE key = $1",
            &[&CEILING_KEY],
        )
        .await?;
    Ok(row
        .and_then(|row| serde_json::from_str::<Value>(row.get(0)).ok())
        .and_then(|value| value.as_u64())
        .and_then(|value| usize::try_from(value).ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_CEILING))
}

fn failed(error: impl std::fmt::Display) -> HandlerError {
    HandlerError::Handler {
        message: error.to_string(),
    }
}
