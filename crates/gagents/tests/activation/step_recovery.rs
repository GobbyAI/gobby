use std::time::Duration;

use anyhow::{Result, anyhow};
use gobby_agents::step_recovery::{StepRecovery, StepRecoveryError, recover_step_instance};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::variables::StepInstanceMutation;
use gobby_templates::DefinitionReadError;
use gobby_templates::agent_model::{AgentDefinitionBody, InputMode};
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

use crate::db::{OTHER, PROJECT, SESSION, put_variables, with_db};

const FIRST: &str = "fixture-recovery-first";
const SECOND: &str = "fixture-recovery-second";
const NO_STEPS: &str = "fixture-recovery-no-steps";

struct DefinitionSeed {
    id: Uuid,
    step_workflow_id: Option<Uuid>,
}

impl DefinitionSeed {
    fn recovered(&self, name: &str) -> StepRecovery {
        StepRecovery::Recovered {
            agent_name: name.into(),
            definition_id: self.id.to_string(),
            step_workflow_id: self.step_workflow_id,
        }
    }
}

fn body() -> Value {
    json!({"prompts": {"agent": "Fixture recovery."}, "workflows": {"rule_selectors": {}}})
}

fn workflow(first_step: &str) -> Value {
    json!({
        "steps": [{"name": first_step}, {"name": "fixture-finish"}],
        "variables": {"fixture_count": 3, "fixture_ready": false},
        "exit_condition": "vars.fixture_done",
    })
}

fn normalized_snapshot(name: &str, workflow: &Value) -> Result<Value> {
    let mut raw = body();
    raw["name"] = json!(name);
    raw["step_workflow"] = workflow.clone();
    let validated = AgentDefinitionBody::validate(raw, InputMode::IgnoreExtras)
        .map_err(|issues| anyhow!("invalid step fixture: {issues:?}"))?;
    Ok(validated.normalized()["step_workflow"].clone())
}

fn variables(name: &str) -> Map<String, Value> {
    Map::from_iter([("_agent_type".into(), json!(name))])
}

async fn seed_definition(
    pool: &Pool,
    name: &str,
    project_id: Option<Uuid>,
    enabled: bool,
    body: &Value,
    workflow: Option<&Value>,
) -> Result<DefinitionSeed> {
    let client = pool.get().await?;
    let id = Uuid::new_v4();
    client
        .execute(
            "INSERT INTO agent_definitions (id, name, project_id, enabled, definition_json, source)
             VALUES ($1, $2, $3, $4, $5, 'custom')",
            &[&id, &name, &project_id, &enabled, body],
        )
        .await?;
    let mut step_workflow_id = None;
    if let Some(workflow) = workflow {
        let workflow_id = Uuid::new_v4();
        let exit = workflow["exit_condition"].as_str();
        client
            .execute(
                "INSERT INTO agent_step_workflows
                    (id, agent_definition_id, steps_json, variables_json, exit_condition)
                 VALUES ($1, $2, $3, $4, $5)",
                &[
                    &workflow_id,
                    &id,
                    &workflow["steps"],
                    &workflow["variables"],
                    &exit,
                ],
            )
            .await?;
        step_workflow_id = Some(workflow_id);
    }
    Ok(DefinitionSeed {
        id,
        step_workflow_id,
    })
}

async fn stored_instance(pool: &Pool, session_id: Uuid) -> Result<Option<Value>> {
    let row = pool
        .get()
        .await?
        .query_opt(
            "SELECT to_jsonb(i) FROM agent_step_instances AS i WHERE session_id = $1",
            &[&session_id],
        )
        .await?;
    Ok(row.map(|row| row.get(0)))
}

async fn seed_instance(pool: &Pool, snapshot: &Value) -> Result<Value> {
    let row = pool
        .get()
        .await?
        .query_one(
            "INSERT INTO agent_step_instances AS i
                (id, session_id, agent_name, enabled, current_step, snapshot_json)
             VALUES (gen_random_uuid(), $1, $2, FALSE, 'fixture-begin', $3)
             RETURNING to_jsonb(i)",
            &[&SESSION, &FIRST, snapshot],
        )
        .await?;
    Ok(row.get(0))
}

