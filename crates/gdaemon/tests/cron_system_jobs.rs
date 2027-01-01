use std::time::Duration;

use anyhow::Result;
use gobby_cron::jobs::{Jobs, NewJob};
use gobby_cron::model::{ActionType, RunStatus};
use gobby_cron::schedule::ScheduleType;
use gobby_cron::system_jobs::{FeedbackOutcome, SystemJobAction, recover_feedback_outcome};
use gobby_daemon::cron_runtime::CronRuntime;
use gobby_daemon::periodic::natives::registered;
use gobby_daemon::periodic::{GroupOrigin, SegmentSpec};
use serde_json::json;
use uuid::Uuid;

use crate::cron_fixture::{TestDb, fixed_now};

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

#[test]
fn prune_has_one_hourly_hub_generation_group() {
    let mut entries = registered().filter(|entry| entry.step == "code-index-prune");
    let entry = entries
        .next()
        .expect("hourly prune must have a native owner");
    assert!(
        entries.next().is_none(),
        "hourly prune must have a single owner"
    );
    assert_eq!(entry.group, "code-index-prune");
    assert_eq!(entry.family, Some("code_index"));
    assert!(entry.hub_only);
    assert_eq!(entry.cut.map(|cut| cut.id), Some("CP-WAVE3-CUT"));

    let spec = (entry.spec.expect("prune has its own generation group"))();
    assert_eq!(spec.group, entry.group);
    assert_eq!(spec.origin, GroupOrigin::GenerationNative);
    assert!(spec.hub_only);
    assert!(matches!(
        spec.segments.as_slice(),
        [SegmentSpec::Native { step, .. }] if step == entry.step
    ));
    let hour = Duration::from_secs(3600);
    assert_eq!((spec.cadence.first_run, spec.cadence.next), (hour, hour));
}

#[tokio::test]
async fn explicit_worker_bindings_keep_one_schedule_owner() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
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
        ("synthetic.unregistered", None),
    ];
    for (handler, endpoint) in cases {
        let job = Jobs::reconcile_system_definition(
            &fixture.pool,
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
    let mut purge = Jobs::reconcile_system_definition(
        &fixture.pool,
        definition(fixture.project, "projects:purge-expired"),
        fixed_now(),
    )
    .await?;
    assert!(SystemJobAction::for_job(&purge).is_some());
    purge.is_system = false;
    assert!(SystemJobAction::for_job(&purge).is_some());
    Ok(())
}

#[tokio::test]
async fn system_job_policies_survive_restart() -> Result<()> {
    let Some(fixture) = TestDb::open().await? else {
        return Ok(());
    };
    let mut dream = definition(fixture.project, "memory.dream");
    dream
        .action_config
        .insert("timeout_seconds".into(), json!(480));
    dream
        .action_config
        .insert("restart_protected".into(), json!(true));
    let row = Jobs::reconcile_system_definition(&fixture.pool, dream, fixed_now()).await?;
    let id = Uuid::parse_str(&row.id)?;
    Jobs::park(&fixture.pool, id, fixed_now()).await?;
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
    let row = Jobs::reconcile_system_definition(&fixture.pool, refreshed, fixed_now()).await?;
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
    let partial = Uuid::new_v4();
    let interrupted_with_error = Uuid::new_v4();
    fixture
        .client
        .execute(
            "INSERT INTO feedback_review_runs (id, status, error, created_at)
         VALUES ($1, 'interrupted', NULL, $7),
                ($2, 'completed', NULL, $7 + INTERVAL '1 second'),
                ($3, 'failed', 'original review failure', $7),
                ($4, 'running', NULL, $7),
                ($5, 'partial', NULL, $7),
                ($6, 'interrupted', 'worker lost the reviewer', $7)",
            &[
                &interrupted,
                &completed,
                &failed,
                &running,
                &partial,
                &interrupted_with_error,
                &fixed_now(),
            ],
        )
        .await?;
    for (id, status, error) in [
        (
            interrupted,
            RunStatus::Failed,
            Some("Feedback review interrupted"),
        ),
        (
            interrupted,
            RunStatus::Failed,
            Some("Feedback review interrupted"),
        ),
        (completed, RunStatus::Completed, None),
        (partial, RunStatus::Completed, None),
        (failed, RunStatus::Failed, Some("original review failure")),
        (
            interrupted_with_error,
            RunStatus::Failed,
            Some("worker lost the reviewer"),
        ),
    ] {
        let FeedbackOutcome::Finished(result) =
            recover_feedback_outcome(&fixture.client, id).await?
        else {
            anyhow::bail!("missing terminal feedback outcome for {id}");
        };
        assert_eq!(result.status, status, "feedback outcome for {id}");
        assert_eq!(result.error.as_deref(), error, "feedback error for {id}");
    }
    assert!(matches!(
        recover_feedback_outcome(&fixture.client, running).await?,
        FeedbackOutcome::Running
    ));
    assert!(matches!(
        recover_feedback_outcome(&fixture.client, Uuid::new_v4()).await?,
        FeedbackOutcome::Missing
    ));
    let row = fixture
        .client
        .query_one("SELECT count(*) FROM feedback_review_runs", &[])
        .await?;
    assert_eq!(row.get::<_, i64>(0), 6);
    Ok(())
}
