use super::*;

use std::sync::Mutex;
use std::sync::atomic::AtomicU64;

use axum::Router;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::lifecycle::{ActivationEntry, HookError};
use gobby_core::recovery_step::{
    BarrierOutcome, DrainFields, NativeRecoveryStep, Registration, StepInput, StepOutput,
    StepTiming,
};
use gobby_core::route_family::BoxFut;
use tokio::sync::Notify;

use crate::front_door::FrontDoorState;
use crate::lifecycle::ownership::{OwnerKey, OwnerRow, OwnerSnapshot};
use crate::lifecycle::recovery::RECOVERY_ORDER;
use crate::lifecycle::recovery::driver::{NoWorkerRecoveryOutcome, OrderReport, RecoveryRow};

const CRON_OWNER_KEYS: &[OwnerKey] = &[
    OwnerKey::PeriodicStep("check-due-jobs"),
    OwnerKey::PeriodicStep("run-history-cleanup"),
    OwnerKey::Recovery(RecoverySlot::CronScheduler),
];

impl RecoveryDriver {
    async fn run_without_worker(&self, row: &dyn RecoveryRow) -> OrderReport {
        static GENERATION: AtomicU64 = AtomicU64::new(1);
        let outcome = self
            .run_native_round(
                row,
                GENERATION.fetch_add(1, Ordering::Relaxed),
                None,
                || true,
            )
            .await
            .expect("native round executes")
            .expect("native round finishes");
        OrderReport {
            failed: outcome.failed().to_vec(),
        }
    }
}

fn recovery_pending(row: &StartupProgress) -> bool {
    serde_json::from_slice::<Value>(&row.body()).expect("read startup progress")
        ["restart_recovery_pending"]
        .as_bool()
        .expect("recovery readiness flag")
}

#[tokio::test]
async fn no_worker_memory_recovers_again_under_a_fresh_lease() {
    let db = database().await;
    let mut process = Process::prepare(&db).await;
    let lifetime = process.acquire(None).await;
    process.rebind();
    let closed = (false, false, false);
    let open = (true, true, true);
    assert_eq!(process.admissions().await, closed);

    let result = process.driver.run_without_worker(&process.row).await;
    assert!(result.failed.is_empty(), "{result:?}");
    assert_eq!(process.status(ORPHAN).await, "interrupted");
    assert_eq!(process.admissions().await, open);
    assert!(!recovery_pending(&process.row));

    lifetime.lose();
    process
        .driver
        .after_lifetime(&Ok(SupervisorExit::LeaseLost), &process.row);
    process.pool.revoke_fence();
    let next = process.acquire(Some(lifetime)).await;
    process.rebind();
    assert_eq!(process.admissions().await, closed);
    assert!(recovery_pending(&process.row));

    alter(&db, "ALTER TABLE memories RENAME TO hidden_memories").await;
    let result = process.driver.run_without_worker(&process.row).await;
    assert_eq!(result.failed, [RecoverySlot::MemoryProjectionRepair]);
    assert_eq!(process.admissions().await, closed);
    assert!(recovery_pending(&process.row));

    alter(&db, "ALTER TABLE hidden_memories RENAME TO memories").await;
    next.lose();
    process
        .driver
        .after_lifetime(&Ok(SupervisorExit::LeaseLost), &process.row);
    process.pool.revoke_fence();
    let _last = process.acquire(Some(next)).await;
    process.rebind();
    assert_eq!(process.admissions().await, closed);
    let result = process.driver.run_without_worker(&process.row).await;
    assert!(result.failed.is_empty(), "{result:?}");
    assert_eq!(process.admissions().await, open);
    assert!(!recovery_pending(&process.row));
}

struct RetryMemoryDrain {
    calls: AtomicUsize,
    inner: OrderProbe,
}

impl NativeRecoveryStep for RetryMemoryDrain {
    fn run<'a>(
        &'a self,
        ctx: &'a FamilyContext,
        input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Box::pin(async {
                Err(HookError::Ordinary {
                    message: "the first hook drain failed".into(),
                })
            });
        }
        self.inner.run(ctx, input)
    }
}

