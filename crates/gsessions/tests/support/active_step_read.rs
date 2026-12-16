use anyhow::Result;
use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::step_instances::{
    ActiveStepInstance, StepMetadata, StepWorkflowMetadata, StoredStepPolicy, active_step_instance,
    stored_step_policy,
};
use gobby_sessions::variables::step_variables;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::support::{PROJECT, SESSION, with_session};

/// A body that is valid under the name its row gives it.
const VALID_DEFINITION: &str =
    r#"{"prompts": {"agent": "synthetic"}, "workflows": {"rule_selectors": {}}}"#;

async fn read(pool: &Pool, session_id: Uuid) -> Result<Option<ActiveStepInstance>> {
    Ok(pool
        .transaction(None, async |txn| {
            active_step_instance(txn, session_id).await
        })
        .await?)
}

async fn read_policy(pool: &Pool, session_id: Uuid) -> Result<Option<StoredStepPolicy>> {
    Ok(pool
        .transaction(None, async |txn| stored_step_policy(txn, session_id).await)
        .await?)
}

#[test]
fn active_step_read_resolves_installed_metadata_and_preserves_snapshot() -> Result<()> {
    with_session("active", async |pool| {
        let client = pool.get().await?;
        client
            .batch_execute(&format!(
                r#"INSERT INTO agent_step_instances (id, session_id, agent_name, current_step,
                                                     snapshot_json)
                   VALUES (gen_random_uuid(), '{SESSION}', 'fixture-step-seat', 'wait',
                       '{{"steps":[{{"name":"wait","description":"snapshot"}}]}}');
                   INSERT INTO agent_definitions (id, project_id, name, definition_json)
                   VALUES (gen_random_uuid(), '{PROJECT}', 'fixture-step-seat',
                           '{VALID_DEFINITION}'),
                          (gen_random_uuid(), NULL, 'fixture-step-seat', '{VALID_DEFINITION}');
                   INSERT INTO agent_step_workflows
                       (id, agent_definition_id, steps_json, exit_condition)
                   SELECT gen_random_uuid(), id,
                       CASE WHEN project_id IS NULL THEN
                           '[{{"name":"wait","description":"global"}}]'::jsonb
                       ELSE
                           '[{{"name":"wait","description":"project",
                               "status_message":"Waiting","idle":true}}]'::jsonb
                       END, 'done'
                   FROM agent_definitions WHERE name = 'fixture-step-seat';"#
            ))
            .await?;

        let project = read(&pool, SESSION).await?;
        client
            .execute(
                "UPDATE agent_definitions SET deleted_at = now()
                 WHERE name = 'fixture-step-seat' AND project_id = $1",
                &[&PROJECT],
            )
            .await?;
        let global = read(&pool, SESSION).await?;
        client
            .execute(
                "UPDATE agent_definitions SET deleted_at = now()
                 WHERE name = 'fixture-step-seat' AND project_id IS NULL",
                &[],
            )
            .await?;
        let snapshot_only = read(&pool, SESSION).await?;
        client
            .execute(
                "UPDATE agent_step_instances SET enabled = false WHERE session_id = $1",
                &[&SESSION],
            )
            .await?;
        let disabled = read(&pool, SESSION).await?;
        let missing = read(&pool, Uuid::nil()).await?;

        let metadata = |description: &str, status_message: Option<&str>, idle, has_exit: bool| {
            StepWorkflowMetadata {
                steps: vec![StepMetadata {
                    name: "wait".into(),
                    description: Some(description.into()),
                    status_message: status_message.map(str::to_owned),
                    idle,
                }],
                exit_condition: has_exit.then(|| "done".into()),
            }
        };
        let instance = |installed| ActiveStepInstance {
            agent_name: "fixture-step-seat".into(),
            current_step: Some("wait".into()),
            snapshot: metadata("snapshot", None, false, false),
            installed,
        };
        assert_eq!(
            [project, global, snapshot_only, disabled, missing],
            [
                Some(instance(Some(metadata(
                    "project",
                    Some("Waiting"),
                    true,
                    true
                )))),
                Some(instance(Some(metadata("global", None, false, true)))),
                Some(instance(None)),
                None,
                None,
            ]
        );
        Ok(())
    })
}

