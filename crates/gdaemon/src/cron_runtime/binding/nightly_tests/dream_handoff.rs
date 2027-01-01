//! The nightly memory dream follows the daemon lease from one owner to the next.

use super::*;
use crate::cron_runtime::memory_dream;
use crate::lease::{ActiveDaemonLease, LeaseMode};
use gobby_core::family::lifecycle::SpawnKind;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
    PublishRefused, config_channel,
};
use gobby_core::postgres_pool::{PoolSettings, TransactionError};
use gobby_core::recovery_step::{
    RecoveryProgress, RecoveryRegistry, RecoverySlot, StepInput, StepOutput,
};
use gobby_core::route_family::RouteFamily;
use gobby_core::write_fence::{StaleAuthority, WriteFence};
use gobby_cron::model::CronRun;
use gobby_memory::MemoryFamily;
use gobby_memory::dream::{
    DreamPlanner, DreamPlannerRequest, DreamRunRequest, DreamServiceConfig, DreamServiceError,
    DreamStoreError, DreamSweepConfig, MemoryDreamService,
};
use serde_json::Value;
use tokio::sync::Notify;

const WAIT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(10);
const PROMPT: &str = "fixture/dream-handoff";

struct NoPublisher;

impl FramePublisher for NoPublisher {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        Ok(())
    }
}

#[derive(Default)]
struct PlannerPause {
    entered: Notify,
    release: Notify,
    dropped: Notify,
}

struct SignalDrop<'a>(&'a Notify);

impl Drop for SignalDrop<'_> {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

/// Holds its run inside the planner until the test releases it.
struct PausedPlanner(Arc<PlannerPause>);

impl DreamPlanner for PausedPlanner {
    async fn generate(&self, request: DreamPlannerRequest) -> Result<Value, String> {
        let _dropped = SignalDrop(&self.0.dropped);
        self.0.entered.notify_one();
        self.0.release.notified().await;
        let candidates: Vec<Value> =
            serde_json::from_str(&request.prompt).map_err(|error| error.to_string())?;
        Ok(json!({
            "summary": "fixture narrative",
            "actions": candidates.iter().map(|candidate| json!({
                "memory_id": candidate["id"],
                "action": "keep",
                "confidence": 0.9,
                "reason": "fixture evidence"
            })).collect::<Vec<_>>()
        }))
    }
}

/// One daemon process on the shared database: its lease, cron scheduler and memory family.
struct Owner {
    pool: Arc<Pool>,
    service: Arc<MemoryDreamService<PausedPlanner>>,
    lease: ActiveDaemonLease,
    cron: Arc<CronLease>,
    context: FamilyContext,
    registry: RecoveryRegistry,
    progress: RecoveryProgress,
    pause: Arc<PlannerPause>,
    job_config: Value,
}

impl Owner {
    async fn start(fixture: &cron_fixture::TestDb, machine: Uuid, token: &str) -> Result<Self> {
        Self::start_with_dream_job(fixture, machine, token, None).await
    }

