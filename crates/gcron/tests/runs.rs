mod support;

use anyhow::Result;
use chrono::TimeDelta;
use gobby_core::domain_error::DomainErrorClass::Validation;
use gobby_cron::model::RunStatus;
use gobby_cron::runs::Runs;
use uuid::Uuid;

use support::{TestDb, fixed_now, seed_job, service_case};

#[tokio::test]
async fn run_history_hydrates_children_and_fences_project_scope() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let writer = &fixture.client;
    let reader = fixture.connect().await?;
    let now = fixed_now();
    let job = Uuid::new_v4();
    let other_job = Uuid::new_v4();
    seed_job(writer, job, fixture.project, "run-history", false, now).await?;
    seed_job(
        writer,
        other_job,
        fixture.other_project,
        "run-foreign",
        false,
        now,
    )
    .await?;
    let user = Uuid::new_v4();
    let machine = Uuid::new_v4();
    let other_machine = Uuid::new_v4();
    let session = Uuid::new_v4();
    let agent = Uuid::new_v4();
    let pipeline = Uuid::new_v4();
    writer.execute("INSERT INTO users (id, email, name, password_hash) VALUES ($1, 'cron@example.invalid', 'Cron fixture', 'fixture')", &[&user]).await?;
    writer
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $3), ($2, $3)",
            &[&machine, &other_machine, &user],
        )
        .await?;
    writer.execute("INSERT INTO sessions (id, external_id, machine_id, source, project_id) VALUES ($1, 'cron-fixture', $2, 'codex', $3)", &[&session, &machine, &fixture.project]).await?;
    writer.execute("INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, status, prompt) VALUES ($1, $2, $3, 'codex', 'running', 'fixture')", &[&agent, &machine, &session]).await?;
    writer.execute("INSERT INTO pipeline_executions (id, project_id, pipeline_name, status) VALUES ($1, $2, 'synthetic-flow', 'waiting_approval')", &[&pipeline, &fixture.project]).await?;

    let agent_run = Uuid::from_u128(12);
    let pipeline_run = Uuid::from_u128(11);
    let missing_child = Uuid::new_v4();
    let missing_run = Uuid::from_u128(13);
    let foreign_run = Uuid::new_v4();
    let older = now - TimeDelta::hours(1);
    writer.execute(
        "INSERT INTO cron_runs (id, cron_job_id, machine_id, triggered_at, status, agent_run_id, pipeline_execution_id, created_at)
         VALUES ($1, $5, $7, $9, 'dispatched', $11, NULL, $9),
                ($2, $5, $8, $9, 'dispatched', NULL, $12, $9),
                ($3, $5, $8, $9, 'dispatched', $13, NULL, $10),
                ($4, $6, $8, $9, 'completed', NULL, NULL, $9)",
        &[&agent_run, &pipeline_run, &missing_run, &foreign_run, &job, &other_job, &machine, &other_machine, &now, &older, &agent, &pipeline, &missing_child],
    ).await?;

    let first = Runs::list(&reader, fixture.project, job, Some(1), None).await?;
    assert_eq!(first.items.len(), 1);
    assert_eq!(first.items[0].id, agent_run.to_string());
    assert_eq!(first.items[0].status, RunStatus::Dispatched);
    let second = Runs::list(
        &reader,
        fixture.project,
        job,
        Some(1),
        first.next_cursor.as_deref(),
    )
    .await?;
    assert_eq!(second.items[0].id, pipeline_run.to_string());
    assert_eq!(second.items[0].machine_id, other_machine.to_string());
    for (run, case, child_id) in [
        (&first.items[0], "service_runs_list_agent_run_child", agent),
        (
            &second.items[0],
            "service_runs_list_pipeline_execution_child",
            pipeline,
        ),
    ] {
        let recording = service_case(case);
        let mut expected_child = recording["expect"]["result"][0]["child"].clone();
        expected_child["id"] = child_id.to_string().into();
        assert_eq!(serde_json::to_value(&run.child)?, expected_child);
    }
    let last = Runs::list(
        &reader,
        fixture.project,
        job,
        Some(1),
        second.next_cursor.as_deref(),
    )
    .await?;
    assert_eq!(last.items[0].id, missing_run.to_string());
    let child = last.items[0].child.as_ref().expect("missing child marker");
    assert!(child.missing && child.status.is_none() && !child.terminal);
    assert!(last.next_cursor.is_none());
    assert!(
        Runs::get(&reader, fixture.project, foreign_run)
            .await?
            .is_none()
    );
    assert!(
        Runs::get(&reader, fixture.other_project, pipeline_run)
            .await?
            .is_none()
    );
    assert!(
        Runs::list(
            &reader,
            fixture.other_project,
            job,
            None,
            first.next_cursor.as_deref()
        )
        .await?
        .items
        .is_empty()
    );
    assert_eq!(
        Runs::list(&reader, fixture.project, job, Some(201), None)
            .await
            .unwrap_err()
            .class(),
        Validation
    );
    assert_eq!(
        Runs::list(&reader, fixture.project, job, None, Some("not/a/cursor"))
            .await
            .unwrap_err()
            .class(),
        Validation
    );

    writer
        .execute(
            "UPDATE pipeline_executions SET status = 'completed' WHERE id = $1",
            &[&pipeline],
        )
        .await?;
    let changed = Runs::get(&reader, fixture.project, pipeline_run)
        .await?
        .expect("run");
    let child = changed.child.as_ref().expect("pipeline child");
    assert!(child.terminal && !child.missing);
    assert_eq!(child.status.as_deref(), Some("completed"));
    assert_eq!(changed.status, RunStatus::Dispatched);
    Ok(())
}