/// `src/gobby/workflows/step_instances.py:149-163`, `:209-234`: the installed workflow counts only
/// under a definition that is valid as a whole, and a refused snapshot is no instance.
#[test]
fn active_step_read_validates_the_whole_definition_and_the_snapshot() -> Result<()> {
    with_session("active", async |pool| {
        let client = pool.get().await?;
        client
            .batch_execute(&format!(
                r#"INSERT INTO agent_step_instances (id, session_id, agent_name, current_step,
                                                     snapshot_json)
                   VALUES (gen_random_uuid(), '{SESSION}', 'fixture-step-seat', 'wait', '{{}}');
                   INSERT INTO agent_definitions (id, project_id, name, definition_json)
                   VALUES (gen_random_uuid(), '{PROJECT}', 'fixture-step-seat', '{{}}');
                   INSERT INTO agent_step_workflows (id, agent_definition_id, steps_json)
                   SELECT gen_random_uuid(), id, '[{{"name":"wait"}}]' FROM agent_definitions
                   WHERE name = 'fixture-step-seat';"#
            ))
            .await?;
        let definition: Value = serde_json::from_str(VALID_DEFINITION)?;
        let steps = json!([{"name": "wait"}]);
        let refused = json!([{"name": "wait", "allowed_tools": 7}]);
        let snapshot = json!({"steps": steps});
        let text = json!(snapshot.to_string());
        let refused_snapshot = json!({"steps": refused});
        // The last value: whether the installed workflow is read, or `None` for no instance.
        let rows = [
            ("all valid", &definition, &steps, &snapshot, Some(true)),
            ("snapshot as text", &definition, &steps, &text, Some(true)),
            (
                "refused step",
                &definition,
                &refused,
                &snapshot,
                Some(false),
            ),
            ("refused body", &json!({}), &steps, &snapshot, Some(false)),
            (
                "refused snapshot",
                &definition,
                &steps,
                &refused_snapshot,
                None,
            ),
        ];
        let mut answers = Vec::new();
        for (name, definition, steps, snapshot, _) in rows {
            for (statement, value) in [
                (
                    "UPDATE agent_definitions SET definition_json = $1",
                    definition,
                ),
                ("UPDATE agent_step_workflows SET steps_json = $1", steps),
                (
                    "UPDATE agent_step_instances SET snapshot_json = $1",
                    snapshot,
                ),
            ] {
                client.execute(statement, &[value]).await?;
            }
            let instance = read(&pool, SESSION).await?;
            answers.push((name, instance.map(|instance| instance.installed.is_some())));
        }
        assert_eq!(answers, rows.map(|(name, .., answer)| (name, answer)));
        Ok(())
    })
}

/// `src/gobby/workflows/step_instances.py:113-125`, `:160-176`, `:209-234`: only an accepted
/// installed workflow gives defaults, and only to an enabled instance. A refused snapshot is no
/// instance, enabled or not.
#[test]
fn step_variables_take_defaults_only_from_an_accepted_definition() -> Result<()> {
    with_session("active", async |pool| {
        let client = pool.get().await?;
        client
            .batch_execute(&format!(
                r#"INSERT INTO agent_step_instances (id, session_id, agent_name, current_step,
                                                     snapshot_json)
                   VALUES (gen_random_uuid(), '{SESSION}', 'fixture-step-seat', 'wait', '{{}}');
                   INSERT INTO agent_definitions (id, project_id, name, definition_json)
                   VALUES (gen_random_uuid(), '{PROJECT}', 'fixture-step-seat', '{{}}');
                   INSERT INTO agent_step_workflows (id, agent_definition_id, variables_json,
                                                     steps_json)
                   SELECT gen_random_uuid(), id, '{{"shared":"installed","only":"installed"}}',
                          '[{{"name":"wait"}}]'
                   FROM agent_definitions WHERE name = 'fixture-step-seat';"#
            ))
            .await?;
        let definition: Value = serde_json::from_str(VALID_DEFINITION)?;
        let no_definition = json!({});
        let steps = json!([{"name": "wait"}]);
        let refused = json!([{"name": "wait", "allowed_tools": 7}]);
        let snapshot = json!({"steps": steps, "variables": {"stale": "snapshot"}});
        let refused_snapshot = json!({"steps": refused});
        let stored = json!({"shared": "instance"});
        let text = json!(stored.to_string());
        let merged = json!({"shared": "instance", "only": "installed"});
        let (merged, alone) = (Some(&merged), Some(&stored));
        #[rustfmt::skip]
        let rows = [
            ("all valid", true, &definition, &steps, &snapshot, &stored, merged),
            ("variables as text", true, &definition, &steps, &snapshot, &text, merged),
            ("refused step", true, &definition, &refused, &snapshot, &stored, alone),
            ("refused body", true, &no_definition, &steps, &snapshot, &stored, alone),
            ("refused snapshot", true, &definition, &steps, &refused_snapshot, &stored, None),
            ("disabled", false, &definition, &steps, &snapshot, &stored, alone),
            ("disabled, refused snapshot", false, &definition, &steps, &refused_snapshot, &stored, None),
        ];
        let mut answers = Vec::new();
        for (name, enabled, definition, steps, snapshot, variables, _) in rows {
            client
                .execute(
                    "UPDATE agent_definitions SET definition_json = $1",
                    &[definition],
                )
                .await?;
            client
                .execute("UPDATE agent_step_workflows SET steps_json = $1", &[steps])
                .await?;
            client
                .execute(
                    "UPDATE agent_step_instances
                     SET enabled = $1, snapshot_json = $2, variables = $3",
                    &[&enabled, snapshot, variables],
                )
                .await?;
            let answer = pool
                .transaction(None, async |txn| step_variables(txn, SESSION).await)
                .await?;
            answers.push((name, answer.map(Value::Object)));
        }
        assert_eq!(
            answers,
            rows.map(|(name, .., answer)| (name, answer.cloned()))
        );
        Ok(())
    })
}

