use anyhow::{Result, ensure};
use gobby_agents::spawn_fact_sources::{
    SpawnFactReadError, SpawnFactSources, read_spawn_fact_sources,
};
use gobby_core::postgres_pool::Pool;
use gobby_templates::{Definition, DefinitionReadError};
use serde_json::{Value, json};
use uuid::Uuid;

#[path = "support/activation_db.rs"]
#[allow(
    dead_code,
    reason = "this binary uses only the shared activation database fixture"
)]
mod activation_db;

use activation_db::{OTHER, PROJECT, SESSION, batch, owner_ddl, with_db};

async fn seed_definition(
    pool: &Pool,
    name: &str,
    project: Option<Uuid>,
    model: &Value,
) -> Result<()> {
    let body = json!({
        "model": model,
        "prompts": {"agent": "Synthetic spawn fixture."},
        "workflows": {"rule_selectors": {}},
    });
    pool.get()
        .await?
        .execute(
            "INSERT INTO agent_definitions (id, name, project_id, enabled, definition_json, source)
             VALUES ($1, $2, $3, true, $4, 'custom')",
            &[&Uuid::new_v4(), &name, &project, &body],
        )
        .await?;
    Ok(())
}

async fn read(
    pool: &Pool,
    name: &str,
    project: Option<Uuid>,
    caller: Option<Uuid>,
    parent: Option<Uuid>,
) -> Result<SpawnFactSources> {
    pool.read_snapshot(async |tx| {
        Ok(read_spawn_fact_sources(tx, name, project, caller, parent).await?)
    })
    .await
}

#[test]
fn project_definition_takes_precedence_over_global() -> Result<()> {
    with_db(async |pool| {
        let name = "synthetic-shadow";
        seed_definition(&pool, name, None, &json!("global-model")).await?;
        seed_definition(&pool, name, Some(PROJECT), &json!("project-model")).await?;

        for (project, model) in [(Some(PROJECT), "project-model"), (None, "global-model")] {
            let facts = read(&pool, name, project, None, None).await?;
            let Definition::Found(definition) = facts.definition else {
                panic!("expected effective definition for project {project:?}");
            };
            assert_eq!(
                definition.identity.project_id,
                project.map(|id| id.to_string())
            );
            assert_eq!(definition.body.normalized()["model"], model);
        }
        Ok(())
    })
}

#[test]
fn invalid_definition_is_distinct_from_a_missing_definition() -> Result<()> {
    with_db(async |pool| {
        let name = "synthetic-invalid";
        let missing = read(&pool, name, Some(PROJECT), None, None).await?;
        assert!(matches!(missing.definition, Definition::Missing));

        seed_definition(&pool, name, Some(PROJECT), &json!({})).await?;
        let invalid = read(&pool, name, Some(PROJECT), None, None).await?;
        assert!(matches!(invalid.definition, Definition::Invalid));
        Ok(())
    })
}

#[test]
fn caller_and_parent_sources_are_read_independently() -> Result<()> {
    with_db(async |pool| {
        batch(
            &pool,
            &format!("UPDATE sessions SET source = 'pipeline' WHERE id = '{SESSION}';"),
        )
        .await?;

        for (caller, source) in [
            (Some(SESSION), Some("pipeline")),
            (Some(Uuid::new_v4()), None),
            (None, None),
        ] {
            let facts = read(
                &pool,
                "synthetic-missing",
                Some(PROJECT),
                caller,
                Some(OTHER),
            )
            .await?;
            assert_eq!(facts.caller_source.as_deref(), source);
            assert_eq!(facts.parent_source.as_deref(), Some("codex"));
        }
        Ok(())
    })
}

#[test]
fn definition_query_failure_is_returned() -> Result<()> {
    with_db(async |pool| {
        owner_ddl(
            &pool,
            "ALTER TABLE agent_definitions RENAME TO hidden_agent_definitions;",
        )
        .await?;
        let result = read(&pool, "synthetic-missing", Some(PROJECT), None, None).await;
        ensure!(
            matches!(
                result.as_ref().err().and_then(anyhow::Error::downcast_ref),
                Some(SpawnFactReadError::Definition(DefinitionReadError::Failed))
            ),
            "expected typed definition query failure"
        );
        Ok(())
    })
}
