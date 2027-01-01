//! Interrupted dream runs are reconciled once per process, before native dream claims open.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::http::{Method, Request, request::Parts};
use gobby_core::{
    admission::{Admission as HttpAdmission, Caller},
    family::{
        ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
        LeaseState, PublishRefused, config_channel,
        lifecycle::{HookError, SpawnKind, StopMode},
    },
    mcp::{ToolCaller, ToolContext},
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    recovery_step::{
        RecoveryProgress, RecoveryRegistry, RecoverySlot, Registration, StepInput, StepOutput,
        StepTiming,
    },
    route_family::RouteFamily,
    schema::{SchemaRunner, schema_identity},
    write_fence::WriteFence,
};
use gobby_memory::{
    MEMORY, MemoryFamily,
    dream::{
        Admission, DreamPlanner, DreamPlannerRequest, DreamRunRequest, DreamServiceConfig,
        DreamServiceError, DreamSweepConfig, MemoryDreamService, NightlyDreamError,
    },
};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use tokio::sync::{Notify, watch};
use uuid::Uuid;

const SLOT: RecoverySlot = RecoverySlot::MemoryDreamReconcile;
const SCOPE_REPAIR: RecoverySlot = RecoverySlot::MemoryProjectionRepair;
const DEPLOYMENT: &str = "dream-recovery-fixture";
const PROJECT: Uuid = Uuid::from_u128(0x7be1a2c4_0d55_4b8e_9a10_000000000001);
const RUNNING: Uuid = Uuid::from_u128(0x7be1a2c4_0d55_4b8e_9a10_0000000000a1);
const STARTED: Uuid = Uuid::from_u128(0x7be1a2c4_0d55_4b8e_9a10_0000000000a2);
const COMPLETED: Uuid = Uuid::from_u128(0x7be1a2c4_0d55_4b8e_9a10_0000000000a3);
const WAIT: Duration = Duration::from_secs(15);

/// What a dead daemon leaves: an aggregate that was running, its started child and a finished run.
const FIXTURE: &str = r#"
INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret) VALUES
  ('dream-recovery-fixture', 1, 'fixture');
INSERT INTO projects (id, name) VALUES
  ('7be1a2c4-0d55-4b8e-9a10-000000000001', 'dream recovery');
INSERT INTO memory_dream_runs (id, project_id, status, options) VALUES
  ('7be1a2c4-0d55-4b8e-9a10-0000000000a1', NULL, 'running', '{"aggregate": true}'),
  ('7be1a2c4-0d55-4b8e-9a10-0000000000a2', '7be1a2c4-0d55-4b8e-9a10-000000000001', 'started', '{}'),
  ('7be1a2c4-0d55-4b8e-9a10-0000000000a3', '7be1a2c4-0d55-4b8e-9a10-000000000001', 'completed', '{}');
"#;

struct NoPublisher;

impl FramePublisher for NoPublisher {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        Ok(())
    }
}

struct Planner;

impl DreamPlanner for Planner {
    async fn generate(&self, _request: DreamPlannerRequest) -> Result<Value, String> {
        Err("the recovery fixture plans nothing".into())
    }
}

/// One daemon process over a database: its memory family, recovery handles and lease.
struct Daemon {
    family: MemoryFamily,
    context: FamilyContext,
    registry: RecoveryRegistry,
    progress: RecoveryProgress,
    lease: watch::Sender<LeaseState>,
    pool: Arc<Pool>,
    service: Arc<MemoryDreamService<Planner>>,
}

/// How a pool comes to hold no current write authority.
#[derive(Clone, Copy, Debug)]
enum LostAuthority {
    Superseded,
    Revoked,
    NeverArmed,
}

/// Which recovery handles the family's context carries.
#[derive(Clone, Copy)]
enum Handles {
    Both,
    ProgressOnly,
    Neither,
}

impl Daemon {
    async fn start(db: &RunDatabase) -> Self {
        Self::start_over(armed_pool(db)).await
    }

    async fn start_over(pool: Pool) -> Self {
        let daemon = Self::over(pool, Handles::Both);
        daemon.start_family().await;
        assert!(daemon.family.bind_dream_http(Arc::clone(&daemon.service)));
        daemon
    }

    fn build(db: &RunDatabase, handles: Handles) -> Self {
        Self::over(armed_pool(db), handles)
    }

