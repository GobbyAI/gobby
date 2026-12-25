//! The real recovery driver runs the memory family's dream reconcile once per process, and the
//! family's dream claims follow each spawn's recorded results.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::http::Request;
use gobby_core::admission::{Admission as HttpAdmission, Caller};
use gobby_core::bootstrap::RunMode;
use gobby_core::family::{
    ConfigEpoch, ContextParts, DegradedServices, Extensions, FamilyContext, FramePublisher,
    LeaseState, PublishRefused, config_channel,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::recovery_step::{RecoveryProgress, RecoveryRegistry, RecoverySlot};
use gobby_core::route_family::RouteFamily;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_core::write_fence::WriteFence;
use gobby_memory::MemoryFamily;
use gobby_memory::dream::{
    Admission, DreamPlanner, DreamPlannerRequest, DreamRunRequest, DreamServiceConfig,
    MemoryDreamService,
};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::Value;
use tokio::sync::watch;
use uuid::Uuid;

use super::driver::RecoveryDriver;
use super::{SlotOwner, SlotSpec};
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

/// One daemon process: its recovery driver and its memory family with a bound dream service.
struct Process {
    driver: RecoveryDriver,
    family: MemoryFamily,
    service: Arc<MemoryDreamService<Planner>>,
    pool: Arc<Pool>,
    row: StartupProgress,
    _lease: watch::Sender<LeaseState>,
}

impl Process {
    async fn start(db: &RunDatabase) -> Self {
        let pool = Arc::new(
            Pool::build(
                db.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-dream-driver-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )
            .expect("build private pool")
            .with_fence(WriteFence::new(DEPLOYMENT, 1)),
        );
        let registry = RecoveryRegistry::default();
        let progress = RecoveryProgress::new();
        let mut extensions = Extensions::new();
        extensions.insert(registry.clone());
        extensions.insert(progress.clone());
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
        let driver = RecoveryDriver::new(
            ORDER,
            registry.freeze(),
            Vec::new(),
            context,
            progress,
            RunMode::Standalone,
            0,
        );
        Self {
            driver,
            family,
            service,
            pool,
            row: StartupProgress::new(),
            _lease: lease,
        }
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
        let parts = Request::post("/memory/dream")
            .extension(HttpAdmission::Admitted(Caller::BreakGlass))
            .body(())
            .expect("build a dream trigger")
            .into_parts()
            .0;
        RouteFamily::<()>::claims(&self.family, &parts)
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
    let first = Process::start(&db).await;
    first.spawn().await;
    assert_eq!(first.status(ORPHAN).await, "interrupted");
    assert!(first.claims_dreams(), "the first spawn reconciled");

    let live = first.admit().await;
    first.worker_exits();
    first.spawn().await;
    assert_eq!(first.status(live).await, "running", "the respawn kept it");
    assert!(first.claims_dreams(), "the respawn opens claims again");
    drop(first);

    let second = Process::start(&db).await;
    second.spawn().await;
    assert_eq!(second.status(live).await, "interrupted");
    assert!(second.claims_dreams(), "the new process reconciled");
}