async fn memory_retry_process(db: &RunDatabase) -> Process {
    Process::prepare_with_recovery(db, RECOVERY_ORDER, |registry| {
        use RecoverySlot::{HookBarrierClassification, HookInboxDrain};
        let calls = Arc::new(Mutex::new(Vec::new()));
        let drain = RetryMemoryDrain {
            calls: AtomicUsize::new(0),
            inner: OrderProbe {
                slot: HookInboxDrain,
                calls: Arc::clone(&calls),
            },
        };
        registry
            .register(
                "fixture-barrier",
                HookInboxDrain,
                StepTiming::EveryStart,
                Arc::new(drain),
            )
            .expect("register the retrying drain");
        let classification =
            probe_registration("fixture-barrier", HookBarrierClassification, &calls);
        registry
            .register(
                classification.family,
                classification.slot,
                classification.timing,
                classification.step,
            )
            .expect("register classification");
    })
    .await
}

async fn memory_retry_round(process: &Process, generation: u64) -> NoWorkerRecoveryOutcome {
    let epoch = process.lease.write_fence().expect("held lease").epoch();
    process
        .driver
        .run_native_round(&process.row, generation, Some(epoch), || true)
        .await
        .expect("run the recovery round")
        .expect("finish the recovery round")
}

async fn publish_dream_config(process: &Process, epoch: ConfigEpoch) {
    let changed = process
        .context
        .config_publisher()
        .reload(|| async { Ok::<_, std::convert::Infallible>(epoch) })
        .await
        .expect("publish fixture settings");
    assert!(changed, "the fixture must change the active revision");
}

async fn dream_run_rows(process: &Process) -> Vec<Value> {
    process
        .pool
        .get()
        .await
        .expect("open a reader")
        .query(
            "SELECT to_jsonb(run) FROM memory_dream_runs AS run ORDER BY id",
            &[],
        )
        .await
        .expect("read the private dream run table")
        .into_iter()
        .map(|row| row.get(0))
        .collect()
}

#[tokio::test]
async fn unavailable_dream_config_degrades_memory_without_blocking_recovery() {
    use RecoverySlot::MemoryDreamReconcile;

    let db = database().await;
    let process = Process::start(&db).await;
    let original = dream_run_rows(&process).await;
    assert_eq!(process.status(ORPHAN).await, "running");
    publish_dream_config(&process, ConfigEpoch::unpublished()).await;

    let outcome = memory_retry_round(&process, 1).await;

    assert!(outcome.failed().contains(&MemoryDreamReconcile));
    assert!(process.context.degraded().contains("memory"));
    assert!(!process.claims_dreams(), "Dream admission must stay closed");
    assert_eq!(dream_run_rows(&process).await, original);
    assert!(
        !recovery_pending(&process.row),
        "general recovery must become ready"
    );
}

/// A start with a worker degrades memory the same way and becomes ready, as Python's does.
#[tokio::test]
async fn unavailable_dream_config_does_not_block_a_start_with_a_worker() {
    use crate::lifecycle::worker_handshake::RunnerMode;
    use RecoverySlot::{
        HookBarrierClassification, HookInboxDrain, MemoryDreamReconcile, MemoryProjectionRepair,
        RecoveryReady,
    };
    const WORKER_ORDER: &[SlotSpec] = &[
        native_slot(MemoryDreamReconcile, SlotOwner::R3),
        native_slot(MemoryProjectionRepair, SlotOwner::Reserved("R2")),
        native_slot(HookInboxDrain, SlotOwner::R3),
        native_slot(HookBarrierClassification, SlotOwner::R3),
        SlotSpec {
            python_op: Some("recovery.restart_recovery_ready"),
            ..native_slot(RecoveryReady, SlotOwner::R3)
        },
    ];
    let db = database().await;
    let mut process = Process::prepare_with_recovery(&db, WORKER_ORDER, |registry| {
        let calls = Arc::new(Mutex::new(Vec::new()));
        for slot in [HookInboxDrain, HookBarrierClassification] {
            let probe = probe_registration("fixture-barrier", slot, &calls);
            registry
                .register(probe.family, probe.slot, probe.timing, probe.step)
                .expect("register the hook step");
        }
    })
    .await;
    // Dropping the lifetime would publish the lease as lost.
    let _lifetime = process.acquire(None).await;
    process.rebind();
    // This order runs with no periodic registry, which a Rust-mode readiness slot refuses.
    process
        .driver
        .monitor_readiness
        .set_runner_mode(RunnerMode::Python);
    let original = dream_run_rows(&process).await;
    publish_dream_config(&process, ConfigEpoch::unpublished()).await;

    let round = process.driver.begin_round(&process.row);
    process.driver.note_spawned();
    let mut session = WorkerSession::new(round.n).expect("a nonzero fixture generation");
    let ready = serde_json::json!({
        "protocol_version": 1,
        "generation": round.n,
        "operation_id": format!("{}:1", round.n),
        "result": true,
    });
    let mut channel = ScriptedChannel::replying([Ok(ready.to_string().into_bytes())]);
    let order = process
        .driver
        .run_order(&mut channel, &mut session, round, 0, &process.row)
        .await
        .expect("the order runs to readiness");

    assert_eq!(order.failed, [], "the failed Dream step must not block");
    assert!(!recovery_pending(&process.row), "the start must be ready");
    assert!(process.context.degraded().contains("memory"));
    assert!(!process.claims_dreams(), "Dream admission must stay closed");
    assert_eq!(dream_run_rows(&process).await, original);
}

