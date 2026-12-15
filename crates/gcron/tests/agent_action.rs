#[path = "support/dispatch.rs"]
mod dispatch;
mod support;

use anyhow::Result;
use dispatch::{DispatchFixture, dispatched};
use gobby_cron::model::RunStatus;
use gobby_cron::runs::Runs;
use gobby_cron::scheduler::Scheduler;
use support::{fixed_now, service_case};
use uuid::Uuid;

async fn persist_child(fixture: &DispatchFixture, run: Uuid) -> Result<(Uuid, Uuid)> {
    let parent = Uuid::new_v4();
    let child = Uuid::new_v4();
    let external_id = format!("cron-{}-{run}-agent-spawn", fixture.job);
    fixture
        .writer
        .execute(
            "INSERT INTO sessions (id, external_id, source, machine_id, project_id, status)
             VALUES ($1, $2, 'cron', $3, $4, 'active')",
            &[&parent, &external_id, &fixture.machine, &fixture.db.project],
        )
        .await?;
    fixture
        .writer
        .execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, status, prompt)
             VALUES ($1, $2, $3, 'codex', 'running', 'synthetic prompt')",
            &[&child, &fixture.machine, &parent],
        )
        .await?;
    fixture
        .writer
        .execute(
            "UPDATE cron_runs SET agent_run_id = $2 WHERE id = $1",
            &[&run, &child],
        )
        .await?;
    Ok((parent, child))
}

#[tokio::test]
async fn agent_dispatch_preserves_admission_and_lineage() -> Result<()> {
    let Some(mut fixture) = DispatchFixture::open("agent_spawn").await? else {
        return Ok(());
    };
    let run = fixture.admit().await?;
    let (parent, child) = persist_child(&fixture, run).await?;
    let result = fixture
        .scheduler
        .finish(&mut fixture.writer, run, dispatched(), fixed_now())
        .await;
    assert!(
        matches!(result, Ok(true)),
        "linked dispatch must commit: {result:?}"
    );
    let stored = fixture.run(run).await?;
    assert_eq!(stored.status, RunStatus::Dispatched);
    assert_eq!(stored.agent_run_id, Some(child.to_string()));
    assert_eq!(stored.completed_at, Some(fixed_now()));
    let recording = service_case("service_runs_list_agent_run_child");
    let mut expected_child = recording["expect"]["result"][0]["child"].clone();
    expected_child["id"] = child.to_string().into();
    assert_eq!(serde_json::to_value(&stored.child)?, expected_child);
    assert!(
        Runs::get(&fixture.db.client, fixture.db.other_project, run)
            .await?
            .is_none()
    );
    let linked = fixture
        .db
        .client
        .query_one(
            "SELECT a.parent_session_id, a.provider, s.project_id, s.machine_id
         FROM agent_runs a JOIN sessions s ON a.parent_session_id = s.id WHERE a.id = $1",
            &[&child],
        )
        .await?;
    assert_eq!(linked.get::<_, Uuid>(0), parent);
    assert_eq!(linked.get::<_, String>(1), "codex");
    assert_eq!(linked.get::<_, Uuid>(2), fixture.db.project);
    assert_eq!(linked.get::<_, Uuid>(3), fixture.machine);
    let later_run = fixture.admit().await?;
    assert_ne!(
        later_run, run,
        "a dispatched child must release the cron slot"
    );
    Ok(())
}

#[tokio::test]
async fn agent_children_are_durable_and_recoverable() -> Result<()> {
    let Some(mut fixture) = DispatchFixture::open("agent_spawn").await? else {
        return Ok(());
    };
    let run = fixture.admit().await?;
    let missing = fixture
        .scheduler
        .finish(&mut fixture.writer, run, dispatched(), fixed_now())
        .await;
    assert!(
        !matches!(missing, Ok(true)),
        "dispatch without a child cannot commit"
    );
    assert_eq!(fixture.run(run).await?.status, RunStatus::Pending);
    let (_, child) = persist_child(&fixture, run).await?;
    fixture.scheduler = Scheduler::new(fixture.machine, Uuid::new_v4());
    let report = fixture
        .scheduler
        .reconcile(&mut fixture.writer, fixed_now())
        .await?;
    assert_eq!(report.dispatched, 1);
    fixture.scheduler = Scheduler::new(fixture.machine, Uuid::new_v4());
    let report = fixture
        .scheduler
        .reconcile(&mut fixture.writer, fixed_now())
        .await?;
    assert_eq!(report.dispatched, 0);
    let stored = fixture.run(run).await?;
    assert_eq!(stored.status, RunStatus::Dispatched);
    assert_eq!(stored.agent_run_id, Some(child.to_string()));
    assert_eq!(
        fixture
            .db
            .client
            .query_one("SELECT count(*) FROM agent_runs", &[])
            .await?
            .get::<_, i64>(0),
        1
    );
    Ok(())
}
