//! Interrupted dream runs are reconciled once per process, before native dream claims open.

use std::{path::PathBuf, sync::Arc, time::Duration};

use axum::http::{Method, Request, request::Parts};
use gobby_core::{
    admission::{Admission as HttpAdmission, Caller},
    family::{
        ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
        LeaseState, PublishRefused, config_channel,
        lifecycle::{HookError, SpawnKind},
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
        MemoryDreamService,
    },
};
use gobby_test_support::{
    database::{RunDatabase, start_migrated_run_database},
    hub_guard::{check_test_hub, database_url_for_tests},
};
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

const SLOT: RecoverySlot = RecoverySlot::MemoryDreamReconcile;
const SCOPE_REPAIR: RecoverySlot = RecoverySlot::MemoryProjectionRepair;
const DEPLOYMENT: &str = "dream-recovery-fixture";
const PROJECT: Uuid = Uuid::from_u128(0x7be1a2c4_0d55_4b8e_9a10_000000000001);
const RUNNING: Uuid = Uuid::from_u128(0x7be1a2c4_0d55_4b8e_9a10_0000000000a1);
const STARTED: Uuid = Uuid::from_u128(0x7be1a2c4_0d55_4b8e_9a10_0000000000a2);
const COMPLETED: Uuid = Uuid::from_u128(0x7be1a2c4_0d55_4b8e_9a10_0000000000a3);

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
                "SELECT jsonb_agg(to_jsonb(r) ORDER BY r.id) FROM memory_dream_runs r",
                &[],
            )
            .await
            .expect("read every dream run")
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