#[tokio::test]
async fn dream_reconcile_retries_after_config_is_published_on_the_same_lease() {
    use RecoverySlot::MemoryDreamReconcile;

    let db = database().await;
    let process = Process::start(&db).await;
    let usable = process.context.config_epoch();
    assert!(usable.revision > 0);
    publish_dream_config(&process, ConfigEpoch::unpublished()).await;

    let first = memory_retry_round(&process, 1).await;
    assert!(first.failed().contains(&MemoryDreamReconcile));
    assert!(!process.claims_dreams());
    assert!(
        first.retryable(),
        "the supervisor must schedule another round"
    );

    process.context.degraded().mark("memory");
    publish_dream_config(&process, usable).await;
    let retry = memory_retry_round(&process, 2).await;

    assert_eq!(retry.lease_epoch(), first.lease_epoch());
    assert_eq!(retry.generation(), first.generation());
    assert!(retry.succeeded().contains(&MemoryDreamReconcile));
    assert!(retry.failed().is_empty());
    assert!(!retry.retryable());
    assert!(!recovery_pending(&process.row));
    assert!(process.context.degraded().contains("memory"));
    process.context.degraded().clear("memory");
    assert!(!process.context.degraded().contains("memory"));
    assert!(process.claims_dreams());
    assert_eq!(process.status(ORPHAN).await, "interrupted");
}

#[tokio::test]
async fn barrier_retry_preserves_dream_admission_on_the_same_lease() {
    use RecoverySlot::{HookInboxDrain, MemoryDreamReconcile};

    let db = database().await;
    let mut process = memory_retry_process(&db).await;
    let lease = process.acquire(None).await;
    process.rebind();

    let first = memory_retry_round(&process, 1).await;
    assert!(first.retryable());
    assert_eq!(first.failed(), [HookInboxDrain]);
    assert!(first.succeeded().contains(&MemoryDreamReconcile));
    assert_eq!(process.status(ORPHAN).await, "interrupted");
    let live = process.admit().await;

    let retry = memory_retry_round(&process, 2).await;
    assert_eq!(retry.lease_epoch(), first.lease_epoch());
    assert!(retry.failed().is_empty());
    assert!(!retry.succeeded().contains(&MemoryDreamReconcile));
    assert!(process.claims_dreams());
    assert_eq!(process.status(live).await, "running");

    lease.lose();
    process
        .driver
        .after_lifetime(&Ok(SupervisorExit::LeaseLost), &process.row);
    process.pool.revoke_fence();
    let _regained = process.acquire(Some(lease)).await;
    process.rebind();
    assert!(!process.claims_dreams());

    let fresh = memory_retry_round(&process, 3).await;
    assert_ne!(fresh.lease_epoch(), retry.lease_epoch());
    assert!(fresh.succeeded().contains(&MemoryDreamReconcile));
    assert!(process.claims_dreams());
    assert_eq!(process.status(live).await, "interrupted");
}

