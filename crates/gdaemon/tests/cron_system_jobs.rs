#[allow(dead_code)]
#[path = "../../gcron/tests/support/mod.rs"]
mod cron_fixture;

use anyhow::Result;
use gobby_cron::jobs::{Jobs, NewJob};
use gobby_cron::model::{ActionType, RunStatus};
use gobby_cron::schedule::ScheduleType;
use gobby_cron::system_jobs::{SystemJobAction, recover_feedback_outcome};
use gobby_daemon::cron_runtime::CronRuntime;
use serde_json::json;
use uuid::Uuid;

use cron_fixture::{TestDb, fixed_now};

fn definition(project_id: Uuid, handler: &str) -> NewJob {
    NewJob {
        project_id,
        name: format!("system-fixture:{handler}"),
        display_name: None,
        description: None,
        schedule_type: ScheduleType::Cron,
        cron_expr: Some("0 3 * * *".into()),
        interval_seconds: None,
        run_at: None,
        timezone: "America/Chicago".into(),
        action_type: ActionType::Handler,
        action_config: [("handler".into(), json!(handler))].into_iter().collect(),
        enabled: true,
    }
}

#[tokio::test]
async fn explicit_worker_bindings_keep_one_schedule_owner() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let mut db = fixture.connect().await?;
    let groups = CronRuntime::groups(None);
    assert_eq!(
        groups
            .iter()
            .filter(|group| group.group == "cron-tick")
            .count(),
        1
    );
    let cases = [
        (
            "code-index:nightly-repair",
            Some(SystemJobAction::CodeIndexNightlyRepair),
        ),
        ("code-index:prune", Some(SystemJobAction::CodeIndexPrune)),
        ("memory.dream", Some(SystemJobAction::MemoryDream)),
        ("agent.workspaces", Some(SystemJobAction::AgentWorkspaces)),
        ("feedback.review", Some(SystemJobAction::FeedbackReview)),
        ("projects:purge-expired", None),
        ("synthetic.unregistered", None),
    ];
    for (handler, endpoint) in cases {
        let job = Jobs::reconcile_system_definition(
            &mut db,
            definition(fixture.project, handler),
            fixed_now(),
        )
        .await?;
        let system_endpoint = SystemJobAction::for_job(&job);
        let mut user_job = job;
        user_job.is_system = false;
        assert_eq!(
            (system_endpoint, SystemJobAction::for_job(&user_job)),
            (endpoint, endpoint),
            "worker action for system and user jobs with handler {handler}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn system_job_policies_survive_restart() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let mut db = fixture.connect().await?;
    let mut dream = definition(fixture.project, "memory.dream");
    dream
        .action_config
        .insert("timeout_seconds".into(), json!(480));
    dream
        .action_config
        .insert("restart_protected".into(), json!(true));
    let row = Jobs::reconcile_system_definition(&mut db, dream, fixed_now()).await?;
    let id = Uuid::parse_str(&row.id)?;
    Jobs::park(&mut db, id, fixed_now()).await?;
    fixture
        .client
        .execute("UPDATE cron_jobs SET enabled = FALSE WHERE id = $1", &[&id])
        .await?;
    let mut refreshed = definition(fixture.project, "memory.dream");
    refreshed
        .action_config
        .insert("timeout_seconds".into(), json!(480));
    refreshed
        .action_config
        .insert("restart_protected".into(), json!(true));
    drop(db);
    let mut successor = fixture.connect().await?;
    let row = Jobs::reconcile_system_definition(&mut successor, refreshed, fixed_now()).await?;
    assert_eq!(row.id, id.to_string());
    assert!(row.next_run_at.is_none());
    assert!(!row.enabled);
    assert_eq!(row.timezone, "America/Chicago");
    assert_eq!(row.action_config["timeout_seconds"], 480);
    assert_eq!(row.action_config["restart_protected"], true);
    assert_eq!(
        SystemJobAction::for_job(&row),
        Some(SystemJobAction::MemoryDream)
    );
    Ok(())
}

#[tokio::test]
async fn feedback_reply_loss_reconciles_without_repeat() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let interrupted = Uuid::new_v4();
    let completed = Uuid::new_v4();
    let failed = Uuid::new_v4();
    let running = Uuid::new_v4();
    fixture
        .client
        .execute(
            "INSERT INTO feedback_review_runs (id, status, error, created_at)
         VALUES ($1, 'interrupted', NULL, $5),
                ($2, 'completed', NULL, $5 + INTERVAL '1 second'),
                ($3, 'failed', 'original review failure', $5),
                ($4, 'running', NULL, $5)",
            &[&interrupted, &completed, &failed, &running, &fixed_now()],
        )
        .await?;
    for (id, status) in [
        (interrupted, RunStatus::Failed),
        (interrupted, RunStatus::Failed),
        (completed, RunStatus::Completed),
        (failed, RunStatus::Failed),
    ] {
        let result = recover_feedback_outcome(&fixture.client, id).await?;
        assert_eq!(
            result.map(|value| value.status),
            Some(status),
            "feedback outcome for {id}"
        );
    }
    assert_eq!(
        recover_feedback_outcome(&fixture.client, failed)
            .await?
            .and_then(|value| value.error)
            .as_deref(),
        Some("original review failure")
    );
    for id in [running, Uuid::new_v4()] {
        assert!(
            recover_feedback_outcome(&fixture.client, id)
                .await?
                .is_none()
        );
    }
    let row = fixture
        .client
        .query_one("SELECT count(*) FROM feedback_review_runs", &[])
        .await?;
    assert_eq!(row.get::<_, i64>(0), 4);
    Ok(())
}
