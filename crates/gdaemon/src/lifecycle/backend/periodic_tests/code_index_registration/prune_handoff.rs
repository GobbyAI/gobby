use std::collections::BTreeMap;

use anyhow::{Context, Result};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_cron::admission::{AdmissionOwner, ManualAdmission, admit_manual, admit_scheduled};
use gobby_cron::jobs::{JobPatch, JobQuery, Jobs, NewJob};
use gobby_cron::model::ActionType;
use gobby_cron::schedule::ScheduleType;
use gobby_cron::system_jobs::SystemJobAction;
use serde_json::json;
use uuid::Uuid;

use super::{
    BackendConfig, BackendSupervisor, CODE_INDEX_PRUNE_HANDLER, ConfigEpoch, ContextParts,
    FAMILIES, FamilyContext, LeaseState, NODE_BOOTSTRAP, RouteBackend, RunnerMode, WriteFence,
    activation_plan, claim, config_channel,
};
use crate::cron_runtime::test_support::{TestDb, fixed_now};

#[tokio::test]
async fn native_prune_retires_only_the_legacy_system_schedule() -> Result<()> {
    for hub in [true, false] {
        check_prune_handoff(hub).await?;
    }
    Ok(())
}

async fn check_prune_handoff(hub: bool) -> Result<()> {
    let fixture = TestDb::open()
        .await?
        .context("isolated test hub required")?;
    let db = &fixture.client;
    let now = fixed_now();
    let definition = |project_id, name: &str| NewJob {
        project_id,
        name: name.into(),
        display_name: None,
        description: None,
        schedule_type: ScheduleType::Interval,
        cron_expr: None,
        interval_seconds: Some(3600),
        run_at: None,
        timezone: "America/Chicago".into(),
        action_type: ActionType::Handler,
        action_config: [("handler".into(), json!(CODE_INDEX_PRUNE_HANDLER))]
            .into_iter()
            .collect(),
        enabled: true,
    };
    let job = Jobs::reconcile_system_definition(
        &fixture.pool,
        definition(fixture.project, "gobby:code-index-prune"),
        now,
    )
    .await?;
    let job_id = Uuid::parse_str(&job.id)?;
    let due = job.next_run_at.context("hourly schedule")?;
    let other = Jobs::create(
        &fixture.pool,
        definition(fixture.other_project, "user-prune"),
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
    let (_lease, receiver) = tokio::sync::watch::channel(LeaseState::Active);
    let local = format!(
        "datastore_mode: local\nhub: {hub}\ndatabase_url: {}\n",
        fixture.url()
    );
    let native = BTreeMap::from([
        ("code_index".into(), RouteBackend::Native),
        ("cron".into(), RouteBackend::Native),
    ]);
    let proxy_cron = BTreeMap::from([("code_index".into(), RouteBackend::Native)]);
    let default = BTreeMap::new();
    let default_owners: Vec<_> = activation_plan(FAMILIES, &default)
        .into_iter()
        .filter(|entry| matches!(entry.family.name(), "code_index" | "cron"))
        .map(|entry| entry.backend)
        .collect();
    assert_eq!(default_owners, [RouteBackend::Proxy; 2]);
    let supervisor = |config: &str, routes: &BTreeMap<String, RouteBackend>, epoch| -> Result<_> {
        // Each supervisor claims an exclusive PID file in its own daemon home.
        let home = tempfile::tempdir()?;
        std::fs::write(home.path().join("bootstrap.yaml"), config)?;
        std::fs::write(home.path().join("machine_id"), Uuid::new_v4().to_string())?;
        let fence = WriteFence::new(deployment, epoch);
        let pool = Pool::build(
            fixture.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-hourly-prune-fixture".into(),
                acquire_timeout: std::time::Duration::from_secs(5),
            },
        )?
        .with_fence(fence.clone());
        let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
        let family = FamilyContext::new(ContextParts {
            publisher: FamilyContext::unconfigured().publisher(),
            backend: None,
            lease: Some(receiver.clone()),
            budget: None,
            serve_pool: Some(std::sync::Arc::new(pool)),
            config,
            home: home.path().to_owned(),
            degraded: Default::default(),
            config_publisher,
            startup: None,
            extensions: Default::default(),
        });
        let activation = activation_plan(FAMILIES, routes);
        let config = BackendConfig::from_command_json(home.path(), None)?;
        let mut supervisor =
            BackendSupervisor::with_runner(None, claim(home.path()), config, RunnerMode::Rust)
                .with_native_families(&family, &activation)
                .with_worker_owners(&family, &activation)?;
        supervisor.fence = Some(fence);
        Ok((home, supervisor))
    };

    for (config, routes, native_cron) in [
        (local.as_str(), &default, false),
        (NODE_BOOTSTRAP, &native, true),
        ("", &native, true),
        (local.as_str(), &proxy_cron, false),
        (local.as_str(), &native, false),
    ] {
        let (_home, supervisor) = supervisor(config, routes, 2)?;
        let (registry, _) = supervisor.production_lease(native_cron);
        supervisor.handoff_code_index_prune(&registry).await?;
        assert!(
            !supervisor
                .native_cron_handlers()
                .contains(&CODE_INDEX_PRUNE_HANDLER)
        );
        let current = Jobs::get(db, fixture.project, &job.id)
            .await?
            .context("an unbound replacement must retain the legacy row")?;
        assert!(current.enabled);
        assert_eq!(current.next_run_at, Some(due));
        assert_eq!(
            SystemJobAction::for_job(&current),
            Some(SystemJobAction::CodeIndexPrune)
        );
    }

    let (_stale_home, stale) = supervisor(&local, &native, 1)?;
    let (registry, _) = stale.production_lease(true);
    assert!(stale.handoff_code_index_prune(&registry).await.is_err());
    assert!(
        !stale
            .native_cron_handlers()
            .contains(&CODE_INDEX_PRUNE_HANDLER)
    );
    let current = Jobs::get(db, fixture.project, &job.id)
        .await?
        .context("stale authority must retain the legacy row")?;
    assert!(current.enabled);
    assert_eq!(current.next_run_at, Some(due));

    let (_active_home, active) = supervisor(&local, &native, 2)?;
    let (registry, _) = active.production_lease(true);
    active.handoff_code_index_prune(&registry).await?;
    active.handoff_code_index_prune(&registry).await?;
    assert!(
        active
            .native_cron_handlers()
            .contains(&CODE_INDEX_PRUNE_HANDLER)
    );
    let jobs = Jobs::list(
        db,
        JobQuery {
            exclude_retired: true,
            ..Default::default()
        },
    )
    .await?;
    assert!(jobs.items.iter().all(|item| item.id != job.id));
    assert!(
        jobs.items
            .iter()
            .any(|item| item.id == other.id && item.enabled)
    );

    let owner = AdmissionOwner {
        machine_id: Uuid::new_v4(),
        scheduler_owner: Uuid::new_v4(),
        max_concurrent_jobs: 1,
    };
    let woken = Jobs::wake(&fixture.pool, job_id, due).await?;
    assert!(!woken.enabled);
    assert!(woken.next_run_at.is_none());
    assert!(
        admit_scheduled(&fixture.pool, fixture.project, job_id, due, owner, due)
            .await?
            .is_none()
    );
    assert!(matches!(
        admit_manual(&fixture.pool, fixture.project, job_id, owner, due).await?,
        ManualAdmission::Retired { .. }
    ));
    let enable = JobPatch([("enabled".into(), json!(true))].into_iter().collect());
    assert!(
        Jobs::patch(&fixture.pool, fixture.project, job_id, enable, due)
            .await
            .is_err()
    );
    Ok(())
}