#[tokio::test]
async fn barrier_retry_reruns_dream_reconciliation_after_its_failure() {
    use RecoverySlot::MemoryDreamReconcile;

    let db = database().await;
    let mut process = memory_retry_process(&db).await;
    let _lease = process.acquire(None).await;
    process.rebind();
    alter(
        &db,
        "ALTER TABLE memory_dream_runs RENAME TO hidden_dream_runs",
    )
    .await;

    let first = memory_retry_round(&process, 1).await;
    assert!(first.retryable());
    assert!(first.failed().contains(&MemoryDreamReconcile));
    assert!(!process.claims_dreams());
    alter(
        &db,
        "ALTER TABLE hidden_dream_runs RENAME TO memory_dream_runs",
    )
    .await;

    let retry = memory_retry_round(&process, 2).await;
    assert_eq!(retry.lease_epoch(), first.lease_epoch());
    assert!(retry.failed().is_empty());
    assert!(retry.succeeded().contains(&MemoryDreamReconcile));
    assert!(process.claims_dreams());
    assert_eq!(process.status(ORPHAN).await, "interrupted");
}

#[tokio::test]
async fn no_worker_bound_cron_failure_omits_the_underlying_error() {
    use super::super::tests::capturing;
    use crate::cron_runtime::{CronBinding, CronLease, CronRuntime, CronSettings};
    use crate::lifecycle::worker_handshake::RunnerMode;
    use crate::periodic::AdmissionDeps;
    use RecoverySlot::{
        AgentRunReconciliation, CronScheduler, HookBarrierClassification, HookInboxDrain,
    };
    use gobby_cron::family::CRON;
    use gobby_cron::scheduler::{RECONCILIATION_PENDING, SchedulerConfig};

    let db = database().await;
    let mut process = Process::prepare(&db).await;
    let _lease = process.acquire(None).await;
    process.rebind();
    let fence = process.lease.write_fence().expect("held lease");
    let entries = vec![ActivationEntry {
        family: &CRON,
        backend: RouteBackend::Native,
    }];
    let rows = [OwnerRow {
        keys: CRON_OWNER_KEYS,
        family: RouteFamily::<()>::name(&CRON),
        cut: |_| true,
    }];
    let owners = OwnerSnapshot::resolve(&rows, &entries, &process.context)
        .expect("select the native cron owner");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let native = [
        HookInboxDrain,
        HookBarrierClassification,
        AgentRunReconciliation,
    ]
    .into_iter()
    .map(|slot| probe_registration("fixture-prerequisite", slot, &calls))
    .collect();
    let driver = RecoveryDriver::new(
        RECOVERY_ORDER,
        native,
        entries,
        process.context.clone(),
        RecoveryProgress::new(),
        RunMode::Standalone,
        0,
    );
    driver.install_owners(Arc::new(owners));
    let binding = Arc::new(CronBinding::new(
        Arc::clone(&process.pool),
        || {
            Ok(CronSettings {
                scheduler: SchedulerConfig::default(),
                running_timeout: Duration::from_secs(60),
                shell_pipe_drain_grace: Duration::ZERO,
                check_interval_seconds: 1,
                cleanup_after_days: 7,
            })
        },
        |_, _, _, _| async { None },
        |_| async {},
    ));
    let runtime = CronRuntime::prepare(
        RunnerMode::Rust,
        AdmissionDeps { hub: true },
        true,
        RouteBackend::Native,
        Uuid::new_v4(),
        Uuid::new_v4(),
    )
    .expect("prepare native cron");
    let cron = CronLease::new(binding, runtime, false, &fence).expect("bind cron to the lease");
    cron.stop(Duration::from_secs(1)).await;
    let source = cron
        .recover()
        .await
        .expect_err("the stopped lease refuses cron recovery");
    assert_eq!(source.to_string(), RECONCILIATION_PENDING);
    driver.set_cron_lease(Some(cron));

    let (outcome, warnings) =
        capturing(driver.run_native_round(&process.row, 1, Some(fence.epoch()), || true)).await;
    let outcome = outcome.expect("run recovery").expect("finish recovery");
    assert!(outcome.succeeded().contains(&AgentRunReconciliation));
    assert_eq!(outcome.failed(), [CronScheduler]);
    assert!(
        warnings
            .iter()
            .any(|line| line.contains(CronScheduler.name()))
    );
    assert!(
        warnings
            .iter()
            .all(|line| !line.contains(RECONCILIATION_PENDING))
    );
}

