//! The real recovery driver runs the memory family's dream reconcile once per process, and the
//! family's dream claims follow each spawn's recorded results.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::http::Request;
use gobby_core::admission::{Admission as HttpAdmission, Caller};
use gobby_core::bootstrap::RunMode;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
    LeaseState, PublishRefused, config_channel,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::recovery_step::{RecoveryProgress, RecoveryRegistry, RecoverySlot};
use gobby_core::route_family::RouteFamily;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_memory::MemoryFamily;
use gobby_memory::background::run_reconcile_fixture;
use gobby_memory::dream::{
    Admission, DreamPlanner, DreamPlannerRequest, DreamRunRequest, DreamServiceConfig,
    DreamServiceError, DreamStoreError, MemoryDreamService,
};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::Value;
use uuid::Uuid;

use super::driver::{HorizonRule, RecoveryDriver};
use super::{SlotOwner, SlotSpec};
use crate::lease::{ActiveDaemonLease, LeaseLifetime};
use crate::lifecycle::backend::SupervisorExit;
use crate::lifecycle::test_channel::ScriptedChannel;
use crate::lifecycle::worker_handshake::WorkerSession;
use crate::lifecycle::worker_phases::{RecoveryFailure, WorkerStartError};
use crate::startup::progress::StartupProgress;

/// The two slots dream claims wait for, without a worker op, so only the native registrations
/// can serve them.
const ORDER: &[SlotSpec] = &[
    native_slot(RecoverySlot::MemoryDreamReconcile, SlotOwner::R3),
    native_slot(
        RecoverySlot::MemoryProjectionRepair,
        SlotOwner::Reserved("R2"),
    ),
];
const DEPLOYMENT: &str = "dream-driver-fixture";
const PROJECT: Uuid = Uuid::from_u128(0x7be1a2c4_0d55_4b8e_9a20_000000000001);
const ORPHAN: Uuid = Uuid::from_u128(0x7be1a2c4_0d55_4b8e_9a20_0000000000a1);
const FIXTURE: &str = "
INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret) VALUES
  ('dream-driver-fixture', 1, 'fixture');
INSERT INTO projects (id, name) VALUES
  ('7be1a2c4-0d55-4b8e-9a20-000000000001', 'dream recovery driver');
INSERT INTO memory_dream_runs (id, project_id, status) VALUES
  ('7be1a2c4-0d55-4b8e-9a20-0000000000a1', '7be1a2c4-0d55-4b8e-9a20-000000000001', 'running');
";

const fn native_slot(slot: RecoverySlot, owner: SlotOwner) -> SlotSpec {
    SlotSpec {
        slot,
        python_op: None,
        owner,
        census: &[],
        hub_only: false,
        node_only: false,
    }
}

struct NoPublisher;

impl FramePublisher for NoPublisher {
    fn publish_frames(&self, _: &Value, _: Vec<String>) -> Result<(), PublishRefused> {
        Ok(())
    }
}

struct Planner;

impl DreamPlanner for Planner {
    async fn generate(&self, _request: DreamPlannerRequest) -> Result<Value, String> {
        Err("the driver fixture plans nothing".into())
    }
}