    fn over(pool: Pool, handles: Handles) -> Self {
        let pool = Arc::new(pool);
        let registry = RecoveryRegistry::default();
        let progress = RecoveryProgress::new();
        let mut extensions = Extensions::new();
        if matches!(handles, Handles::Both) {
            extensions.insert(registry.clone());
        }
        if !matches!(handles, Handles::Neither) {
            extensions.insert(progress.clone());
        }
        let (lease, lease_state) = watch::channel(LeaseState::Active);
        let (config_publisher, config) = config_channel(ConfigEpoch {
            revision: 1,
            active_values: Arc::default(),
        });
        let context = FamilyContext::new(ContextParts {
            publisher: Arc::new(NoPublisher),
            backend: None,
            lease: Some(lease_state),
            budget: None,
            serve_pool: Some(Arc::clone(&pool)),
            config,
            home: PathBuf::new(),
            degraded: DegradedServices::default(),
            config_publisher,
            startup: None,
            extensions,
        });
        let service = Arc::new(MemoryDreamService::new(
            Arc::clone(&pool),
            Planner,
            DreamServiceConfig::default(),
        ));
        Self {
            family: MemoryFamily::record_fixture(),
            context,
            registry,
            progress,
            lease,
            pool,
            service,
        }
    }

    async fn start_family(&self) {
        RouteFamily::<()>::start(&self.family, &self.context)
            .await
            .expect("start the memory family");
    }

    fn registration(&self) -> Registration {
        self.registry
            .freeze()
            .into_iter()
            .find(|registration| registration.slot == SLOT)
            .expect("memory registers its dream reconcile")
    }

    async fn reconcile(&self, spawn: SpawnKind) -> Result<StepOutput, HookError> {
        let input = StepInput {
            spawn,
            restart_horizon_ms: 0,
            drain: None,
            outcome: None,
            barrier: None,
            barrier_complete: None,
        };
        self.registration().step.run(&self.context, input).await
    }

    fn claims(&self) -> Vec<bool> {
        let family: &dyn RouteFamily<()> = &self.family;
        dream_requests()
            .iter()
            .map(|parts| family.claims(parts))
            .collect()
    }

    /// The status tool's answer for a finished run, which needs no planner.
    async fn status_tool(&self) -> Value {
        self.family
            .dispatch_dream_tool(
                "memory_dream_status",
                &tool_context(),
                json!({"run_id": COMPLETED}),
            )
            .await
            .expect("a verified status call answers")
    }

    async fn assert_closed(&self, why: &str) {
        assert_eq!(self.claims(), [false; 3], "{why}: routes stay with Python");
        assert_eq!(self.status_tool().await, unavailable(), "{why}: tool");
    }

    async fn assert_open(&self, why: &str) {
        assert_eq!(self.claims(), [true; 3], "{why}: routes are native");
        assert_eq!(self.status_tool().await["success"], true, "{why}: tool");
    }

    async fn run(&self, id: Uuid) -> (String, Option<String>) {
        let row = self
            .pool
            .get()
            .await
            .expect("open a reader")
            .query_one(
                "SELECT status, error FROM memory_dream_runs WHERE id = $1",
                &[&id],
            )
            .await
            .expect("read the dream run");
        (row.get(0), row.get(1))
    }

    /// Every column of every run, to prove that none changed.
    async fn snapshot(&self) -> Value {
        self.pool
            .get()
            .await
            .expect("open a reader")
            .query_one(
                "SELECT jsonb_build_object(
                    'runs', (SELECT jsonb_agg(to_jsonb(r) ORDER BY r.id) FROM memory_dream_runs r),
                    'memories', (SELECT jsonb_agg(to_jsonb(m) ORDER BY m.id) FROM memories m)
                )",
                &[],
            )
            .await
            .expect("read every dream run and memory")
            .get(0)
    }

    async fn run_count(&self) -> i64 {
        self.pool
            .get()
            .await
            .expect("open a reader")
            .query_one("SELECT count(*) FROM memory_dream_runs", &[])
            .await
            .expect("count dream runs")
            .get(0)
    }
}

