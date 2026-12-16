//! The stored agent definition rows behind the native rule driver's definition port
//! (`session_agent_definition` in `src/gobby/workflows/agent_resolver.py`, and
//! `AgentDefinitionManager.get_by_name`).

use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_sessions::variables::effective_agent_role;
use gobby_templates::agent_model::{AgentDefinitionBody, InputMode, ValidationIssue};
use gobby_templates::{EffectiveAgentDefinition, read_named_agent_definition};
use gobby_workflows::condition::HelperError;
use gobby_workflows::condition::rule_queries::{
    AgentDefinitions, DefinitionRecord, InvalidDefinition, QueryFuture, RuleSelection,
};
use gobby_workflows::engine::native_driver::DefinitionReads;
use serde_json::{Map, Value};
use uuid::Uuid;

#[cfg(test)]
#[path = "hook_definition_reads_tests.rs"]
mod tests;

/// Opens a reader of the stored definition rows for each pass.
pub fn hook_definition_reads(pool: Arc<Pool>) -> DefinitionReads {
    Arc::new(move || {
        Box::new(HookDefinitionReads {
            pool: Arc::clone(&pool),
        })
    })
}

struct HookDefinitionReads {
    pool: Arc<Pool>,
}

impl HookDefinitionReads {
    /// The session's project, or `None` when the session is unknown or has none.
    async fn session_project(&self, session: Uuid) -> Result<Option<Uuid>, HelperError> {
        let client = self.pool.get().await.map_err(|_| HelperError::Exception)?;
        let row = client
            .query_opt("SELECT project_id FROM sessions WHERE id = $1", &[&session])
            .await
            .map_err(|_| HelperError::Exception)?;
        row.map_or(Ok(None), |row| {
            row.try_get(0).map_err(|_| HelperError::Exception)
        })
    }
}

impl AgentDefinitions for HookDefinitionReads {
    fn session_definition<'a>(
        &'a mut self,
        session_id: &'a str,
    ) -> QueryFuture<'a, Option<DefinitionRecord>> {
        Box::pin(async move {
            let Ok(session) = session_id.parse::<Uuid>() else {
                return Ok(None);
            };
            let Some(project) = self.session_project(session).await? else {
                return Ok(None);
            };
            let role = effective_agent_role(&self.pool, session, Some(project))
                .await
                .map_err(|_| HelperError::Exception)?;
            let Some(Some(Value::String(name))) = role else {
                return Ok(None);
            };
            if name.is_empty() {
                return Ok(None);
            }
            let row = read_named_agent_definition(&self.pool, &name, Some(&project.to_string()))
                .await
                .map_err(|_| HelperError::Exception)?;
            Ok(row
                .filter(|row| row.enabled)
                .and_then(|row| record(row, NameSource::Row).ok()))
        })
    }

    fn named_definition<'a>(
        &'a mut self,
        name: &'a str,
        project_id: Option<&'a str>,
    ) -> QueryFuture<'a, Option<Result<DefinitionRecord, InvalidDefinition>>> {
        Box::pin(async move {
            let row = read_named_agent_definition(&self.pool, name, project_id)
                .await
                .map_err(|_| HelperError::Exception)?;
            Ok(row.map(|row| record(row, NameSource::Body)))
        })
    }
}

/// Which name a validated body carries.
pub(crate) enum NameSource {
    /// The row's name replaces the body's (`session_agent_definition`).
    Row,
    /// The body's name, falling back to the row's.
    Body,
}

/// Validates a stored body as `AgentDefinitionBody` does and keeps the fields rules read.
/// The body never reaches an error or a log: it can hold a plaintext credential.
pub(crate) fn record(
    row: EffectiveAgentDefinition,
    name_source: NameSource,
) -> Result<DefinitionRecord, InvalidDefinition> {
    let EffectiveAgentDefinition {
        identity,
        enabled,
        body,
    } = row;
    let terminal_backend = body.contains_key("terminal_backend");
    let Ok(valid) = validate_installed_body(body, &identity.name, name_source) else {
        return Err(InvalidDefinition { terminal_backend });
    };
    let body = valid.normalized();
    Ok(DefinitionRecord {
        name: identity.name,
        enabled,
        terminal_backend,
        capabilities: strings(&body["capabilities"]),
        direct_integration_commit_paths: strings(&body["direct_integration_commit_paths"]),
        spawnable_agents: strings(&body["spawnable_agents"]),
        spawner_capabilities: strings(&body["spawner_capabilities"]),
        fallback_agent: body["fallback_agent"].as_str().map(str::to_owned),
        send_message_targets: strings(&body["send_message_targets"]),
        rule_selection: installed_rule_selection(&valid),
    })
}

pub(crate) fn validate_installed_body(
    mut body: Map<String, Value>,
    row_name: &str,
    name_source: NameSource,
) -> Result<AgentDefinitionBody, Vec<ValidationIssue>> {
    let row_name = Value::String(row_name.to_owned());
    match name_source {
        NameSource::Row => {
            body.insert("name".to_owned(), row_name);
        }
        NameSource::Body => {
            body.entry("name").or_insert(row_name);
        }
    }
    AgentDefinitionBody::validate(Value::Object(body), InputMode::IgnoreExtras)
}

pub(crate) fn installed_rule_selection(definition: &AgentDefinitionBody) -> RuleSelection {
    let body = definition.normalized();
    let workflows = &body["workflows"];
    RuleSelection {
        name: body["name"].as_str().unwrap_or_default().to_owned(),
        rules: strings(&workflows["rules"]),
        include: strings(&workflows["rule_selectors"]["include"]),
        exclude: strings(&workflows["rule_selectors"]["exclude"]),
    }
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}