struct CompletionProbe(AtomicUsize);

impl RouteFamily<FrontDoorState> for CompletionProbe {
    fn name(&self) -> &'static str {
        "recovery-probe"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn recovery_complete<'a>(&'a self, _: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }
}

#[derive(Default)]
struct ParkedStep {
    calls: AtomicUsize,
    entered: [Notify; 2],
    release: [Notify; 2],
}

impl NativeRecoveryStep for ParkedStep {
    fn run<'a>(
        &'a self,
        _: &'a FamilyContext,
        _: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            self.entered[call].notify_one();
            self.release[call].notified().await;
            Ok(StepOutput::Done)
        })
    }
}

#[tokio::test]
async fn no_worker_stale_completion_cannot_affect_the_regained_lease() {
    const SLOT: RecoverySlot = RecoverySlot::MemoryProjectionRepair;
    const PROBE_ORDER: &[SlotSpec] = &[native_slot(SLOT, SlotOwner::Reserved("R2"))];

    let db = database().await;
    let mut process = Process::prepare(&db).await;
    let progress = process
        .context
        .extension::<RecoveryProgress>()
        .expect("progress");
    let step = Arc::new(ParkedStep::default());
    let callback = Box::leak(Box::new(CompletionProbe(AtomicUsize::new(0))));
    let driver = Arc::new(RecoveryDriver::new(
        PROBE_ORDER,
        vec![Registration {
            family: callback.name(),
            slot: SLOT,
            timing: StepTiming::OncePerProcess,
            step: step.clone(),
        }],
        vec![ActivationEntry {
            family: callback,
            backend: RouteBackend::Native,
        }],
        process.context.clone(),
        (*progress).clone(),
        RunMode::Standalone,
        0,
    ));
    driver.install_epoch_retirement(&mut process.lease);
    let lifetime = process.acquire(None).await;
    process.rebind();
    let first_epoch = process.lease.write_fence().expect("held lease").epoch();
    let mut old =
        std::pin::pin!(driver.run_native_round(&process.row, 1, Some(first_epoch), || true));
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            _ = &mut old => panic!("the first no-worker pass never reached the registered step"),
            _ = step.entered[0].notified() => {}
        }
    })
    .await
    .expect("the first pass reaches the step");
    let old_round = progress.current().spawn;
    lifetime.lose();
    driver.after_lifetime(&Ok(SupervisorExit::LeaseLost), &process.row);
    process.pool.revoke_fence();
    let _next = process
        .lease
        .begin_lifetime(Some(lifetime))
        .await
        .expect("begin the next lifetime")
        .expect("the next lease is available");
    assert_eq!(process.context.lease_state(), Some(LeaseState::Active));
    process.rebind();

    let fresh_epoch = process.lease.write_fence().expect("regained lease").epoch();
    assert_ne!(fresh_epoch, first_epoch);
    let mut fresh =
        std::pin::pin!(driver.run_native_round(&process.row, 2, Some(fresh_epoch), || true));
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::select! {
            _ = &mut fresh => panic!("the regained lease never reached the registered step"),
            _ = step.entered[1].notified() => {}
        }
    })
    .await
    .expect("the fresh pass reaches the step");
    let before = progress.current();
    assert_ne!(old_round, before.spawn);
    assert!(recovery_pending(&process.row));
    step.release[0].notify_one();
    assert!(old.await.expect("stale round exits cleanly").is_none());
    assert_eq!(progress.current(), before);
    assert!(recovery_pending(&process.row));
    assert_eq!(callback.0.load(Ordering::SeqCst), 0);

    step.release[1].notify_one();
    let outcome = fresh
        .await
        .expect("fresh round executes")
        .expect("fresh round finishes");
    assert_eq!(outcome.generation(), before.spawn);
    assert_eq!(outcome.lease_epoch(), Some(fresh_epoch));
    assert!(outcome.failed().is_empty());
    assert!(progress.current().succeeded.contains(&SLOT));
    assert!(!recovery_pending(&process.row));
    assert_eq!(callback.0.load(Ordering::SeqCst), 1);
}