fn unarmed_pool(db: &RunDatabase) -> Pool {
    Pool::build(
        db.url(),
        PoolSettings {
            max_size: 3,
            application_name: "gobby-gdaemon-memory-dream-recovery-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("build private pool")
}

/// The pool serve hands a lease lifetime: armed with that lifetime's write fence.
fn armed_pool(db: &RunDatabase) -> Pool {
    unarmed_pool(db).with_fence(WriteFence::new(DEPLOYMENT, 1))
}

/// One request for each dream route: trigger, status and revert.
fn dream_requests() -> [Parts; 3] {
    [
        (Method::POST, "/memory/dream".to_owned()),
        (Method::GET, format!("/memory/dream/{COMPLETED}")),
        (Method::POST, format!("/memory/dream/{COMPLETED}/revert")),
    ]
    .map(|(method, path)| {
        Request::builder()
            .method(method)
            .uri(path)
            .extension(HttpAdmission::Admitted(Caller::BreakGlass))
            .body(())
            .expect("build a dream request")
            .into_parts()
            .0
    })
}

fn tool_context() -> ToolContext {
    ToolContext {
        caller: Some(ToolCaller::ApiKey {
            user_id: "fixture-user".into(),
        }),
        ..ToolContext::default()
    }
}

fn unavailable() -> Value {
    json!({"success": false, "error": "memory dream coordinator is unavailable"})
}

async fn database() -> RunDatabase {
    tokio::task::spawn_blocking(|| {
        let url = database_url_for_tests().expect("set isolated test hub URL");
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)
            .expect("use isolated test hub");
        let identity = schema_identity();
        let db = start_migrated_run_database(
            &guard,
            identity.runner_protocol_version,
            &identity.root_hash,
            |url| {
                let mut connection = connect_readwrite_without_grant(url)?;
                SchemaRunner::new(&mut connection, "public")?.apply()?;
                Ok(())
            },
        )
        .expect("clone migrated database");
        connect_readwrite_without_grant(db.url())
            .expect("open private database")
            .batch_execute(FIXTURE)
            .expect("seed interrupted dream runs");
        db
    })
    .await
    .expect("prepare dream recovery database")
}

/// Change the database as its owner; the daemon's own pool may not.
async fn alter(db: &RunDatabase, sql: &'static str) {
    let url = db.url().to_owned();
    tokio::task::spawn_blocking(move || {
        connect_readwrite_without_grant(&url)
            .expect("open private database as its owner")
            .batch_execute(sql)
            .expect("change the private database");
    })
    .await
    .expect("join the database change");
}

/// A run in this process outlives its worker, so a respawn must not repeat the step.
#[tokio::test]
async fn the_reconcile_is_registered_once_per_process() {
    let db = database().await;
    let daemon = Daemon::start(&db).await;
    let registration = daemon.registration();
    assert_eq!(registration.family, "memory");
    assert_eq!(registration.timing, StepTiming::OncePerProcess);
}

#[tokio::test]
async fn orphaned_runs_are_interrupted_before_the_first_claim() {
    let db = database().await;
    let daemon = Daemon::start(&db).await;
    daemon.progress.begin_attempt(1);
    daemon.progress.succeed(1, SCOPE_REPAIR);
    daemon.assert_closed("before the reconcile").await;

    let output = daemon
        .reconcile(SpawnKind::FirstStart)
        .await
        .expect("reconcile the orphaned runs");
    assert_eq!(output, StepOutput::Done);
    for orphan in [RUNNING, STARTED] {
        let (status, error) = daemon.run(orphan).await;
        assert_eq!(status, "interrupted", "{orphan}");
        assert!(error.is_some(), "{orphan} says why it stopped");
    }
    assert_eq!(daemon.run(COMPLETED).await, ("completed".to_owned(), None));
    daemon
        .assert_closed("a step result alone does not open claims")
        .await;

    daemon.progress.succeed(1, SLOT);
    daemon.assert_open("the reconciled spawn").await;
}

#[tokio::test]
async fn a_held_trigger_starts_no_run() {
    let db = database().await;
    let daemon = Daemon::start(&db).await;
    daemon.progress.begin_attempt(1);
    let before = daemon.run_count().await;
    let answer = daemon
        .family
        .dispatch_dream_tool("memory_dream", &tool_context(), json!({}))
        .await
        .expect("a verified trigger answers");
    assert_eq!(answer, unavailable());
    assert_eq!(daemon.run_count().await, before);
}

#[tokio::test]
async fn a_failed_reconcile_keeps_claims_closed_and_hides_the_store_error() {
    let db = database().await;
    let daemon = Daemon::start(&db).await;
    daemon.progress.begin_attempt(1);
    daemon.progress.succeed(1, SCOPE_REPAIR);
    alter(
        &db,
        "ALTER TABLE memory_dream_runs RENAME TO moved_dream_runs",
    )
    .await;
    let error = daemon
        .reconcile(SpawnKind::FirstStart)
        .await
        .expect_err("the reconcile reports its failure");
    let HookError::Ordinary { message } = error else {
        panic!("a store failure is an ordinary step failure");
    };
    assert_eq!(message, "memory dream reconcile failed");

    // The slot is recorded failed, so claims stay closed even when the store works again.
    alter(
        &db,
        "ALTER TABLE moved_dream_runs RENAME TO memory_dream_runs",
    )
    .await;
    daemon.progress.fail(1, SLOT);
    daemon.assert_closed("a failed reconcile").await;
}

/// A daemon that lost its lease must not end the run its successor owns.
#[tokio::test]
async fn a_reconcile_without_write_authority_changes_no_run() {
    for lost in [
        LostAuthority::Superseded,
        LostAuthority::Revoked,
        LostAuthority::NeverArmed,
    ] {
        let db = database().await;
        let pool = match lost {
            LostAuthority::NeverArmed => unarmed_pool(&db),
            LostAuthority::Superseded | LostAuthority::Revoked => armed_pool(&db),
        };
        let daemon = Daemon::start_over(pool).await;
        daemon.progress.begin_attempt(1);
        daemon.progress.succeed(1, SCOPE_REPAIR);
        let before = daemon.snapshot().await;
        match lost {
            LostAuthority::Superseded => {
                alter(&db, "UPDATE deployment_runtime SET fencing_epoch = 2").await;
            }
            LostAuthority::Revoked => daemon.pool.revoke_fence(),
            LostAuthority::NeverArmed => {}
        }

        let error = daemon
            .reconcile(SpawnKind::FirstStart)
            .await
            .expect_err("a reconcile without authority fails");
        let HookError::Ordinary { message } = error else {
            panic!("{lost:?}: lost authority is an ordinary step failure");
        };
        assert_eq!(message, "memory dream reconcile failed", "{lost:?}");
        assert_eq!(daemon.snapshot().await, before, "{lost:?}");
        daemon.progress.fail(1, SLOT);
        daemon.assert_closed("a reconcile without authority").await;
    }
}

#[tokio::test]
async fn claims_follow_the_current_spawn_and_the_lease() {
    let db = database().await;
    let daemon = Daemon::start(&db).await;
    daemon.progress.begin_attempt(1);
    daemon.progress.succeed(1, SCOPE_REPAIR);
    daemon.assert_closed("the scope repair alone").await;
    daemon.progress.succeed(1, SLOT);
    daemon.assert_open("both steps of this spawn").await;

    daemon.progress.begin_attempt(2);
    daemon.progress.succeed(1, SLOT);
    daemon.progress.succeed(1, SCOPE_REPAIR);
    daemon.assert_closed("an earlier spawn's successes").await;
    daemon.progress.succeed(2, SLOT);
    daemon.assert_closed("the reconcile alone").await;
    daemon.progress.succeed(2, SCOPE_REPAIR);
    daemon.assert_open("the respawn").await;

    daemon.lease.send_replace(LeaseState::Lost);
    assert_eq!(daemon.claims(), [false; 3], "a lost lease closes routes");
    assert_eq!(daemon.status_tool().await, unavailable(), "and the tools");
}

#[tokio::test]
async fn a_family_without_a_bound_service_leaves_dreams_with_python() {
    let db = database().await;
    let daemon = Daemon::build(&db, Handles::Both);
    daemon.start_family().await;
    daemon.progress.begin_attempt(1);
    daemon.progress.succeed(1, SLOT);
    daemon.progress.succeed(1, SCOPE_REPAIR);
    daemon.assert_closed("no bound service").await;
    assert!(daemon.family.bind_dream_http(Arc::clone(&daemon.service)));
    daemon.assert_open("the bound service").await;
}

#[tokio::test]
async fn claims_need_a_started_family_with_whole_recovery_handles() {
    let db = database().await;
    let unstarted = Daemon::build(&db, Handles::Both);
    assert!(
        unstarted
            .family
            .bind_dream_http(Arc::clone(&unstarted.service))
    );
    unstarted.assert_closed("a family that never started").await;

    let partial = Daemon::build(&db, Handles::ProgressOnly);
    partial.start_family().await;
    assert!(partial.family.bind_dream_http(Arc::clone(&partial.service)));
    partial.progress.begin_attempt(1);
    partial.progress.succeed(1, SLOT);
    partial.progress.succeed(1, SCOPE_REPAIR);
    partial.assert_closed("one recovery handle").await;

    // An isolated fixture has no recovery to wait for.
    let isolated = Daemon::build(&db, Handles::Neither);
    isolated.start_family().await;
    assert!(
        isolated
            .family
            .bind_dream_http(Arc::clone(&isolated.service))
    );
    isolated.assert_open("no recovery handles").await;
}

/// Code defaults: the shipped family registers no step and claims no dream route.
#[tokio::test]
async fn the_production_family_stays_dormant() {
    let db = database().await;
    let daemon = Daemon::build(&db, Handles::Both);
    let family: &dyn RouteFamily<()> = &MEMORY;
    family
        .start(&daemon.context)
        .await
        .expect("start the production family");
    assert!(daemon.registry.freeze().is_empty());
    daemon.progress.begin_attempt(1);
    daemon.progress.succeed(1, SLOT);
    daemon.progress.succeed(1, SCOPE_REPAIR);
    for parts in dream_requests() {
        assert!(!family.claims(&parts), "{} {}", parts.method, parts.uri);
    }
}

/// The next process owns no run yet, so everything still marked active is an orphan.
#[tokio::test]
async fn a_new_process_interrupts_the_run_the_old_one_left() {
    let db = database().await;
    let first = Daemon::start(&db).await;
    first
        .reconcile(SpawnKind::FirstStart)
        .await
        .expect("the first process reconciles");
    let admitted = first
        .service
        .admit(&DreamRunRequest {
            project_id: Some(PROJECT),
            ..DreamRunRequest::default()
        })
        .await
        .expect("admit a run in the first process");
    // The interrupted aggregate covers this request, so it resumes under its own id.
    let Admission::Resumed(live) = admitted else {
        panic!("the interrupted aggregate resumes after the reconcile");
    };
    assert_eq!(live, RUNNING);
    assert_eq!(first.run(live).await.0, "running");
    drop(first);

    let second = Daemon::start(&db).await;
    second
        .reconcile(SpawnKind::FirstStart)
        .await
        .expect("the second process reconciles");
    assert_eq!(second.run(live).await.0, "interrupted");
}

#[tokio::test]
async fn lease_loss_deactivation_closes_admission_without_changing_successor_rows() {
    let db = database().await;
    let daemon = Daemon::start(&db).await;
    daemon.lease.send_replace(LeaseState::Lost);
    daemon.pool.revoke_fence();
    alter(&db, "UPDATE deployment_runtime SET fencing_epoch = 2").await;
    daemon.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
    let before = daemon.snapshot().await;

    RouteFamily::<()>::deactivate(&daemon.family, StopMode::Stop)
        .await
        .expect("deactivate the old family");
    assert_eq!(daemon.snapshot().await, before);
    let admission = daemon.service.start(&DreamRunRequest::default()).await;
    assert!(
        matches!(admission, Err(DreamServiceError::ShuttingDown)),
        "the losing service must close admission: {admission:?}"
    );
    assert_eq!(daemon.snapshot().await, before);
}

#[tokio::test]
async fn lease_loss_shutdown_preserves_successor_rows_after_pool_rebind() {
    let db = database().await;
    let daemon = Daemon::start(&db).await;
    let service = MemoryDreamService::new(
        Arc::clone(&daemon.pool),
        Planner,
        DreamServiceConfig::default(),
    )
    .with_context(daemon.context.clone());
    daemon.lease.send_replace(LeaseState::Lost);
    daemon.pool.revoke_fence();
    alter(&db, "UPDATE deployment_runtime SET fencing_epoch = 2").await;
    daemon.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
    let before = daemon.snapshot().await;

    let interrupted = service.shutdown().await.expect("join losing dream work");

    assert!(interrupted.is_empty(), "the successor owns reconciliation");
    assert_eq!(daemon.snapshot().await, before);
}

#[tokio::test]
async fn ordinary_shutdown_keeps_running_dreams_resumable_and_closes_admission() {
    let db = database().await;
    let daemon = Daemon::start(&db).await;
    alter(
        &db,
        "ALTER TABLE memory_dream_runs ADD CONSTRAINT fixture_refuses_interruption
         CHECK (status <> 'interrupted') NOT VALID",
    )
    .await;

    assert!(daemon.service.shutdown().await.is_err());
    assert_eq!(daemon.run(RUNNING).await.0, "running");
    let admission = daemon.service.start(&DreamRunRequest::default()).await;
    assert!(matches!(admission, Err(DreamServiceError::ShuttingDown)));

    alter(
        &db,
        "ALTER TABLE memory_dream_runs DROP CONSTRAINT fixture_refuses_interruption",
    )
    .await;
    let interrupted = daemon.service.shutdown().await.expect("ordinary shutdown");

    assert!(interrupted.contains(&RUNNING));
    assert_eq!(daemon.run(RUNNING).await.0, "interrupted");
    let admission = daemon.service.start(&DreamRunRequest::default()).await;
    assert!(matches!(admission, Err(DreamServiceError::ShuttingDown)));
}

#[derive(Default)]
struct PlannerPause {
    entered: Notify,
    release: Notify,
    dropped: AtomicBool,
}

struct SignalDrop<'a>(&'a AtomicBool);