#[test]
fn recovery_inserts_the_declared_steps() -> Result<()> {
    with_db(async |pool| {
        let steps = workflow("fixture-begin");
        let definition = seed_definition(&pool, FIRST, None, true, &body(), Some(&steps)).await?;
        let snapshot = variables(FIRST);
        put_variables(&pool, &json!(snapshot)).await?;

        let outcome = recover_step_instance(&pool, SESSION, Some(PROJECT), &snapshot).await?;
        assert_eq!(
            outcome,
            definition.recovered(FIRST),
            "recover the declared workflow and its identity"
        );
        let stored = stored_instance(&pool, SESSION)
            .await?
            .expect("recovered row");
        assert_eq!(stored["agent_name"], FIRST);
        assert_eq!(stored["current_step"], "fixture-begin");
        assert_eq!(
            stored["agent_step_workflow_id"],
            json!(definition.step_workflow_id.map(|id| id.to_string()))
        );
        assert_eq!(stored["variables"], steps["variables"]);
        assert_eq!(stored["snapshot_json"], normalized_snapshot(FIRST, &steps)?);

        let repeated = recover_step_instance(&pool, SESSION, Some(PROJECT), &snapshot).await?;
        assert_eq!(repeated, StepRecovery::Unchanged);
        assert_eq!(stored_instance(&pool, SESSION).await?, Some(stored));
        Ok(())
    })
}

#[test]
fn recovery_uses_the_stored_agent_type() -> Result<()> {
    with_db(async |pool| {
        let first = seed_definition(
            &pool,
            FIRST,
            None,
            true,
            &body(),
            Some(&workflow("fixture-begin")),
        )
        .await?;
        let second = seed_definition(
            &pool,
            SECOND,
            None,
            true,
            &body(),
            Some(&workflow("fixture-new-step")),
        )
        .await?;
        put_variables(&pool, &json!(variables(SECOND))).await?;
        for snapshot in [
            Map::new(),
            variables(""),
            variables("default"),
            Map::from_iter([("_agent_type".into(), json!(7))]),
        ] {
            let outcome = recover_step_instance(&pool, SESSION, Some(PROJECT), &snapshot).await?;
            assert_eq!(outcome, StepRecovery::Unchanged);
            assert!(stored_instance(&pool, SESSION).await?.is_none());
        }
        put_variables(&pool, &json!(variables("default"))).await?;
        let stale = variables(FIRST);
        let outcome = recover_step_instance(&pool, SESSION, Some(PROJECT), &stale).await?;
        assert_eq!(outcome, StepRecovery::Unchanged);
        assert!(stored_instance(&pool, SESSION).await?.is_none());

        put_variables(&pool, &json!(variables(SECOND))).await?;
        let outcome = recover_step_instance(&pool, SESSION, Some(PROJECT), &stale).await?;
        assert_eq!(
            outcome,
            second.recovered(SECOND),
            "stored agent type overrides the caller snapshot"
        );
        let stored = stored_instance(&pool, SESSION)
            .await?
            .expect("stored agent's instance");
        assert_eq!(stored["agent_name"], SECOND);

        pool.get()
            .await?
            .execute(
                "INSERT INTO session_variable_defaults (id, name, enabled, default_value)
             VALUES (gen_random_uuid(), '_agent_type', TRUE, $1)",
                &[&json!(FIRST)],
            )
            .await?;
        let outcome =
            recover_step_instance(&pool, OTHER, Some(PROJECT), &variables(SECOND)).await?;
        assert_eq!(outcome, first.recovered(FIRST));
        let stored = stored_instance(&pool, OTHER)
            .await?
            .expect("default agent's instance");
        assert_eq!(stored["agent_name"], FIRST);
        Ok(())
    })
}