struct OrderProbe {
    slot: RecoverySlot,
    calls: Arc<Mutex<Vec<RecoverySlot>>>,
}

fn probe_registration(
    family: &'static str,
    slot: RecoverySlot,
    calls: &Arc<Mutex<Vec<RecoverySlot>>>,
) -> Registration {
    Registration {
        family,
        slot,
        timing: StepTiming::EveryStart,
        step: Arc::new(OrderProbe {
            slot,
            calls: Arc::clone(calls),
        }),
    }
}

impl NativeRecoveryStep for OrderProbe {
    fn run<'a>(
        &'a self,
        _: &'a FamilyContext,
        input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async move {
            use RecoverySlot::*;
            self.calls.lock().expect("step calls").push(self.slot);
            let output = match self.slot {
                HookInboxDrain => StepOutput::Drain(DrainFields {
                    replayed: 3,
                    timed_out: false,
                    unresolved_run_ids: Vec::new(),
                    unresolved_session_ids: Vec::new(),
                    residue_hook_count: 3,
                    live_hook_count: 0,
                    receipt_count: 0,
                }),
                HookBarrierClassification => {
                    assert_eq!(input.drain.expect("carried drain").replayed, 3);
                    StepOutput::Outcome(BarrierOutcome {
                        settled: true,
                        session_recovery_safe: true,
                        excluded_session_ids: Vec::new(),
                        queued_run_ids: Vec::new(),
                        queued_session_ids: Vec::new(),
                    })
                }
                WakeReplayOpen => {
                    assert_eq!(input.barrier_complete, Some(true));
                    StepOutput::Done
                }
                CronScheduler => panic!("cron ran without both prerequisites"),
                _ => StepOutput::Done,
            };
            Ok(output)
        })
    }
}

#[tokio::test]
async fn no_worker_standalone_visits_only_applicable_native_steps() {
    assert_eq!(check_no_worker_order(RunMode::Standalone).await, 1);
}

#[tokio::test]
async fn no_worker_node_visits_only_applicable_native_steps() {
    assert_eq!(check_no_worker_order(RunMode::Node).await, 1);
}

