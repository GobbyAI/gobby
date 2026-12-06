#[path = "support/dispatch.rs"]
mod dispatch;
mod support;

use anyhow::Result;
use dispatch::{DispatchFixture, dispatched};
use gobby_cron::model::RunStatus;
use gobby_cron::scheduler::Scheduler;
use support::{fixed_now, service_case};
use uuid::Uuid;

async fn persist_execution(fixture: &DispatchFixture, run: Uuid, project: Uuid) -> Result<Uuid> {
    let execution = Uuid::new_v4();
    fixture
        .writer
        .execute(
            "INSERT INTO pipeline_executions (id, project_id, pipeline_name, status)
         VALUES ($1, $2, 'synthetic-flow', 'waiting_approval')",
            &[&execution, &project],
        )
        .await?;
    fixture
        .writer
        .execute(
            "UPDATE cron_runs SET pipeline_execution_id = $2 WHERE id = $1",
            &[&run, &execution],
        )
        .await?;
    Ok(execution)
}

#[tokio::test]
async fn pipeline_gates_precede_side_effects() -> Result<()> {
    let Some(mut fixture) = DispatchFixture::open("pipeline").await? else {
        return Ok(());
    };
    let run = fixture.admit().await?;
    let unlinked = fixture
        .scheduler
        .finish(&mut fixture.writer, run, dispatched(), fixed_now())
        .await;
    assert!(
        !matches!(unlinked, Ok(true)),
        "a reply with no execution must not finalize"
    );
    assert_eq!(fixture.run(run).await?.status, RunStatus::Pending);
    let execution = persist_execution(&fixture, run, fixture.db.other_project).await?;
    let foreign = fixture
        .scheduler
        .finish(&mut fixture.writer, run, dispatched(), fixed_now())
        .await;
    assert!(
        !matches!(foreign, Ok(true)),
        "a foreign execution must not finalize"
    );
    fixture.scheduler = Scheduler::new(fixture.machine, Uuid::new_v4());
    let recovered = fixture
        .scheduler
        .reconcile(&mut fixture.writer, fixed_now())
        .await?;
    assert_eq!(
        recovered.dispatched, 0,
        "recovery must also fence foreign children"
    );
    assert_eq!(fixture.run(run).await?.status, RunStatus::Interrupted);
    let status: String = fixture
        .db
        .client
        .query_one(
            "SELECT status FROM pipeline_executions WHERE id = $1",
            &[&execution],
        )
        .await?
        .get(0);
    assert_eq!(
        status, "waiting_approval",
        "cron must not mutate another project's execution"
    );
    Ok(())
}

#[tokio::test]
async fn pipeline_dispatch_is_durable() -> Result<()> {
    let Some(mut fixture) = DispatchFixture::open("pipeline").await? else {
        return Ok(());
    };
    let run = fixture.admit().await?;
    let execution = persist_execution(&fixture, run, fixture.db.project).await?;
    let result = fixture
        .scheduler
        .finish(&mut fixture.writer, run, dispatched(), fixed_now())
        .await;
    assert!(
        matches!(result, Ok(true)),
        "persisted execution must finalize: {result:?}"
    );
    let stored = fixture.run(run).await?;
    assert_eq!(stored.status, RunStatus::Dispatched);
    assert_eq!(stored.pipeline_execution_id, Some(execution.to_string()));
    let recording = service_case("service_runs_list_pipeline_execution_child");
    let mut expected_child = recording["expect"]["result"][0]["child"].clone();
    expected_child["id"] = execution.to_string().into();
    assert_eq!(serde_json::to_value(&stored.child)?, expected_child);
    assert!(
        !fixture
            .scheduler
            .finish(&mut fixture.writer, run, dispatched(), fixed_now())
            .await?,
        "terminal dispatch cannot be applied again"
    );

    let interrupted = fixture.admit().await?;
    let interrupted_execution =
        persist_execution(&fixture, interrupted, fixture.db.project).await?;
    fixture.scheduler = Scheduler::new(fixture.machine, Uuid::new_v4());
    let recovered = fixture
        .scheduler
        .reconcile(&mut fixture.writer, fixed_now())
        .await?;
    assert_eq!(recovered.dispatched, 1);
    let stored = fixture.run(interrupted).await?;
    assert_eq!(stored.status, RunStatus::Dispatched);
    assert_eq!(
        stored.pipeline_execution_id,
        Some(interrupted_execution.to_string())
    );
    Ok(())
}