impl Drop for SignalDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

struct PausedPlanner {
    pause: Arc<PlannerPause>,
    reject: bool,
}

impl DreamPlanner for PausedPlanner {
    async fn generate(&self, request: DreamPlannerRequest) -> Result<Value, String> {
        let _dropped = SignalDrop(&self.pause.dropped);
        self.pause.entered.notify_one();
        self.pause.release.notified().await;
        if self.reject {
            return Err("fixture planner rejected the request".into());
        }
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

async fn seed_runnable_dream(db: &RunDatabase) {
    alter(
        db,
        "DELETE FROM memory_dream_runs WHERE status IN ('running', 'started');
         INSERT INTO memories (id, project_id, content, created_at, updated_at, tags)
         VALUES (gen_random_uuid(), '7be1a2c4-0d55-4b8e-9a10-000000000001',
                 'lease test candidate', '2025-01-01 00:00:00+00', '2025-01-01 00:00:00+00', '[]');
         INSERT INTO prompts (id, name, content, variables, scope)
         VALUES (gen_random_uuid(), 'fixture/dream-lease', '{{ candidates }}', '{}', 'global');",
    )
    .await;
}

fn paused_service(
    pool: &Arc<Pool>,
    reject: bool,
) -> (Arc<MemoryDreamService<PausedPlanner>>, Arc<PlannerPause>) {
    let pause = Arc::new(PlannerPause::default());
    let planner = PausedPlanner {
        pause: Arc::clone(&pause),
        reject,
    };
    let config = DreamServiceConfig {
        sweep: DreamSweepConfig {
            prompt_path: "fixture/dream-lease".into(),
            related_evidence_enabled: false,
            ..DreamSweepConfig::default()
        },
        ..DreamServiceConfig::default()
    };
    let service = Arc::new(MemoryDreamService::new(Arc::clone(pool), planner, config));
    (service, pause)
}

fn scoped_dream() -> DreamRunRequest {
    DreamRunRequest {
        project_id: Some(PROJECT),
        dry_run: true,
        ..DreamRunRequest::default()
    }
}

/// A suspended or stopped service refuses the calls that run in their caller, like a trigger.
#[tokio::test]
async fn direct_dream_calls_are_refused_while_suspended_or_stopped() {
    for stopped in [false, true] {
        let db = database().await;
        seed_runnable_dream(&db).await;
        let daemon = Daemon::over(armed_pool(&db), Handles::Both);
        daemon.start_family().await;
        let (service, pause) = paused_service(&daemon.pool, false);
        assert!(daemon.family.bind_dream_http(Arc::clone(&service)));
        if stopped {
            service.shutdown().await.expect("stop the service");
        } else {
            daemon.lease.send_replace(LeaseState::Lost);
            RouteFamily::<()>::deactivate(&daemon.family, StopMode::Stop)
                .await
                .expect("suspend the service");
        }
        let before = daemon.snapshot().await;

        // A run that is let in finds its planner released and ends, so only the refusal decides.
        let everything = DreamRunRequest::default();
        pause.release.notify_one();
        let run = tokio::time::timeout(WAIT, service.run(&scoped_dream()))
            .await
            .expect("the scoped run ended");
        pause.release.notify_one();
        let all = tokio::time::timeout(WAIT, service.run_all_due_projects(&everything))
            .await
            .expect("the aggregate run ended");
        pause.release.notify_one();
        let nightly = tokio::time::timeout(WAIT, service.run_nightly())
            .await
            .expect("the nightly run ended");

        assert_eq!(
            [
                matches!(run, Err(DreamServiceError::ShuttingDown)),
                matches!(all, Err(DreamServiceError::ShuttingDown)),
                matches!(
                    nightly,
                    Err(NightlyDreamError::Admission(
                        DreamServiceError::ShuttingDown
                    ))
                ),
            ],
            [true; 3],
            "stopped: {stopped}, scoped: {run:?}, aggregate: {all:?}, nightly: {nightly:?}"
        );
        assert_eq!(daemon.snapshot().await, before, "stopped: {stopped}");
    }
}

async fn next_epoch(db: &RunDatabase, daemon: &Daemon) {
    daemon.lease.send_replace(LeaseState::Lost);
    daemon.pool.revoke_fence();
    alter(db, "UPDATE deployment_runtime SET fencing_epoch = 2").await;
    daemon.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
    daemon.lease.send_replace(LeaseState::Active);
}

async fn deactivation_with_live_dream(lease: LeaseState) -> bool {
    let db = database().await;
    seed_runnable_dream(&db).await;
    let daemon = Daemon::over(armed_pool(&db), Handles::Both);
    daemon.start_family().await;
    let (service, pause) = paused_service(&daemon.pool, false);
    assert!(daemon.family.bind_dream_http(Arc::clone(&service)));
    let request = scoped_dream();
    let Admission::Admitted(id) = service.start(&request).await.expect("start the job") else {
        panic!("the job must be new");
    };
    tokio::time::timeout(WAIT, pause.entered.notified())
        .await
        .expect("the planner is running");
    let before = daemon.snapshot().await;
    daemon.lease.send_replace(lease);

    tokio::time::timeout(
        WAIT,
        RouteFamily::<()>::deactivate(&daemon.family, StopMode::Stop),
    )
    .await
    .expect("family deactivation finished")
    .expect("deactivate family");

    let joined = pause.dropped.load(Ordering::Acquire);
    assert_eq!(daemon.snapshot().await, before);
    assert_eq!(daemon.run(id).await.0, "running");
    service.shutdown().await.expect("clean up the test service");
    joined
}

#[tokio::test]
async fn lease_loss_deactivation_joins_the_old_job() {
    assert!(deactivation_with_live_dream(LeaseState::Lost).await);
}

#[tokio::test]
async fn same_lease_deactivation_keeps_the_old_job() {
    assert!(!deactivation_with_live_dream(LeaseState::Active).await);
}

#[tokio::test]
async fn suspension_joins_a_launch_that_already_holds_admission() {
    let db = database().await;
    seed_runnable_dream(&db).await;
    let daemon = Daemon::over(armed_pool(&db), Handles::Both);
    daemon.start_family().await;
    let (service, _) = paused_service(&daemon.pool, false);
    assert!(daemon.family.bind_dream_http(Arc::clone(&service)));
    let mut connection = daemon.pool.get().await.expect("open lock connection");
    let lock = connection
        .transaction()
        .await
        .expect("begin lock transaction");
    lock.batch_execute("LOCK TABLE memory_dream_runs IN ACCESS EXCLUSIVE MODE")
        .await
        .expect("hold the run table until admission and deactivation are pending");
    let request = scoped_dream();
    let launch = service.start(&request);
    tokio::pin!(launch);
    let wait_for_admission = async {
        let observer = daemon.pool.get().await.expect("open observer connection");
        loop {
            let waiting: bool = observer
                .query_one(
                    "SELECT EXISTS (SELECT FROM pg_locks WHERE locktype = 'relation' \
                     AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
                     AND relation = 'memory_dream_runs'::regclass AND NOT granted)",
                    &[],
                )
                .await
                .expect("observe admission waiting on the run table")
                .get(0);
            if waiting {
                break;
            }
        }
    };
    tokio::time::timeout(WAIT, async {
        tokio::select! {
            result = &mut launch => panic!("launch must wait for the table lock: {result:?}"),
            () = wait_for_admission => {}
        }
    })
    .await
    .expect("launch holds admission while waiting for the run table");

    daemon.lease.send_replace(LeaseState::Lost);
    let deactivate = RouteFamily::<()>::deactivate(&daemon.family, StopMode::Stop);
    tokio::pin!(deactivate);
    tokio::select! {
        biased;
        result = &mut deactivate => panic!("deactivation must wait for admission: {result:?}"),
        () = std::future::ready(()) => {}
    }

    lock.rollback().await.expect("release the run table lock");
    let (admitted, deactivated) =
        tokio::time::timeout(WAIT, async { tokio::join!(launch, deactivate) })
            .await
            .expect("the old launch and deactivation finished");
    let Admission::Admitted(id) = admitted.expect("the first launch admitted") else {
        panic!("the first launch must be new");
    };
    deactivated.expect("deactivation joins the admitted job");
    assert_eq!(
        Arc::strong_count(&service),
        2,
        "the job released its service"
    );
    assert_eq!(daemon.run(id).await.0, "running");
    let before = daemon.snapshot().await;
    let refused = service.start(&request).await;
    assert!(matches!(refused, Err(DreamServiceError::ShuttingDown)));
    assert_eq!(daemon.snapshot().await, before);
}

#[tokio::test]
async fn lease_recovery_drains_before_reconciling_and_reopens_only_after_success() {
    let db = database().await;
    seed_runnable_dream(&db).await;
    let daemon = Daemon::over(armed_pool(&db), Handles::Both);
    daemon.start_family().await;
    let (service, pause) = paused_service(&daemon.pool, false);
    assert!(daemon.family.bind_dream_http(Arc::clone(&service)));
    let request = scoped_dream();
    let Admission::Admitted(id) = service.start(&request).await.expect("start old job") else {
        panic!("the old job must be new");
    };
    tokio::time::timeout(WAIT, pause.entered.notified())
        .await
        .expect("old job entered the planner");

    // Recovery must be safe even if the previous deactivation hit its deadline.
    next_epoch(&db, &daemon).await;
    daemon.progress.begin_attempt(2);
    daemon.progress.succeed(2, SCOPE_REPAIR);
    alter(
        &db,
        "ALTER TABLE memory_dream_runs ADD CONSTRAINT fixture_refuses_interruption
         CHECK (status <> 'interrupted') NOT VALID",
    )
    .await;
    let failed = tokio::time::timeout(WAIT, daemon.reconcile(SpawnKind::FirstStart))
        .await
        .expect("recovery joined the old job before trying the write");
    assert!(failed.is_err());
    assert!(pause.dropped.load(Ordering::Acquire), "old planner is gone");
    assert_eq!(daemon.run(id).await.0, "running");
    daemon.progress.fail(2, SLOT);
    daemon.assert_closed("failed reconcile").await;
    let refused = service.start(&request).await;
    assert!(matches!(refused, Err(DreamServiceError::ShuttingDown)));

    alter(
        &db,
        "ALTER TABLE memory_dream_runs DROP CONSTRAINT fixture_refuses_interruption",
    )
    .await;
    daemon.progress.begin_attempt(3);
    daemon.progress.succeed(3, SCOPE_REPAIR);
    daemon
        .reconcile(SpawnKind::FirstStart)
        .await
        .expect("retry reconcile");
    assert_eq!(daemon.run(id).await.0, "interrupted");
    daemon.progress.succeed(3, SLOT);
    daemon.assert_open("successful reconcile").await;
    assert!(matches!(
        service.start(&request).await.expect("admit after regain"),
        Admission::Admitted(_) | Admission::Resumed(_)
    ));
    service.shutdown().await.expect("join the new job");
    daemon
        .reconcile(SpawnKind::FirstStart)
        .await
        .expect("recovery after permanent shutdown");
    let closed = service.start(&request).await;
    assert!(matches!(closed, Err(DreamServiceError::ShuttingDown)));
}

struct ReboundRun {
    before: Value,
    after: Value,
    request_refused: Option<bool>,
}

async fn run_across_rebind(request_scope: bool, reject: bool) -> ReboundRun {
    let db = database().await;
    seed_runnable_dream(&db).await;
    let daemon = Daemon::over(armed_pool(&db), Handles::Both);
    let (service, pause) = paused_service(&daemon.pool, reject);
    let request = scoped_dream();
    let capture = daemon.pool.capture_fence();
    let launch = service.start(&request);
    let admission = if request_scope {
        capture.clone().scope(launch).await
    } else {
        launch.await
    };
    assert!(matches!(admission, Ok(Admission::Admitted(_))));
    tokio::time::timeout(WAIT, pause.entered.notified())
        .await
        .expect("job entered planner under the old epoch");
    let before = daemon.snapshot().await;
    assert_eq!(Arc::strong_count(&service), 2);

    next_epoch(&db, &daemon).await;
    pause.release.notify_one();
    tokio::time::timeout(WAIT, async {
        // The job keeps the other service reference through failure persistence.
        while Arc::strong_count(&service) > 1 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("old job finished after the planner was released");

    ReboundRun {
        before,
        after: daemon.snapshot().await,
        request_refused: request_scope.then(|| capture.refused()),
    }
}

#[tokio::test]
async fn old_request_scope_cannot_publish_a_plan_after_rebind() {
    let run = run_across_rebind(true, false).await;
    assert_eq!(run.after, run.before);
    assert_eq!(run.request_refused, Some(true));
}

#[tokio::test]
async fn old_direct_start_cannot_publish_a_plan_after_rebind() {
    let run = run_across_rebind(false, false).await;
    assert_eq!(run.after, run.before);
}

#[tokio::test]
async fn old_request_scope_cannot_persist_planner_failure_after_rebind() {
    let run = run_across_rebind(true, true).await;
    assert_eq!(run.after, run.before);
    assert_eq!(run.request_refused, Some(true));
}

#[tokio::test]
async fn old_direct_start_cannot_persist_planner_failure_after_rebind() {
    let run = run_across_rebind(false, true).await;
    assert_eq!(run.after, run.before);
}