#[test]
fn recovery_resolves_in_the_sessions_project() -> Result<()> {
    with_db(async |pool| {
        let global = seed_definition(
            &pool,
            FIRST,
            None,
            true,
            &body(),
            Some(&workflow("fixture-global-step")),
        )
        .await?;
        let project = seed_definition(
            &pool,
            FIRST,
            Some(PROJECT),
            false,
            &body(),
            Some(&workflow("fixture-project-step")),
        )
        .await?;
        let snapshot = variables(FIRST);
        pool.get()
            .await?
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $3), ($2, $3)",
                &[&SESSION, &OTHER, &json!(snapshot)],
            )
            .await?;

        let outcome = recover_step_instance(&pool, SESSION, Some(PROJECT), &snapshot).await?;
        assert_eq!(
            outcome,
            project.recovered(FIRST),
            "the disabled project definition takes precedence"
        );
        assert_eq!(
            stored_instance(&pool, SESSION).await?.expect("project row")["current_step"],
            "fixture-project-step"
        );
        let outcome = recover_step_instance(&pool, OTHER, None, &snapshot).await?;
        assert_eq!(outcome, global.recovered(FIRST));
        assert_eq!(
            stored_instance(&pool, OTHER).await?.expect("global row")["current_step"],
            "fixture-global-step"
        );
        Ok(())
    })
}

#[test]
fn recovery_reports_definitions_it_cannot_use() -> Result<()> {
    with_db(async |pool| {
        let invalid = "fixture-recovery-invalid";
        seed_definition(&pool, NO_STEPS, None, true, &body(), None).await?;
        seed_definition(&pool, invalid, None, true, &json!({"workflows": 5}), None).await?;
        for name in ["fixture-recovery-missing", NO_STEPS] {
            let snapshot = variables(name);
            put_variables(&pool, &json!(snapshot)).await?;
            let outcome = recover_step_instance(&pool, SESSION, Some(PROJECT), &snapshot).await?;
            assert_eq!(outcome, StepRecovery::Unchanged);
            assert!(stored_instance(&pool, SESSION).await?.is_none());
        }

        let snapshot = variables(invalid);
        put_variables(&pool, &json!(snapshot)).await?;
        let outcome = recover_step_instance(&pool, SESSION, Some(PROJECT), &snapshot).await?;
        assert_eq!(
            outcome,
            StepRecovery::InvalidDefinition {
                agent_name: invalid.into()
            },
            "report the invalid definition by name"
        );
        assert!(stored_instance(&pool, SESSION).await?.is_none());
        Ok(())
    })
}

#[test]
fn corrupt_instance_fails_only_with_steps() -> Result<()> {
    with_db(async |pool| {
        seed_definition(&pool, NO_STEPS, None, true, &body(), None).await?;
        seed_definition(
            &pool,
            FIRST,
            None,
            true,
            &body(),
            Some(&workflow("fixture-begin")),
        )
        .await?;
        let original = seed_instance(&pool, &json!({})).await?;
        let snapshot = variables(NO_STEPS);
        put_variables(&pool, &json!(snapshot)).await?;
        let outcome = recover_step_instance(&pool, SESSION, Some(PROJECT), &snapshot).await?;
        assert_eq!(outcome, StepRecovery::Unchanged);
        assert_eq!(
            stored_instance(&pool, SESSION).await?.as_ref(),
            Some(&original)
        );

        let snapshot = variables(FIRST);
        put_variables(&pool, &json!(snapshot)).await?;
        let outcome = recover_step_instance(&pool, SESSION, Some(PROJECT), &snapshot).await;
        assert!(
            matches!(outcome, Err(StepRecoveryError::CorruptInstance)),
            "refuse recovery over a corrupt row when the definition declares steps: {outcome:?}"
        );
        assert_eq!(stored_instance(&pool, SESSION).await?, Some(original));
        Ok(())
    })
}

