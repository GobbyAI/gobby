use anyhow::Result;
use gobby_core::postgres_pool::Pool;
use gobby_sessions::step_instances::{
    ActiveStepInstance, StepMetadata, StepWorkflowMetadata, active_step_instance,
};
use uuid::Uuid;

use super::support::{PROJECT, SESSION, with_session};

async fn read(pool: &Pool, session_id: Uuid) -> Result<Option<ActiveStepInstance>> {
    Ok(pool
        .transaction(None, async |txn| {
            active_step_instance(txn, session_id).await
        })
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
                   VALUES (gen_random_uuid(), '{PROJECT}', 'fixture-step-seat', '{{}}'),
                          (gen_random_uuid(), NULL, 'fixture-step-seat', '{{}}');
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
