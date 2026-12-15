use anyhow::{Result, anyhow};
use gobby_agents::step_instances::{
    StepInstanceError, StepInstanceState, insert_step_instance, step_instance_state,
};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::variables::StepInstanceMutation;
use gobby_templates::agent_model::{AgentDefinitionBody, InputMode};
use serde_json::{Value, json};
use uuid::{Uuid, Version};

use crate::db::{OTHER, SESSION, with_db};

fn fixture() -> Result<Value> {
    Ok(serde_json::from_str(include_str!(
        "../fixtures/step_instances/expected.json"
    ))?)
}

fn normalize(raw: &Value) -> Result<Value> {
    let body = AgentDefinitionBody::validate(raw.clone(), InputMode::IgnoreExtras)
        .map_err(|issues| anyhow!("invalid fixture body: {issues:?}"))?;
    Ok(body.normalized().clone())
}

async fn state(pool: &Pool, session_id: Uuid) -> Result<StepInstanceState> {
    pool.transaction(None, async |txn| {
        Ok(step_instance_state(txn, session_id).await?)
    })
    .await
}

async fn insert(
    pool: &Pool,
    session_id: Uuid,
    body: &Value,
    workflow_id: Option<Uuid>,
) -> Result<()> {
    pool.transaction(Some(&StepInstanceMutation::new(session_id)), async |txn| {
        insert_step_instance(txn, session_id, body, workflow_id).await?;
        Ok(())
    })
    .await
}

#[test]
fn lookup_reports_absent_present_and_corrupt() -> Result<()> {
    with_db(async |pool| {
        assert_eq!(state(&pool, SESSION).await?, StepInstanceState::Absent);
        let fixture = fixture()?;
        let snapshot = &fixture["row"]["snapshot_json"];
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO agent_step_instances
                (id, session_id, agent_name, enabled, current_step, snapshot_json)
             VALUES (gen_random_uuid(), $1, 'fixture-lookup-agent', false, 'fixture-collect', $2)",
                &[&SESSION, &snapshot],
            )
            .await?;
        assert_eq!(
            state(&pool, SESSION).await?,
            StepInstanceState::Present {
                agent_name: "fixture-lookup-agent".into(),
                current_step: Some("fixture-collect".into()),
            },
            "disabled instances are still present"
        );

        for corrupt in [
            Value::String(snapshot.to_string()),
            Value::Null,
            json!({}),
            json!({"steps": []}),
        ] {
            client
                .execute(
                    "UPDATE agent_step_instances SET snapshot_json = $2 WHERE session_id = $1",
                    &[&SESSION, &corrupt],
                )
                .await?;
            assert_eq!(state(&pool, SESSION).await?, StepInstanceState::Corrupt);
        }
        Ok(())
    })
}

#[test]
fn insert_writes_pythons_row() -> Result<()> {
    with_db(async |pool| {
        let fixture = fixture()?;
        let expected = &fixture["row"];
        let session_id =
            Uuid::parse_str(expected["session_id"].as_str().expect("fixture session ID"))?;
        let workflow_id = Uuid::parse_str(
            expected["agent_step_workflow_id"]
                .as_str()
                .expect("fixture workflow ID"),
        )?;
        let body = normalize(&fixture["body"])?;
        let workflow = &body["step_workflow"];
        let agent_name = body["name"].as_str().expect("fixture agent name");
        let agent_id = Uuid::new_v4();
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
             SELECT $1, 'fixture-recorded-session', machine_id, source, project_id, 11
               FROM sessions WHERE id = $2",
                &[&session_id, &SESSION],
            )
            .await?;
        client
            .execute(
                "INSERT INTO agent_definitions (id, name, definition_json, source)
             VALUES ($1, $2, $3, 'custom')",
                &[&agent_id, &agent_name, &body],
            )
            .await?;
        let exit_condition = workflow["exit_condition"].as_str();
        client
            .execute(
                "INSERT INTO agent_step_workflows
                (id, agent_definition_id, steps_json, variables_json, exit_condition)
             VALUES ($1, $2, $3, $4, $5)",
                &[
                    &workflow_id,
                    &agent_id,
                    &workflow["steps"],
                    &workflow["variables"],
                    &exit_condition,
                ],
            )
            .await?;

        insert(&pool, session_id, &body, Some(workflow_id)).await?;
        let row = client
            .query_opt(
                "SELECT id, created_at = updated_at,
                    to_jsonb(i) - ARRAY['id', 'created_at', 'updated_at']
             FROM agent_step_instances AS i WHERE session_id = $1",
                &[&session_id],
            )
            .await?;
        assert!(
            row.is_some(),
            "insert must persist the recorded session's step instance"
        );
        let row = row.unwrap();
        assert_eq!(&row.get::<_, Value>(2), expected);
        assert_eq!(row.get::<_, Uuid>(0).get_version(), Some(Version::Random));
        assert!(row.get::<_, bool>(1), "database timestamps agree on insert");

        insert(&pool, OTHER, &body, None).await?;
        let row = client
            .query_one(
                "SELECT agent_step_workflow_id FROM agent_step_instances WHERE session_id = $1",
                &[&OTHER],
            )
            .await?;
        assert_eq!(row.get::<_, Option<Uuid>>(0), None);
        Ok(())
    })
}

#[test]
fn insert_refuses_a_body_without_steps() -> Result<()> {
    with_db(async |pool| {
        let mut raw = fixture()?["body"].clone();
        raw.as_object_mut()
            .expect("fixture body")
            .remove("step_workflow");
        let body = normalize(&raw)?;
        let result = insert(&pool, SESSION, &body, None).await;
        assert!(
            matches!(
                result,
                Err(error) if matches!(error.downcast_ref::<StepInstanceError>(), Some(StepInstanceError::MissingSteps))
            ),
            "a normalized body without steps must be refused"
        );
        let row = pool
            .get()
            .await?
            .query_opt(
                "SELECT id FROM agent_step_instances WHERE session_id = $1",
                &[&SESSION],
            )
            .await?;
        assert!(row.is_none(), "refusal writes no step instance");
        Ok(())
    })
}

#[test]
fn second_insert_leaves_the_first_row() -> Result<()> {
    with_db(async |pool| {
        let fixture = fixture()?;
        let body = normalize(&fixture["body"])?;
        let snapshot = &fixture["row"]["snapshot_json"];
        let client = pool.get().await?;
        let first: Value = client.query_one(
            "INSERT INTO agent_step_instances AS i
                (id, session_id, agent_name, enabled, current_step, snapshot_json, total_action_count)
             VALUES (gen_random_uuid(), $1, 'fixture-first-agent', false, 'fixture-finish', $2, 3)
             RETURNING to_jsonb(i)",
            &[&SESSION, &snapshot],
        ).await?.get(0);

        let result = insert(&pool, SESSION, &body, None).await;
        assert!(
            matches!(
                result,
                Err(error) if matches!(error.downcast_ref::<StepInstanceError>(), Some(StepInstanceError::Database))
            ),
            "a second insert for the same session must fail"
        );
        let stored: Value = client
            .query_one(
                "SELECT to_jsonb(i) FROM agent_step_instances AS i WHERE session_id = $1",
                &[&SESSION],
            )
            .await?
            .get(0);
        assert_eq!(
            stored, first,
            "the duplicate insert preserves the entire first row"
        );
        Ok(())
    })
}