/// The snapshot here does not validate: the caller judges it, so this read still returns it.
#[test]
fn stored_step_policy_returns_the_workflows_as_stored() -> Result<()> {
    const INSTANCE: Uuid = Uuid::from_u128(605);
    const ENTERED: &str = "2000-01-01T00:00:00.000120Z";
    let entered: DateTime<Utc> = ENTERED.parse()?;
    with_session("active", async |pool| {
        let client = pool.get().await?;
        client
            .batch_execute(&format!(
                r#"INSERT INTO agent_step_instances (id, session_id, agent_name, current_step,
                                                     step_entered_at, total_action_count,
                                                     updated_at, variables, snapshot_json)
                   VALUES ('{INSTANCE}', '{SESSION}', 'fixture-step-seat', 'wait', '{ENTERED}', 9, '{ENTERED}',
                       '{{"count":2}}', '{{"steps":[{{"allowed_tools":7}}]}}');
                   INSERT INTO agent_definitions (id, project_id, name, definition_json)
                   VALUES (gen_random_uuid(), '{PROJECT}', 'fixture-step-seat',
                           '{{"mode":"project"}}'),
                          (gen_random_uuid(), NULL, 'fixture-step-seat', '{{"mode":"global"}}');
                   INSERT INTO agent_step_workflows
                       (id, agent_definition_id, variables_json, steps_json, exit_condition)
                   SELECT gen_random_uuid(), id, '{{"count":1,"hue":"red"}}'::jsonb,
                       CASE WHEN project_id IS NULL THEN '[{{"name":"global"}}]'::jsonb
                            ELSE '[{{"name":"wait","blocked_tools":["Write"]}}]'::jsonb END,
                       CASE WHEN project_id IS NULL THEN 'done' END
                   FROM agent_definitions WHERE name = 'fixture-step-seat';"#
            ))
            .await?;

        let mut reads = vec![read_policy(&pool, SESSION).await?];
        for scope in ["project_id IS NOT NULL", "project_id IS NULL"] {
            client
                .batch_execute(&format!(
                    "UPDATE agent_definitions SET deleted_at = now()
                     WHERE name = 'fixture-step-seat' AND {scope}"
                ))
                .await?;
            reads.push(read_policy(&pool, SESSION).await?);
        }
        client
            .execute(
                "UPDATE agent_step_instances SET enabled = false WHERE session_id = $1",
                &[&SESSION],
            )
            .await?;
        reads.push(read_policy(&pool, SESSION).await?);
        reads.push(read_policy(&pool, Uuid::nil()).await?);

        let policy = |definition: Option<Value>, installed: Option<Value>| {
            Some(StoredStepPolicy {
                id: INSTANCE,
                updated_at: entered,
                agent_name: "fixture-step-seat".into(),
                current_step: Some("wait".into()),
                step_entered_at: Some(entered),
                total_action_count: 9,
                variables: Map::from_iter([("count".to_owned(), json!(2))]),
                snapshot: json!({"steps": [{"allowed_tools": 7}]}),
                installed,
                definition,
            })
        };
        let installed = |steps: Value, exit_condition: Value| {
            Some(json!({
                "steps": steps,
                "variables": {"count": 1, "hue": "red"},
                "exit_condition": exit_condition,
            }))
        };
        assert_eq!(
            reads,
            vec![
                policy(
                    Some(json!({"mode": "project"})),
                    installed(
                        json!([{"name": "wait", "blocked_tools": ["Write"]}]),
                        Value::Null,
                    ),
                ),
                policy(
                    Some(json!({"mode": "global"})),
                    installed(json!([{"name": "global"}]), json!("done")),
                ),
                policy(None, None),
                None,
                None,
            ]
        );
        Ok(())
    })
}