fn lease(db: &RunDatabase) -> ActiveDaemonLease {
    let pool = Pool::build(
        db.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-dream-driver-lease".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )
    .expect("build the private lease pool");
    ActiveDaemonLease::new(
        Arc::new(pool),
        "dream-driver",
        DEPLOYMENT,
        RunMode::Standalone,
    )
    .expect("build a lease")
}

/// One daemon process: its recovery driver and its memory family with a bound dream service.
struct Process {
    driver: Arc<RecoveryDriver>,
    family: MemoryFamily,
    service: Arc<MemoryDreamService<Planner>>,
    pool: Arc<Pool>,
    row: StartupProgress,
    lease: ActiveDaemonLease,
    retirements: Arc<AtomicUsize>,
    context: FamilyContext,
}

impl Process {
    async fn start(db: &RunDatabase) -> Self {
        let mut process = Self::prepare(db).await;
        assert!(
            process
                .lease
                .try_acquire()
                .await
                .expect("initial acquisition")
        );
        process.rebind();
        process
    }

    async fn prepare(db: &RunDatabase) -> Self {
        Self::prepare_with_recovery(db, ORDER, |_| {}).await
    }

    async fn prepare_with_recovery(
        db: &RunDatabase,
        order: &'static [SlotSpec],
        register: impl FnOnce(&RecoveryRegistry),
    ) -> Self {
        let pool = Arc::new(
            Pool::build(
                db.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-dream-driver-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .expect("build private pool"),
        );
        let registry = RecoveryRegistry::default();
        register(&registry);
        let progress = RecoveryProgress::new();
        let mut extensions = Extensions::new();
        extensions.insert(gobby_memory::graph::MaintenanceCoordination::default());
        extensions.insert(registry.clone());
        extensions.insert(progress.clone());
        let mut lease = lease(db);
        let lease_state = lease.subscribe();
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
        let family = MemoryFamily::record_fixture();
        RouteFamily::<()>::start(&family, &context)
            .await
            .expect("start the memory family");
        let service = Arc::new(MemoryDreamService::new(
            Arc::clone(&pool),
            Planner,
            DreamServiceConfig::default(),
        ));
        assert!(family.bind_dream_http(Arc::clone(&service)));
        let driver = Arc::new(RecoveryDriver::new(
            order,
            registry.freeze(),
            Vec::new(),
            context.clone(),
            progress,
            RunMode::Standalone,
            0,
        ));
        lease.require_retirement();
        driver.install_epoch_retirement(&mut lease);
        let retirements = Arc::new(AtomicUsize::new(0));
        let calls = Arc::clone(&retirements);
        let before_publication = lease.subscribe();
        let serve_pool = Arc::clone(&pool);
        lease.observe_retirement(move || {
            assert_ne!(*before_publication.borrow(), LeaseState::Active);
            assert!(!serve_pool.capture_fence().is_armed_for(&serve_pool));
            calls.fetch_add(1, Ordering::SeqCst);
        });
        Self {
            driver,
            family,
            service,
            pool,
            row: StartupProgress::new(),
            lease,
            retirements,
            context,
        }
    }

    fn rebind(&self) {
        self.pool
            .rebind_fence(self.lease.write_fence().expect("held lease"));
    }

    async fn acquire(&mut self, previous: Option<LeaseLifetime>) -> LeaseLifetime {
        self.lease
            .begin_lifetime(previous)
            .await
            .expect("acquire the lease")
            .expect("the lease is available")
    }

    /// One worker spawn through the recovery order, claims held until the order reaches its slots.
    async fn spawn(&self) {
        let round = self.driver.begin_round(&self.row);
        self.driver.note_spawned();
        assert!(!self.claims_dreams(), "spawn {} starts closed", round.n);
        let mut session = WorkerSession::new(round.n).expect("a nonzero fixture generation");
        let outcome = self
            .driver
            .run_order(
                &mut ScriptedChannel::default(),
                &mut session,
                round,
                0,
                &self.row,
            )
            .await;
        // The fixture order ends after its slots, before the hook barrier.
        assert!(
            matches!(
                outcome,
                Err(WorkerStartError::Recovery {
                    cause: RecoveryFailure::BarrierIncomplete,
                    ..
                })
            ),
            "{outcome:?}"
        );
    }

    fn worker_exits(&self) {
        self.driver.note_child_exited(&self.row);
        self.driver.note_worker_reaped();
    }

    fn claims_dreams(&self) -> bool {
        self.claims("/memory/dream")
    }

    fn claims(&self, path: &str) -> bool {
        let parts = Request::post(path)
            .extension(HttpAdmission::Admitted(Caller::BreakGlass))
            .body(())
            .expect("build a memory request")
            .into_parts()
            .0;
        RouteFamily::<()>::claims(&self.family, &parts)
    }

    async fn admissions(&self) -> (bool, bool, bool) {
        (
            self.claims("/api/memories"),
            self.claims_dreams(),
            run_reconcile_fixture(&self.context, None).await.is_some(),
        )
    }

    async fn admit(&self) -> Uuid {
        let admission = self
            .service
            .admit(&DreamRunRequest {
                project_id: Some(PROJECT),
                ..DreamRunRequest::default()
            })
            .await
            .expect("ask for a dream run");
        match admission {
            Admission::Admitted(id) => id,
            _ => panic!("the interrupted orphan no longer blocks a new run"),
        }
    }

    async fn status(&self, id: Uuid) -> String {
        self.pool
            .get()
            .await
            .expect("open a reader")
            .query_one("SELECT status FROM memory_dream_runs WHERE id = $1", &[&id])
            .await
            .expect("read the dream run")
            .get(0)
    }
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
            .expect("seed the orphaned dream run");
        db
    })
    .await
    .expect("prepare the driver database")
}

/// Change a table as its owner; the daemon's own pool may not.
async fn alter(db: &RunDatabase, sql: &'static str) {
    let url = db.url().to_owned();
    tokio::task::spawn_blocking(move || {
        connect_readwrite_without_grant(&url)
            .expect("open private database as its owner")
            .batch_execute(sql)
            .expect("alter the dream run table");
    })
    .await
    .expect("join the table change");
}