    async fn start_with_dream_job(
        fixture: &cron_fixture::TestDb,
        machine: Uuid,
        token: &str,
        epoch: Option<ConfigEpoch>,
    ) -> Result<Self> {
        let pool = Arc::new(Pool::build(
            fixture.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-dream-handoff-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let mut lease = ActiveDaemonLease::new(
            Arc::clone(&pool),
            &machine.to_string(),
            token,
            LeaseMode::Standalone,
        )?;
        anyhow::ensure!(lease.try_acquire().await?, "the lease must be free");
        let fence = lease.write_fence().context("fixture write fence")?;
        pool.rebind_fence(fence.clone());

        let registry = RecoveryRegistry::default();
        let progress = RecoveryProgress::new();
        progress.begin_attempt(1);
        let mut extensions = Extensions::new();
        extensions.insert(registry.clone());
        extensions.insert(progress.clone());
        let repair_job = epoch.is_some();
        let (config_publisher, config) = config_channel(epoch.unwrap_or(ConfigEpoch {
            revision: 1,
            active_values: Arc::default(),
        }));
        let context = FamilyContext::new(ContextParts {
            publisher: Arc::new(NoPublisher),
            backend: None,
            lease: Some(lease.subscribe()),
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home: PathBuf::new(),
            degraded: DegradedServices::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        let family: &'static MemoryFamily = Box::leak(Box::new(MemoryFamily::record_fixture()));
        RouteFamily::<()>::start(family, &context)
            .await
            .map_err(|error| anyhow::anyhow!("start the memory family: {error:?}"))?;
        let pause = Arc::new(PlannerPause::default());
        let service = Arc::new(MemoryDreamService::new(
            Arc::clone(&pool),
            PausedPlanner(Arc::clone(&pause)),
            DreamServiceConfig {
                sweep: DreamSweepConfig {
                    prompt_path: PROMPT.into(),
                    related_evidence_enabled: false,
                    ..DreamSweepConfig::default()
                },
                ..DreamServiceConfig::default()
            },
        ));
        let job_config = service.nightly_action_config()?;
        anyhow::ensure!(
            family.bind_dream_http(Arc::clone(&service)),
            "bind the dream service"
        );

        let mut handlers = NativeCronHandlers::default();
        memory_dream::register(&mut handlers, family)?;
        let binding = CronBinding::new(
            Arc::clone(&pool),
            || {
                Ok(CronSettings {
                    scheduler: SchedulerConfig::default(),
                    running_timeout: WAIT,
                    shell_pipe_drain_grace: Duration::ZERO,
                    check_interval_seconds: 1,
                    cleanup_after_days: 7,
                })
            },
            |_, _, _, _| async { None },
            |_| async {},
        )
        .with_authority(lease.subscribe())
        .with_native_handlers(vec![memory_dream::HANDLER], Some(Arc::new(handlers)));
        let binding = if repair_job {
            binding.with_dream_job(context.clone())
        } else {
            binding
        };
        let cron = CronLease::new(
            Arc::new(binding),
            CronRuntime {
                scheduler: Scheduler::new(machine, Uuid::new_v4()),
            },
            false,
            &fence,
        )?;
        Ok(Self {
            pool,
            service,
            lease,
            cron,
            context,
            registry,
            progress,
            pause,
            job_config,
        })
    }

    /// Run the family's own dream reconcile and record both steps that dream claims wait for.
    async fn reconcile_dreams(&self) -> Result<()> {
        let registration = self
            .registry
            .freeze()
            .into_iter()
            .find(|registration| registration.slot == RecoverySlot::MemoryDreamReconcile)
            .context("memory registers its dream reconcile")?;
        let output = registration
            .step
            .run(
                &self.context,
                StepInput {
                    spawn: SpawnKind::FirstStart,
                    restart_horizon_ms: 0,
                    drain: None,
                    outcome: None,
                    barrier: None,
                    barrier_complete: None,
                },
            )
            .await
            .map_err(|error| anyhow::anyhow!("reconcile the dream runs: {error:?}"))?;
        assert_eq!(output, StepOutput::Done);
        self.progress
            .succeed(1, RecoverySlot::MemoryProjectionRepair);
        self.progress.succeed(1, RecoverySlot::MemoryDreamReconcile);
        Ok(())
    }

    async fn admit(&self, project: Uuid, job: Uuid) -> Result<Uuid> {
        match self.cron.manual(project, job).await? {
            ManualAdmission::Admitted(claim) => Ok(claim.run.id.parse()?),
            refused => anyhow::bail!("the nightly run must admit: {refused:?}"),
        }
    }

    async fn planner_entered(&self, fixture: &cron_fixture::TestDb, run: Uuid) -> Result<()> {
        let entered = self.pause.entered.notified();
        tokio::pin!(entered);
        tokio::time::timeout(WAIT, async {
            loop {
                tokio::select! {
                    () = &mut entered => return Ok(()),
                    () = tokio::time::sleep(POLL) => {
                        let run = cron_run(fixture, run).await?;
                        anyhow::ensure!(
                            active(run.status),
                            "the nightly run ended before its planner: {:?} {:?}",
                            run.status,
                            run.error,
                        );
                    }
                }
            }
        })
        .await
        .context("the nightly run never reached its planner")?
    }

    async fn end(&mut self) -> Result<()> {
        self.cron.stop(LEASE_LOSS_BOUND).await;
        self.lease.release().await
    }
}

fn active(status: RunStatus) -> bool {
    matches!(status, RunStatus::Pending | RunStatus::Running)
}

async fn cron_run(fixture: &cron_fixture::TestDb, run: Uuid) -> Result<CronRun> {
    Runs::get(&fixture.client, fixture.project, run)
        .await?
        .context("the cron run disappeared")
}

async fn settled(fixture: &cron_fixture::TestDb, run: Uuid) -> Result<CronRun> {
    tokio::time::timeout(WAIT, async {
        loop {
            let run = cron_run(fixture, run).await?;
            if !active(run.status) {
                return Ok(run);
            }
            tokio::time::sleep(POLL).await;
        }
    })
    .await
    .context("the nightly run did not settle")?
}

/// Every column that a dream may write.
async fn dream_rows(fixture: &cron_fixture::TestDb) -> Result<Value> {
    Ok(fixture
        .client
        .query_one(
            "SELECT jsonb_build_object(
                'runs', (SELECT jsonb_agg(to_jsonb(r) ORDER BY r.id) FROM memory_dream_runs r),
                'memories', (SELECT jsonb_agg(to_jsonb(m) ORDER BY m.id) FROM memories m)
            )",
            &[],
        )
        .await?
        .get(0))
}

async fn aggregates(fixture: &cron_fixture::TestDb, status: &str) -> Result<Vec<Uuid>> {
    Ok(fixture
        .client
        .query(
            "SELECT id FROM memory_dream_runs
             WHERE status = $1 AND options->'aggregate' = 'true'::jsonb ORDER BY id",
            &[&status],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

async fn fencing_epoch(fixture: &cron_fixture::TestDb, token: &str) -> Result<i64> {
    Ok(fixture
        .client
        .query_one(
            "SELECT fencing_epoch FROM deployment_runtime WHERE deployment_token = $1",
            &[&token],
        )
        .await?
        .get(0))
}

async fn seed(fixture: &cron_fixture::TestDb) -> Result<()> {
    fixture
        .client
        .execute(
            "INSERT INTO memories (id, project_id, content, created_at, updated_at, tags)
             VALUES (gen_random_uuid(), $1, 'handoff candidate',
                     '2025-01-01 00:00:00+00', '2025-01-01 00:00:00+00', '[]')",
            &[&fixture.project],
        )
        .await?;
    fixture
        .client
        .execute(
            "INSERT INTO prompts (id, name, content, variables, scope)
             VALUES (gen_random_uuid(), $1, '{{ candidates }}', '{}', 'global')",
            &[&PROMPT],
        )
        .await?;
    Ok(())
}

#[tokio::test]
async fn the_next_lease_owner_resumes_the_nightly_dream() -> Result<()> {
    let fixture = cron_fixture::TestDb::open()
        .await?
        .context("isolated PostgreSQL hub required")?;
    let machine = tests::machine(&fixture).await?;
    let token = Uuid::new_v4().to_string();
    seed(&fixture).await?;

    let mut first = Owner::start(&fixture, machine, &token).await?;
    let first_epoch = fencing_epoch(&fixture, &token).await?;
    let captured = first.pool.capture_fence();
    first.cron.recover().await?;
    first.reconcile_dreams().await?;
    let job = Uuid::new_v4();
    cron_fixture::seed_job(
        &fixture.client,
        job,
        fixture.project,
        "nightly dream",
        true,
        Utc::now(),
    )
    .await?;
    fixture
        .client
        .execute(
            "UPDATE cron_jobs SET action_type = 'handler', action_config = $2 WHERE id = $1",
            &[&job, &first.job_config],
        )
        .await?;

    let lost_run = first.admit(fixture.project, job).await?;
    first.planner_entered(&fixture, lost_run).await?;
    let running = aggregates(&fixture, "running").await?;
    let [dream] = running[..] else {
        anyhow::bail!("one aggregate must run: {running:?}");
    };
    let before = dream_rows(&fixture).await?;

    // The loss ends the run within the bound, and the old owner writes nothing more.
    let settle_by = tokio::time::Instant::now() + LEASE_LOSS_BOUND;
    first.lease.loss().publish_unverified();
    tokio::time::timeout_at(settle_by, first.pause.dropped.notified())
        .await
        .context("the dream outlived the lease-loss bound")?;
    first.cron.stop(LEASE_LOSS_BOUND).await;
    assert!(
        tokio::time::Instant::now() < settle_by,
        "the whole handler must end within the lease-loss bound"
    );
    first.end().await?;
    assert_eq!(dream_rows(&fixture).await?, before);
    assert!(active(cron_run(&fixture, lost_run).await?.status));

    // The next owner admits nothing before it has recovered the old owner's cron run.
    let mut next = Owner::start(&fixture, machine, &token).await?;
    assert!(fencing_epoch(&fixture, &token).await? > first_epoch);
    let refused = next.cron.manual(fixture.project, job).await;
    assert!(refused.is_err(), "{refused:?}");
    assert_eq!(next.cron.recover().await?.interrupted, 1);
    let interrupted = cron_run(&fixture, lost_run).await?;
    assert_eq!(interrupted.status, RunStatus::Interrupted);

    // Before the dream reconcile a nightly run is refused, so it cannot join the dead run.
    let early = next.admit(fixture.project, job).await?;
    let early = settled(&fixture, early).await?;
    assert_eq!(early.status, RunStatus::Failed, "{early:?}");
    assert_eq!(dream_rows(&fixture).await?, before);

    next.reconcile_dreams().await?;
    assert_eq!(aggregates(&fixture, "interrupted").await?, [dream]);
    assert!(aggregates(&fixture, "running").await?.is_empty());

    // The old owner cannot resume the dream now: its captured fence is dead, and the database
    // refuses its epoch even where nothing marked the loss.
    let reconciled = dream_rows(&fixture).await?;
    assert!(captured.write_fence_for(&first.pool).is_err());
    first
        .pool
        .rebind_fence(WriteFence::new(&token, first_epoch));
    let stale = first.service.admit(&DreamRunRequest::default()).await;
    let refusal = StaleAuthority {
        expected: Some(first_epoch),
        found: Some(fencing_epoch(&fixture, &token).await?),
    };
    assert!(
        matches!(
            &stale,
            Err(DreamServiceError::Store(DreamStoreError::Transaction(
                TransactionError::Stale(found)
            ))) if *found == refusal
        ),
        "a stale epoch must not resume the dream: {stale:?}"
    );
    assert_eq!(dream_rows(&fixture).await?, reconciled);

    // The next nightly run resumes the same dream, alone, and completes it.
    let resumed = next.admit(fixture.project, job).await?;
    next.planner_entered(&fixture, resumed).await?;
    assert_eq!(aggregates(&fixture, "running").await?, [dream]);
    next.pause.release.notify_one();
    let resumed = settled(&fixture, resumed).await?;
    assert_eq!(resumed.status, RunStatus::Completed, "{resumed:?}");
    assert!(
        resumed
            .output
            .as_deref()
            .is_some_and(|output| output.starts_with("memory dream: 1 target(s)")),
        "{resumed:?}"
    );
    assert_eq!(aggregates(&fixture, "completed").await?, [dream]);
    next.end().await?;
    Ok(())
}

#[tokio::test]
async fn timed_out_nightly_dream_resumes_without_restarting_the_daemon() -> Result<()> {
    use gobby_cron::jobs::{Jobs, NewJob};
    use gobby_cron::schedule::ScheduleType;

    let fixture = cron_fixture::TestDb::open()
        .await?
        .context("isolated PostgreSQL hub required")?;
    let machine = tests::machine(&fixture).await?;
    seed(&fixture).await?;
    let mut owner = Owner::start(&fixture, machine, &Uuid::new_v4().to_string()).await?;
    owner.cron.recover().await?;
    owner.reconcile_dreams().await?;

    let mut action_config = owner
        .job_config
        .as_object()
        .context("handler config")?
        .clone();
    action_config.insert("timeout_seconds".into(), 5.into());
    let job = Jobs::create(
        &owner.pool,
        NewJob {
            project_id: fixture.project,
            name: "nightly timeout fixture".into(),
            display_name: None,
            description: None,
            schedule_type: ScheduleType::Cron,
            cron_expr: Some("0 2 * * *".into()),
            interval_seconds: None,
            run_at: None,
            timezone: "UTC".into(),
            action_type: ActionType::Handler,
            action_config,
            enabled: true,
        },
        Utc::now(),
    )
    .await?;
    let job = job.id.parse()?;

    let timed_out = owner.admit(fixture.project, job).await?;
    owner.planner_entered(&fixture, timed_out).await?;
    let active_dreams = aggregates(&fixture, "running").await?;
    let [dream] = active_dreams[..] else {
        anyhow::bail!("expected one active dream: {active_dreams:?}");
    };
    let timed_out = settled(&fixture, timed_out).await?;
    assert_eq!(timed_out.status, RunStatus::Failed, "{timed_out:?}");
    assert_eq!(aggregates(&fixture, "interrupted").await?, [dream]);
    assert!(aggregates(&fixture, "running").await?.is_empty());

    owner.pause.release.notify_one();
    let resumed = owner.admit(fixture.project, job).await?;
    assert_eq!(
        settled(&fixture, resumed).await?.status,
        RunStatus::Completed
    );
    assert_eq!(aggregates(&fixture, "completed").await?, [dream]);
    owner.end().await?;
    Ok(())
}

#[tokio::test]
async fn native_nightly_dream_keeps_its_system_job_in_sync() -> Result<()> {
    use gobby_cron::jobs::{Jobs, NewJob};
    use gobby_cron::schedule::ScheduleType;

    let fixture = cron_fixture::TestDb::open()
        .await?
        .context("isolated PostgreSQL hub required")?;
    let machine = tests::machine(&fixture).await?;
    let mut owner = Owner::start(&fixture, machine, &Uuid::new_v4().to_string()).await?;
    let job = async |enabled, schedule, config: &Value| {
        memory_dream::reconcile_job(&owner.pool, fixture.project, enabled, schedule, config).await
    };
    let read = async || {
        fixture
            .client
            .query_opt(
                "SELECT id, project_id, cron_expr, enabled, is_system, action_config, timezone,
                        next_run_at FROM cron_jobs WHERE name = $1",
                &[&memory_dream::JOB_NAME],
            )
            .await
    };
    let config = &owner.job_config;
    let settings = DreamServiceConfig::default();
    let max_runtime = settings
        .sweep
        .max_runtime
        .context("bounded default sweep")?;
    let expected_timeout =
        max_runtime.as_secs_f64() + settings.sweep.work_unit_timeout.as_secs_f64() + 300.0;
    assert_eq!(config["handler"], memory_dream::HANDLER);
    assert_eq!(config["timeout_seconds"].as_f64(), Some(expected_timeout));
    assert_eq!(config["restart_protected"], true);
    job(false, "0 2 * * *", config).await?;
    assert!(
        read().await?.is_none(),
        "disabled startup must not create a job"
    );

    job(true, "0 2 * * *", config).await?;
    let created = read().await?.context("enabled startup creates the job")?;
    let id: Uuid = created.get("id");
    assert!(created.get::<_, bool>("enabled"));
    assert!(created.get::<_, bool>("is_system"));
    assert_eq!(created.get::<_, String>("cron_expr"), "0 2 * * *");
    assert_eq!(created.get::<_, Value>("action_config"), *config);
    let host_zone = std::env::var("TZ")
        .ok()
        .and_then(|zone| zone.trim().parse::<chrono_tz::Tz>().ok())
        .or_else(|| {
            let path = std::fs::canonicalize("/etc/localtime").ok()?;
            let (_, zone) = path.to_str()?.rsplit_once("zoneinfo/")?;
            zone.parse().ok()
        })
        .unwrap_or(chrono_tz::UTC);
    assert_eq!(created.get::<_, String>("timezone"), host_zone.name());
    assert!(
        created
            .get::<_, Option<chrono::DateTime<Utc>>>("next_run_at")
            .is_some()
    );

    let stale_zone = if host_zone == chrono_tz::UTC {
        "America/Chicago"
    } else {
        "UTC"
    };
    let definition = |project_id, timezone: &str, config: &Value| -> Result<NewJob> {
        Ok(NewJob {
            project_id,
            name: memory_dream::JOB_NAME.into(),
            display_name: None,
            description: None,
            schedule_type: ScheduleType::Cron,
            cron_expr: Some("0 2 * * *".into()),
            interval_seconds: None,
            run_at: None,
            timezone: timezone.into(),
            action_type: ActionType::Handler,
            action_config: config.as_object().context("handler config")?.clone(),
            enabled: true,
        })
    };
    Jobs::reconcile_system_definition(
        &owner.pool,
        definition(fixture.project, stale_zone, config)?,
        Utc::now(),
    )
    .await?;
    Jobs::park(&owner.pool, id, Utc::now()).await?;

    let mut changed = config.clone();
    changed["timeout_seconds"] = 701.into();
    memory_dream::reconcile_job(
        &owner.pool,
        fixture.other_project,
        true,
        "15 3 * * *",
        &changed,
    )
    .await?;
    let repaired = read().await?.context("updated job")?;
    assert_eq!(repaired.get::<_, Uuid>("id"), id);
    assert_eq!(repaired.get::<_, Uuid>("project_id"), fixture.project);
    assert!(repaired.get::<_, bool>("enabled"));
    assert_eq!(repaired.get::<_, String>("cron_expr"), "15 3 * * *");
    assert_eq!(repaired.get::<_, Value>("action_config"), changed);
    assert_eq!(repaired.get::<_, String>("timezone"), host_zone.name());
    assert!(
        repaired
            .get::<_, Option<chrono::DateTime<Utc>>>("next_run_at")
            .is_none()
    );

    job(false, "15 3 * * *", &changed).await?;
    assert!(
        !read()
            .await?
            .context("disabled job exists")?
            .get::<_, bool>("enabled")
    );
    job(true, "15 3 * * *", &changed).await?;
    assert!(
        !read()
            .await?
            .context("disabled job survives repair")?
            .get::<_, bool>("enabled")
    );
    owner.end().await?;

    let legacy_db = cron_fixture::TestDb::open()
        .await?
        .context("isolated PostgreSQL hub required for the legacy row")?;
    let machine = tests::machine(&legacy_db).await?;
    let mut legacy = Owner::start(&legacy_db, machine, &Uuid::new_v4().to_string()).await?;
    let existing = Jobs::create(
        &legacy.pool,
        definition(legacy_db.other_project, stale_zone, &legacy.job_config)?,
        Utc::now(),
    )
    .await?;
    assert!(!existing.is_system);
    memory_dream::reconcile_job(
        &legacy.pool,
        legacy_db.project,
        true,
        "15 3 * * *",
        &changed,
    )
    .await?;
    let repaired = Jobs::get(&legacy_db.client, legacy_db.other_project, &existing.id)
        .await?
        .context("adopted legacy job remains under its original project")?;
    assert!(repaired.is_system);
    assert!(repaired.enabled);
    assert!(repaired.next_run_at.is_some());
    assert_eq!(repaired.timezone, host_zone.name());
    legacy.end().await?;
    Ok(())
}

#[tokio::test]
async fn unusable_dream_settings_leave_the_job_untouched_and_other_cron_runs_recovered()
-> Result<()> {
    use gobby_cron::jobs::{Jobs, NewJob};
    use gobby_cron::schedule::ScheduleType;
    use serde_json::Map;

    let fixture = cron_fixture::TestDb::open()
        .await?
        .context("isolated PostgreSQL hub required")?;
    let machine = tests::machine(&fixture).await?;
    let token = Uuid::new_v4().to_string();
    let mut owner = Owner::start(&fixture, machine, &token).await?;
    owner.cron.recover().await?;
    memory_dream::reconcile_job(
        &owner.pool,
        fixture.project,
        true,
        "15 3 * * *",
        &owner.job_config,
    )
    .await?;
    let dream_row = async || {
        fixture
            .client
            .query_one(
                "SELECT to_jsonb(j) FROM cron_jobs AS j WHERE name = $1",
                &[&memory_dream::JOB_NAME],
            )
            .await
            .map(|row| row.get::<_, Value>(0))
    };
    let before = dream_row().await?;
    let unrelated = Jobs::create(
        &owner.pool,
        NewJob {
            project_id: fixture.project,
            name: "unrelated cron recovery fixture".into(),
            display_name: None,
            description: None,
            schedule_type: ScheduleType::Cron,
            cron_expr: Some("0 4 * * *".into()),
            interval_seconds: None,
            run_at: None,
            timezone: "UTC".into(),
            action_type: ActionType::Handler,
            action_config: Map::from_iter([("handler".into(), "fixture.unrelated".into())]),
            enabled: true,
        },
        Utc::now(),
    )
    .await?;
    let unrelated = unrelated.id.parse()?;
    let invalid = ConfigEpoch {
        revision: 2,
        active_values: Arc::new(Map::from_iter([(
            "memory.dream.schedule_cron".into(),
            "invalid".into(),
        )])),
    };
    for epoch in [invalid, ConfigEpoch::unpublished()] {
        let run = owner.admit(fixture.project, unrelated).await?;
        assert!(active(cron_run(&fixture, run).await?.status));
        owner.end().await?;

        owner = Owner::start_with_dream_job(&fixture, machine, &token, Some(epoch)).await?;
        assert_eq!(owner.cron.recover().await?.interrupted, 1);
        assert_eq!(
            cron_run(&fixture, run).await?.status,
            RunStatus::Interrupted
        );
        assert_eq!(dream_row().await?, before);
        assert!(owner.context.degraded().contains("memory_dream_cron"));
    }
    owner.end().await?;
    Ok(())
}