async fn check_no_worker_order(mode: RunMode) -> usize {
    use RecoverySlot::*;

    let db = database().await;
    let process = Process::start(&db).await;
    let progress = process
        .context
        .extension::<RecoveryProgress>()
        .expect("progress");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let callback = Box::leak(Box::new(CompletionProbe(AtomicUsize::new(0))));
    let entries = vec![ActivationEntry {
        family: callback,
        backend: RouteBackend::Native,
    }];
    let native = [
        PendingInteractionExpire,
        MemoryDreamReconcile,
        CommunicationsStart,
        HookInboxDrain,
        HookBarrierClassification,
        WakeReplayOpen,
        NodeMachineLocalLifecycle,
        CronScheduler,
        MemoryProjectionRepair,
    ]
    .into_iter()
    .map(|slot| probe_registration(callback.name(), slot, &calls))
    .collect();
    let selected = [OwnerRow {
        keys: CRON_OWNER_KEYS,
        family: callback.name(),
        cut: |_| true,
    }];
    let owners = OwnerSnapshot::resolve(&selected, &entries, &process.context)
        .expect("choose the native cron owner");
    let driver = RecoveryDriver::new(
        RECOVERY_ORDER,
        native,
        entries,
        process.context.clone(),
        (*progress).clone(),
        mode,
        0,
    );
    driver.install_owners(Arc::new(owners));
    let result = driver.run_without_worker(&process.row).await;
    let expected = [
        (PendingInteractionExpire, true, "registered pre-spawn step"),
        (FeedbackOrphanMark, false, "worker RPC"),
        (MemoryDreamReconcile, true, "registered memory step"),
        (WorktreeDeleteRecovery, false, "worker RPC"),
        (
            CommunicationsStart,
            mode != RunMode::Node,
            "registered hub step",
        ),
        (HookInboxDrain, true, "registered drain"),
        (
            HookBarrierClassification,
            true,
            "registered classification with the drain",
        ),
        (RestartSessionReconciliation, false, "worker RPC"),
        (DeadHandoffResume, false, "worker RPC"),
        (
            WakeReplayOpen,
            true,
            "registered wake step with completed hook barrier",
        ),
        (AgentRunReconciliation, false, "worker RPC"),
        (SandboxReaping, false, "worker RPC"),
        (CompletionSubscriberRecovery, false, "worker RPC"),
        (CoreServices, false, "no native recovery work"),
        (
            NodeMachineLocalLifecycle,
            mode == RunMode::Node,
            "registered node step",
        ),
        (AgentLifecycleMonitor, false, "worker RPC"),
        (
            CronScheduler,
            false,
            "requires successful agent reconciliation",
        ),
        (PipelineRecovery, false, "worker RPC"),
        (SystemAutomationStart, false, "no native recovery work"),
        (MemoryProjectionRepair, true, "registered memory step"),
        (RecoveryReady, false, "worker readiness RPC"),
    ];
    assert_eq!(RECOVERY_ORDER.len(), expected.len());
    let reached = progress.current();
    let mut mismatches = Vec::new();
    for (spec, (slot, ran, reason)) in RECOVERY_ORDER.iter().zip(expected) {
        assert_eq!(spec.slot, slot);
        if reached.succeeded.contains(&slot) != ran {
            mismatches.push((slot, ran, reason));
        }
    }
    assert!(
        mismatches.is_empty(),
        "{mode:?} dispositions: {mismatches:?}"
    );
    let ran: Vec<_> = expected
        .into_iter()
        .filter_map(|(slot, ran, _)| ran.then_some(slot))
        .collect();
    assert_eq!(*calls.lock().expect("step calls"), ran);
    assert!(result.failed.is_empty(), "{result:?}");
    assert!(reached.complete);
    assert!(!recovery_pending(&process.row));
    callback.0.load(Ordering::SeqCst)
}

#[tokio::test]
async fn no_worker_missing_selected_drain_withholds_barrier_dependents() {
    use RecoverySlot::*;

    let db = database().await;
    let process = Process::start(&db).await;
    let progress = process
        .context
        .extension::<RecoveryProgress>()
        .expect("progress");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let callback = Box::leak(Box::new(CompletionProbe(AtomicUsize::new(0))));
    let entries = vec![ActivationEntry {
        family: callback,
        backend: RouteBackend::Native,
    }];
    let selected = [
        OwnerRow {
            keys: &[
                OwnerKey::Recovery(HookInboxDrain),
                OwnerKey::Recovery(HookBarrierClassification),
            ],
            family: callback.name(),
            cut: |_| true,
        },
        OwnerRow {
            keys: CRON_OWNER_KEYS,
            family: callback.name(),
            cut: |_| true,
        },
    ];
    let owners = OwnerSnapshot::resolve(&selected, &entries, &process.context)
        .expect("choose the native barrier and cron owners");
    let driver = RecoveryDriver::new(
        RECOVERY_ORDER,
        [
            HookBarrierClassification,
            WakeReplayOpen,
            AgentRunReconciliation,
            CronScheduler,
        ]
        .into_iter()
        .map(|slot| probe_registration(callback.name(), slot, &calls))
        .collect(),
        entries,
        process.context.clone(),
        (*progress).clone(),
        RunMode::Standalone,
        0,
    );
    driver.install_owners(Arc::new(owners));
    let result = driver.run_without_worker(&process.row).await;

    assert_eq!(
        (
            result.failed,
            progress.current().succeeded,
            calls.lock().expect("step calls").clone(),
            recovery_pending(&process.row),
            callback.0.load(Ordering::SeqCst),
        ),
        (
            vec![HookInboxDrain],
            vec![AgentRunReconciliation],
            vec![AgentRunReconciliation],
            true,
            0,
        ),
        "a missing drain fails, leaves readiness pending and withholds callbacks and dependents",
    );
}
