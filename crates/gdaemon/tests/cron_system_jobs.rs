use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::lifecycle::activate_families;
use gobby_core::family::{ConfigEpoch, ContextParts, FamilyContext, LeaseState, config_channel};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_cron::admission::{AdmissionOwner, ManualAdmission, admit_manual, admit_scheduled};
use gobby_cron::jobs::{JobPatch, JobQuery, Jobs, NewJob};
use gobby_cron::model::{ActionType, RunStatus};
use gobby_cron::schedule::ScheduleType;
use gobby_cron::system_jobs::{FeedbackOutcome, SystemJobAction, recover_feedback_outcome};
use gobby_daemon::cron_runtime::CronRuntime;
use gobby_daemon::front_door::registry::{FAMILIES, activation_plan};
use gobby_daemon::periodic::natives::registered;
use gobby_daemon::periodic::{GroupOrigin, SegmentSpec};
use serde_json::json;
use tokio::sync::watch;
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
async fn native_prune_retires_only_the_legacy_system_schedule() -> Result<()> {
    for hub in [true, false] {
        check_prune_handoff(hub).await?;
    }
    Ok(())
}

async fn check_prune_handoff(hub: bool) -> Result<()> {
    let fixture = TestDb::open().await?.expect("isolated test hub required");
    let mut db = fixture.connect().await?;
    let now = fixed_now();
    let mut legacy = definition(fixture.project, "code-index:prune");
    legacy.name = "gobby:code-index-prune".into();
    legacy.schedule_type = ScheduleType::Interval;
    legacy.cron_expr = None;
    legacy.interval_seconds = Some(3600);
    let job = Jobs::reconcile_system_definition(&mut db, legacy, now).await?;
    let due = job.next_run_at.expect("hourly schedule");
    let other = Jobs::create(
        &mut db,
        definition(fixture.other_project, "code-index:prune"),
        now,
    )
    .await?;

    let deployment = "hourly-prune-fixture";
    db.execute(
        "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
         VALUES ($1, 2, 'fixture-signing-placeholder')",
        &[&deployment],
    )
    .await?;
    let (_lease, receiver) = watch::channel(LeaseState::Active);
    let home = tempfile::tempdir()?;
    let bootstrap = home.path().join("bootstrap.yaml");
    let context = |epoch| -> Result<FamilyContext> {
        let pool = Pool::build(
            fixture.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-hourly-prune-fixture".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new(deployment, epoch));
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        Ok(FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: Some(receiver.clone()),
            budget: None,
            serve_pool: Some(Arc::new(pool)),
            config,
            home: home.path().to_owned(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions: Default::default(),
        }))
    };
    let budget = Duration::from_secs(5);
    let family = |routes: &BTreeMap<String, RouteBackend>| {
        activation_plan(FAMILIES, routes)
            .into_iter()
            .filter(|entry| matches!(entry.family.name(), "code_index" | "cron"))
            .collect::<Vec<_>>()
    };
    let default = family(&BTreeMap::new());
    assert_eq!(default.len(), 2);
    assert!(
        default
            .iter()
            .all(|entry| entry.backend == RouteBackend::Proxy)
    );
    std::fs::write(&bootstrap, "")?;
    activate_families(&default, &context(2)?, budget)
        .await
        .expect("default activation");
    let current = Jobs::get(&db, fixture.project, &job.id.to_string())
        .await?
        .expect("default owner retains the legacy row");
    assert!(current.enabled);
    assert_eq!(current.next_run_at, Some(due));
    assert_eq!(
        SystemJobAction::for_job(&current),
        Some(SystemJobAction::CodeIndexPrune)
    );

    let native = family(&BTreeMap::from([
        ("code_index".into(), RouteBackend::Native),
        ("cron".into(), RouteBackend::Native),
    ]));
    std::fs::write(
        &bootstrap,
        "datastore_mode: remote\nhub_daemon_url: http://127.0.0.1:1\n",
    )?;
    activate_families(&native, &context(2)?, budget)
        .await
        .expect("node activation");
    let node = Jobs::get(&db, fixture.project, &job.id.to_string())
        .await?
        .expect("node must retain the legacy row");
    assert!(node.enabled);
    assert_eq!(node.next_run_at, Some(due));

    std::fs::write(&bootstrap, "")?;
    let missing = activate_families(&native, &context(2)?, budget).await;
    let unbound = Jobs::get(&db, fixture.project, &job.id.to_string())
        .await?
        .expect("no database binding must retain the legacy row");
    assert!(unbound.enabled);
    assert_eq!(unbound.next_run_at, Some(due));

    let local = format!(
        "datastore_mode: local\nhub: {hub}\ndatabase_url: {}\nfront_door:\n  routes:\n    code_index: native\n",
        fixture.url()
    );
    std::fs::write(home.path().join("machine_id"), Uuid::new_v4().to_string())?;
    std::fs::write(&bootstrap, &local)?;
    let proxy = family(&BTreeMap::from([(
        "code_index".into(),
        RouteBackend::Native,
    )]));
    let unsupported = activate_families(&proxy, &context(2)?, budget).await;
    let preserved = Jobs::get(&db, fixture.project, &job.id.to_string())
        .await?
        .expect("the proxy owner must retain the legacy row");
    assert!(preserved.enabled);
    assert_eq!(preserved.next_run_at, Some(due));

    std::fs::write(&bootstrap, format!("{local}    cron: native\n"))?;
    let stale = activate_families(&native, &context(1)?, budget).await;
    let retained = Jobs::get(&db, fixture.project, &job.id.to_string())
        .await?
        .expect("stale lease must retain the legacy row");
    assert!(retained.enabled);
    assert_eq!(retained.next_run_at, Some(due));

    let report = activate_families(&native, &context(2)?, budget)
        .await
        .expect("native activation");
    assert!(report.ordinary.is_empty());
    let jobs = Jobs::list(
        &db,
        JobQuery {
            exclude_retired: true,
            ..Default::default()
        },
    )
    .await?;
    assert!(
        jobs.items.iter().all(|item| item.id != job.id),
        "native activation must hide the legacy prune schedule"
    );
    assert!(
        jobs.items
            .iter()
            .any(|item| item.id == other.id && item.enabled)
    );
    assert!(stale.is_err(), "stale authority must refuse the cut");
    assert!(
        missing.is_err(),
        "an unbound replacement must refuse the cut"
    );
    assert!(
        unsupported.is_err(),
        "a worker scheduler that can restore the legacy job must refuse the cut"
    );

    let owner = AdmissionOwner {
        machine_id: Uuid::new_v4(),
        scheduler_owner: Uuid::new_v4(),
        max_concurrent_jobs: 1,
    };
    assert!(
        admit_scheduled(&mut db, fixture.project, job.id, due, owner, due)
            .await?
            .is_none()
    );
    assert!(matches!(
        admit_manual(&mut db, fixture.project, job.id, owner, due).await?,
        ManualAdmission::Retired { .. }
    ));
    assert!(Jobs::wake(&mut db, job.id, due).await.is_err());
    let enable = JobPatch([("enabled".into(), json!(true))].into_iter().collect());
    assert!(
        Jobs::patch(&mut db, fixture.project, job.id, enable, due)
            .await
            .is_err()
    );
    Ok(())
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