#[test]
fn terminal_backend_fails_only_without_an_instance() -> Result<()> {
    with_db(async |pool| {
        let mut retired = body();
        retired["terminal_backend"] = json!("fixture-backend");
        seed_definition(&pool, FIRST, None, true, &retired, None).await?;
        let snapshot = variables(FIRST);
        pool.get()
            .await?
            .execute(
                "INSERT INTO session_variables (session_id, variables) VALUES ($1, $3), ($2, $3)",
                &[&SESSION, &OTHER, &json!(snapshot)],
            )
            .await?;
        let original = seed_instance(
            &pool,
            &normalized_snapshot(FIRST, &workflow("fixture-begin"))?,
        )
        .await?;
        let outcome = recover_step_instance(&pool, SESSION, Some(PROJECT), &snapshot).await?;
        assert_eq!(outcome, StepRecovery::Unchanged);
        assert_eq!(stored_instance(&pool, SESSION).await?, Some(original));

        let outcome = recover_step_instance(&pool, OTHER, Some(PROJECT), &snapshot).await;
        assert!(
            matches!(
                outcome,
                Err(StepRecoveryError::Definition(
                    DefinitionReadError::RetiredTerminalBackend
                ))
            ),
            "refuse a retired backend when the instance is missing: {outcome:?}"
        );
        assert!(stored_instance(&pool, OTHER).await?.is_none());
        Ok(())
    })
}

async fn wait_for_step_lock(pool: &Pool, key: &str) -> Result<()> {
    let client = pool.get().await?;
    loop {
        let waiting: bool = client
            .query_one(
                "SELECT EXISTS (
                SELECT 1 FROM pg_locks
                WHERE locktype = 'advisory' AND NOT granted AND objsubid = 1
                  AND database = (SELECT oid FROM pg_database WHERE datname = current_database())
                  AND ((classid::bigint << 32) | objid::bigint) = hashtext($1)::bigint
             )",
                &[&key],
            )
            .await?
            .get(0);
        if waiting {
            return Ok(());
        }
        tokio::task::yield_now().await;
    }
}

#[test]
fn recovery_waits_for_an_identity_change() -> Result<()> {
    with_db(async |pool| {
        seed_definition(
            &pool,
            FIRST,
            None,
            true,
            &body(),
            Some(&workflow("fixture-old-step")),
        )
        .await?;
        let second = seed_definition(
            &pool,
            SECOND,
            None,
            true,
            &body(),
            Some(&workflow("fixture-new-step")),
        )
        .await?;
        let stale = variables(FIRST);
        put_variables(&pool, &json!(stale)).await?;
        let updated = json!(variables(SECOND));
        let locked = Notify::new();
        let release = Notify::new();
        let key = format!("agent_step_instance:{SESSION}");
        let lock = StepInstanceMutation::new(SESSION);

        let change = pool.transaction(Some(&lock), async |txn| {
            txn.execute(
                "UPDATE session_variables SET variables = $2 WHERE session_id = $1",
                &[&SESSION, &updated],
            )
            .await?;
            locked.notify_one();
            release.notified().await;
            Ok::<(), anyhow::Error>(())
        });
        let recover = async {
            locked.notified().await;
            let recovery = recover_step_instance(&pool, SESSION, Some(PROJECT), &stale);
            tokio::pin!(recovery);
            let (saw_wait, outcome) = tokio::select! {
                result = &mut recovery => {
                    release.notify_one();
                    (false, result?)
                }
                seen = wait_for_step_lock(&pool, &key) => {
                    seen?;
                    release.notify_one();
                    (true, recovery.await?)
                }
            };
            Ok::<_, anyhow::Error>((saw_wait, outcome))
        };
        let ((), (saw_wait, outcome)) = tokio::time::timeout(Duration::from_secs(12), async {
            tokio::try_join!(change, recover)
        })
        .await??;
        assert_eq!(
            outcome,
            second.recovered(SECOND),
            "re-read the new identity after acquiring the step lock"
        );
        assert!(saw_wait, "recovery must wait on the session's step lock");
        let stored = stored_instance(&pool, SESSION)
            .await?
            .expect("new identity's instance");
        assert_eq!(stored["agent_name"], SECOND);
        assert_eq!(stored["current_step"], "fixture-new-step");
        Ok(())
    })
}
