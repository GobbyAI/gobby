//! Hub reads behind skill routing and discovery: installed metadata and the exclusions of
//! a session's current definition. Dormant: an owner constructs it later.

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use gobby_core::{domain_error::DomainError, postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::handlers::skill_interceptor::{
    InstalledSkill, SkillInterceptionError, SkillMetadataSource,
};
use gobby_ingress::seams::HandlerError;
use gobby_sessions::variables::full_layered_variables;
use gobby_skills::{mcp::DiscoveryExclusions, registry::visible_skill_metadata};
use gobby_templates::read_named_agent_definition_in;
use gobby_workflows::matching::selectors::{SkillFacts, resolve_excluded_skills_for_agent};
use serde_json::Value;
use uuid::Uuid;

use crate::hook_deferred_activation::agent_instructions::truthy;
use crate::hook_definition_reads::{NameSource, validate_installed_body};

pub struct HubSkillMetadata {
    pool: Arc<Pool>,
}

impl HubSkillMetadata {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }

    /// Python `get_session_skill_exclusions`: the skills that the session's current persona,
    /// or its agent, excludes by selector. A supplied project is the scope; otherwise the
    /// session's own project is.
    async fn excluded(
        &self,
        session: Uuid,
        project: Option<Uuid>,
    ) -> Result<BTreeSet<String>, HandlerError> {
        let (project, definition) = self
            .pool
            .read_snapshot(async |tx| -> anyhow::Result<_> {
                let mut variables = full_layered_variables(tx, session).await?;
                let name = variables
                    .remove("_persona_name")
                    .filter(|name| truthy(Some(name)))
                    .or_else(|| variables.remove("_agent_type"));
                let Some(Value::String(name)) = name else {
                    return Ok((project, None));
                };
                if name.is_empty() || name == "none" {
                    return Ok((project, None));
                }
                let project = match project {
                    Some(project) => Some(project),
                    None => tx
                        .query_opt("SELECT project_id FROM sessions WHERE id = $1", &[&session])
                        .await?
                        .map(|row| row.try_get(0))
                        .transpose()?
                        .flatten(),
                };
                let definition = read_named_agent_definition_in(tx, &name, project).await?;
                Ok((project, definition))
            })
            .await
            .map_err(|_| failed("Skill exclusions could not read the session's definition"))?;
        let Some(definition) = definition else {
            return Ok(BTreeSet::new());
        };
        // The installed definition resolver refuses this removed authority field.
        if definition.body.contains_key("terminal_backend") {
            return Err(failed(
                "Skill exclusions refused a definition with terminal_backend",
            ));
        }
        let Ok(body) =
            validate_installed_body(definition.body, &definition.identity.name, NameSource::Body)
        else {
            return Ok(BTreeSet::new());
        };
        let body = body.normalized();
        if body["workflows"]["skill_selectors"]["exclude"]
            .as_array()
            .is_none_or(Vec::is_empty)
        {
            return Ok(BTreeSet::new());
        }
        let skills = visible_skill_metadata(&self.pool, project, false)
            .await
            .map_err(|_| failed("Skill exclusions could not read installed skills"))?;
        let facts: Vec<_> = skills
            .iter()
            .map(|skill| SkillFacts {
                name: &skill.name,
                source_type: skill.source_type.as_deref().unwrap_or_default(),
                metadata: skill.metadata.as_ref().unwrap_or(&Value::Null),
            })
            .collect();
        resolve_excluded_skills_for_agent(body, &facts)
            .map_err(|_| failed("Skill exclusions found malformed skill metadata"))
    }
}

impl SkillMetadataSource for HubSkillMetadata {
    /// Any failed read is an error, whether or not the caller needs a complete answer.
    fn installed(
        &self,
        project: Option<Uuid>,
        _require_complete: bool,
    ) -> BoxFut<'_, Result<Vec<InstalledSkill>, SkillInterceptionError>> {
        Box::pin(async move {
            let skills = visible_skill_metadata(&self.pool, project, true)
                .await
                .map_err(|_| {
                    SkillInterceptionError::Unreadable(failed(
                        "Gobby skill metadata is unavailable",
                    ))
                })?;
            Ok(skills
                .into_iter()
                .map(|skill| InstalledSkill {
                    name: skill.name,
                    description: skill.description,
                    internal: skill.internal,
                    metadata: skill.metadata,
                })
                .collect())
        })
    }

    fn exclusions(
        &self,
        session: Uuid,
        project: Option<Uuid>,
    ) -> BoxFut<'_, Result<Vec<String>, HandlerError>> {
        Box::pin(async move { Ok(self.excluded(session, project).await?.into_iter().collect()) })
    }
}

impl DiscoveryExclusions for HubSkillMetadata {
    fn excluded_names(
        &self,
        project: Option<Uuid>,
        session: Uuid,
    ) -> Pin<Box<dyn Future<Output = Result<BTreeSet<String>, DomainError>> + Send + '_>> {
        Box::pin(async move {
            self.excluded(session, project)
                .await
                .map_err(DomainError::internal)
        })
    }
}

fn failed(message: &str) -> HandlerError {
    HandlerError::Handler {
        message: message.to_owned(),
    }
}