async fn admissions_after_lease_exit(
    exit: SupervisorExit,
    state: LeaseState,
) -> (bool, bool, bool) {
    let db = database().await;
    let mut process = Process::prepare(&db).await;
    let lifetime = process.acquire(None).await;
    process.rebind();
    process.spawn().await;
    let open = (true, true, true);
    let closed = (false, false, false);
    assert_eq!(process.admissions().await, open, "initial repair");
    let progress = process
        .context
        .extension::<RecoveryProgress>()
        .expect("progress");
    let retired = progress.current().spawn;
    assert_ne!(retired, 0);
    process.worker_exits();
    lifetime.lose();
    process.driver.after_lifetime(&Ok(exit), &process.row);
    process.pool.revoke_fence();
    if state == LeaseState::Standby {
        process.lease.release().await.expect("release the lease");
    }
    assert_eq!(process.context.lease_state(), Some(state));
    assert_eq!(process.admissions().await, closed, "at lease exit");

    // A late completion from the old worker must not reopen either route.
    progress.succeed(retired, RecoverySlot::MemoryProjectionRepair);
    progress.succeed(retired, RecoverySlot::MemoryDreamReconcile);
    let _next = process.acquire(Some(lifetime)).await;
    assert_eq!(process.context.lease_state(), Some(LeaseState::Active));
    let regained = process.admissions().await;
    assert_eq!(process.status(ORPHAN).await, "interrupted");
    assert_eq!(
        regained, closed,
        "record, dream and background before the new spawn"
    );
    assert_eq!(progress.current().spawn, 0);
    process.rebind();
    assert_eq!(
        process.admissions().await,
        closed,
        "rebound before the new spawn"
    );
    process.spawn().await;
    process.admissions().await
}

#[tokio::test]
async fn lease_loss_closes_memory_until_the_next_repair() {
    assert_eq!(
        admissions_after_lease_exit(SupervisorExit::LeaseLost, LeaseState::Lost).await,
        (true, true, true),
        "fresh repair"
    );
}

#[tokio::test]
async fn standby_closes_memory_until_the_next_repair() {
    assert_eq!(
        admissions_after_lease_exit(SupervisorExit::Standby, LeaseState::Standby).await,
        (true, true, true),
        "fresh repair"
    );
}

#[tokio::test]
async fn terminal_restart_keeps_memory_open_under_the_same_lease() {
    let db = database().await;
    let mut process = Process::prepare(&db).await;
    let lifetime = process.acquire(None).await;
    process.rebind();
    let epoch = process.lease.fence().expect("initial fence").epoch;
    process.spawn().await;
    process.worker_exits();
    process
        .driver
        .after_lifetime(&Ok(SupervisorExit::RestartTerminals), &process.row);
    process.pool.revoke_fence();
    let _next = process.acquire(Some(lifetime)).await;
    assert_eq!(process.lease.fence().expect("retained fence").epoch, epoch);
    assert_eq!(process.retirements.load(Ordering::SeqCst), 0);
    process.rebind();
    assert_eq!(process.admissions().await, (true, true, true));
}

#[tokio::test]
async fn terminal_restart_with_a_lost_lease_closes_memory_before_the_new_spawn() {
    let db = database().await;
    let mut process = Process::prepare(&db).await;
    let lifetime = process.acquire(None).await;
    process.rebind();
    let epoch = process.lease.fence().expect("initial fence").epoch;
    process.spawn().await;
    assert_eq!(process.admissions().await, (true, true, true));
    process.worker_exits();
    process
        .driver
        .after_lifetime(&Ok(SupervisorExit::RestartTerminals), &process.row);
    process.pool.revoke_fence();
    process.lease.loss().publish();
    let _next = process.acquire(Some(lifetime)).await;
    assert!(process.lease.fence().expect("fresh fence").epoch > epoch);
    assert_eq!(process.retirements.load(Ordering::SeqCst), 1);
    assert_eq!(
        process.admissions().await,
        (false, false, false),
        "fresh epoch"
    );
    process.rebind();
    assert_eq!(process.admissions().await, (false, false, false));
    process.spawn().await;
    assert_eq!(process.admissions().await, (true, true, true));
}

#[tokio::test]
async fn a_failed_reacquisition_retires_memory_on_the_next_fresh_epoch() {
    let db = database().await;
    let mut process = Process::prepare(&db).await;
    let lifetime = process.acquire(None).await;
    process.rebind();
    process.spawn().await;
    process.worker_exits();
    process
        .driver
        .after_lifetime(&Ok(SupervisorExit::RestartTerminals), &process.row);
    process.pool.revoke_fence();
    process.lease.loss().publish();
    process
        .lease
        .release()
        .await
        .expect("release the old lease");
    let mut contender = lease(&db);
    assert!(contender.try_acquire().await.expect("hold the lease"));
    assert!(
        process
            .lease
            .begin_lifetime(Some(lifetime))
            .await
            .expect("contend")
            .is_none()
    );
    assert_eq!(process.admissions().await, (false, false, false));
    contender.release().await.expect("release the lease");
    let _next = process.acquire(None).await;
    assert_eq!(
        process.admissions().await,
        (false, false, false),
        "after retry"
    );
    process.rebind();
    process.spawn().await;
    assert_eq!(process.admissions().await, (true, true, true));
}

