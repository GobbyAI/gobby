use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use gobby_core::postgres_pool::Pool;
use gobby_pipelines::store::PipelineStore;
use gobby_templates::{EffectiveAgentDefinition, list_effective_agent_definitions};
use serde_json::Value;
use uuid::Uuid;

pub(super) struct ParentTask {
    pub id: Uuid,
    pub seq: Option<i64>,
    pub title: String,
    pub description: String,
    pub validation_criteria: Option<String>,
}

pub(super) async fn parent_task(pool: &Pool, project: Uuid, id: Uuid) -> Result<ParentTask> {
    let row = pool
        .get()
        .await?
        .query_opt(
            "SELECT seq_num::bigint, title, COALESCE(description, ''), validation_criteria FROM tasks
         WHERE id = $1 AND project_id = $2",
            &[&id, &project],
        )
        .await?
        .context("expansion parent task not found in the run project")?;
    Ok(ParentTask {
        id,
        seq: row.try_get(0)?,
        title: row.try_get(1)?,
        description: row.try_get(2)?,
        validation_criteria: row.try_get(3)?,
    })
}

pub(super) async fn tdd_skills(pool: Arc<Pool>, project: Uuid) -> Result<Vec<String>> {
    let definition = PipelineStore::from_shared_pool(pool)
        .get_by_name("expand-task", Some(project), false)
        .await
        .map_err(|error| anyhow::anyhow!("could not read expansion definition: {error:?}"))?;
    let Some(definition) = definition else {
        tracing::warn!(%project, "Expansion has no installed TDD skill list");
        return Ok(Vec::new());
    };
    ensure!(
        definition.enabled,
        "installed expansion definition is disabled"
    );
    let Some(default) = definition
        .definition_json
        .pointer("/inputs/tdd_skills/default")
    else {
        tracing::warn!(%project, "Expansion has no installed TDD skill list");
        return Ok(Vec::new());
    };
    serde_json::from_value(default.clone())
        .context("installed expansion TDD skills must be strings")
}

#[derive(Clone)]
pub(super) struct Agents(Arc<[EffectiveAgentDefinition]>);

impl Agents {
    pub async fn load(pool: &Pool, project: Uuid) -> Result<Self> {
        pool.read_snapshot(async |tx| {
            let definitions = list_effective_agent_definitions(tx, project)
                .await
                .map_err(|_| anyhow::anyhow!("could not read installed expansion agents"))?;
            Ok(Self(
                definitions
                    .into_iter()
                    .filter(|definition| {
                        definition.enabled
                            && definition
                                .body
                                .get("surfaces")
                                .is_none_or(|surfaces| includes(surfaces, "spawn"))
                    })
                    .collect(),
            ))
        })
        .await
    }

    pub fn select(
        &self,
        category: &str,
        domain: Option<&str>,
        assigned: Option<&str>,
    ) -> Option<String> {
        if let Some(name) = assigned
            && self
                .0
                .iter()
                .any(|definition| definition.identity.name == name)
        {
            return Some(name.to_owned());
        }
        let mut candidates = self.0.iter().filter(|definition| {
            let body = &definition.body;
            body.get("task_categories")
                .is_some_and(|value| includes(value, category))
                && (category != "code"
                    || body.get("implementation_domains").is_none_or(|value| {
                        value.as_array().is_some_and(|domains| {
                            domains.is_empty()
                                || domain.is_some_and(|domain| includes(value, domain))
                        })
                    }))
        });
        let candidate = candidates.next()?;
        candidates
            .next()
            .is_none()
            .then(|| candidate.identity.name.clone())
    }
}

fn includes(value: &Value, name: &str) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().any(|item| item.as_str() == Some(name)))
}