#[tokio::test]
async fn a_failed_first_acquisition_keeps_the_start_horizon() {
    let db = database().await;
    let mut contender = lease(&db);
    assert!(contender.try_acquire().await.expect("hold the lease"));
    let mut process = Process::prepare(&db).await;
    assert!(
        process
            .lease
            .begin_lifetime(None)
            .await
            .expect("contend")
            .is_none()
    );
    contender.release().await.expect("release the lease");
    let _first = process.acquire(None).await;
    assert_eq!(process.retirements.load(Ordering::SeqCst), 0);
    assert!(matches!(
        process.driver.begin_round(&process.row).horizon,
        HorizonRule::Bind(0)
    ));
}

#[tokio::test]
async fn a_missing_required_retirement_refuses_the_next_epoch() {
    let db = database().await;
    let mut lease = lease(&db);
    lease.require_retirement();
    let first = lease
        .begin_lifetime(None)
        .await
        .expect("initial acquisition")
        .expect("held lease");
    first.lose();
    let state = lease.subscribe();
    let error = lease
        .begin_lifetime(Some(first))
        .await
        .err()
        .expect("a missing retirement must fail");
    assert_eq!(error.to_string(), "lease epoch retirement is missing");
    assert_eq!(*state.borrow(), LeaseState::Standby);
    assert!(lease.write_fence().is_none());
}

#[tokio::test]
async fn a_request_captured_before_loss_cannot_write_after_rebind() {
    let db = database().await;
    let mut process = Process::prepare(&db).await;
    let lifetime = process.acquire(None).await;
    process.rebind();
    process.spawn().await;
    let captured = process.pool.capture_fence();
    assert!(process.claims_dreams());
    process.worker_exits();
    lifetime.lose();
    process
        .driver
        .after_lifetime(&Ok(SupervisorExit::LeaseLost), &process.row);
    process.pool.revoke_fence();
    let _next = process.acquire(Some(lifetime)).await;
    process.rebind();
    process.spawn().await;
    assert!(process.claims_dreams());
    let request = DreamRunRequest {
        project_id: Some(PROJECT),
        ..DreamRunRequest::default()
    };
    let outcome = captured.scope(process.service.admit(&request)).await;
    assert!(matches!(
        outcome,
        Err(DreamServiceError::Store(DreamStoreError::Transaction(
            TransactionError::Stale(_)
        )))
    ));
    let fresh = process.admit().await;
    assert_eq!(process.status(fresh).await, "running");
}

/// Only a success is remembered for the process, so the next spawn retries a failed reconcile.
#[tokio::test]
async fn a_failed_reconcile_runs_again_in_the_next_spawn() {
    let db = database().await;
    let process = Process::start(&db).await;
    alter(
        &db,
        "ALTER TABLE memory_dream_runs RENAME TO moved_dream_runs",
    )
    .await;
    process.spawn().await;
    assert!(!process.claims_dreams(), "the failed reconcile");

    alter(
        &db,
        "ALTER TABLE moved_dream_runs RENAME TO memory_dream_runs",
    )
    .await;
    assert_eq!(process.status(ORPHAN).await, "running");
    process.worker_exits();
    process.spawn().await;
    assert_eq!(process.status(ORPHAN).await, "interrupted");
    assert!(process.claims_dreams(), "the retried reconcile");
}

/// A worker respawn does not end this process's dream run, so only the next process may
/// interrupt it.
#[tokio::test]
async fn a_respawn_keeps_a_live_dream_run_and_a_new_process_interrupts_it() {
    let db = database().await;
    let mut first = Process::start(&db).await;
    first.spawn().await;
    assert_eq!(first.status(ORPHAN).await, "interrupted");
    assert!(first.claims_dreams(), "the first spawn reconciled");

    let live = first.admit().await;
    first.worker_exits();
    first.spawn().await;
    assert_eq!(first.status(live).await, "running", "the respawn kept it");
    assert!(first.claims_dreams(), "the respawn opens claims again");
    first
        .lease
        .release()
        .await
        .expect("release the first lease");
    drop(first);

    let second = Process::start(&db).await;
    second.spawn().await;
    assert_eq!(second.status(live).await, "interrupted");
    assert!(second.claims_dreams(), "the new process reconciled");
}

#[path = "no_worker_memory_tests.rs"]
mod no_worker_memory_tests;
