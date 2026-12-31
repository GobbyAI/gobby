use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::HookError;
use gobby_core::recovery_step::{
    NativeRecoveryStep, Reached, RecoveryProgress, RecoveryRegistry, RecoverySlot, StepInput,
    StepOutput, StepTiming,
};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use tokio::sync::{Notify, watch};
use tokio::task::yield_now;
use tokio::time::{Instant, advance, timeout};

use super::super::native_generation::RecoveryAdmission;
use super::{
    HUB, LeaseProbe, NATIVE_GROUP, NATIVE_STEP, idle_supervisor, native_group, wait_until,
};
use crate::lease::LeaseState;
use crate::lifecycle::backend::{BackendSupervisor, SupervisorExit};
use crate::lifecycle::recovery::driver::RecoveryDriver;
use crate::lifecycle::recovery::{SlotOwner, SlotSpec};
use crate::lifecycle::worker_handshake::RunnerMode;
use crate::periodic::{
    GroupOrigin, GroupSpec, NativeFuture, NativeOutcome, NativeStep, NativeStop, Registry,
    SegmentSpec,
};

const EPOCH: i64 = 42;
const GENERATION: u64 = 7;
const BOUND: Duration = Duration::from_secs(1);

struct Rig {
    supervisor: BackendSupervisor,
    progress: watch::Sender<Reached>,
    lease: watch::Sender<LeaseState>,
    probe: Arc<LeaseProbe>,
    _home: tempfile::TempDir,
}

impl Rig {
    fn new(mode: RunnerMode, groups: Vec<GroupSpec>) -> Self {
        let home = tempfile::tempdir().expect("temporary supervisor home");
        let probe = LeaseProbe::new(groups);
        let mut supervisor = idle_supervisor(home.path(), mode, &probe).without_child();
        supervisor.fence = Some(WriteFence::new("no-worker-periodic-fixture", EPOCH));
        Self {
            supervisor,
            progress: watch::channel(reached(GENERATION, &[], &[])).0,
            lease: watch::channel(LeaseState::Active).0,
            probe,
            _home: home,
        }
    }

    async fn start(&self) {
        self.supervisor
            .start_lease_work()
            .await
            .expect("periodic lease starts");
    }

    fn attach(
        &self,
        generation: u64,
        epoch: Option<i64>,
        succeeded: &[RecoverySlot],
        retryable: bool,
    ) -> bool {
        self.supervisor.try_attach_native_recovery(
            RecoveryAdmission {
                generation,
                lease_epoch: epoch,
                succeeded,
                retryable,
            },
            self.progress.subscribe(),
            self.lease.subscribe(),
        )
    }

    async fn end(&self) {
        self.supervisor
            .end_lease_work(Some(SupervisorExit::LeaseLost))
            .await;
    }
}

fn reached(generation: u64, succeeded: &[RecoverySlot], failed: &[RecoverySlot]) -> Reached {
    Reached {
        spawn: generation,
        last: None,
        failed: failed.to_vec(),
        succeeded: succeeded.to_vec(),
        complete: true,
    }
}

fn group(name: &str, slots: Vec<RecoverySlot>) -> GroupSpec {
    GroupSpec {
        group: name.to_owned(),
        origin: GroupOrigin::GenerationNative,
        slots,
        ..native_group()
    }
}

async fn advance_and_settle(duration: Duration) {
    advance(duration).await;
    // Let the command loop, admission task, and group consume their wakes before checking.
    for _ in 0..8 {
        yield_now().await;
    }
}

fn trace_refusal(rig: &Rig, epoch: i64) -> String {
    // Keep callsite interest correct when another test reaches the warning on a parallel thread.
    let _rebuild_all = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let file = tempfile::NamedTempFile::new().expect("isolated warning log");
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(
            file.reopen().expect("fixture log writer"),
        ))
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        assert!(!rig.attach(GENERATION, Some(epoch), &[], false));
    });
    std::fs::read_to_string(file.path()).expect("captured refusal")
}

#[tokio::test(start_paused = true)]
async fn native_attachment_warns_when_the_fence_epoch_does_not_match() {
    let rig = Rig::new(RunnerMode::Rust, vec![group(NATIVE_GROUP, vec![])]);
    rig.start().await;
    let log = trace_refusal(&rig, EPOCH - 1);
    advance_and_settle(2 * BOUND).await;
    assert_eq!(rig.probe.runs(), 0);
    rig.end().await;
    assert!(log.contains("no-worker native recovery attachment refused"));
    assert!(log.contains("reason=\"fence epoch does not match\""));
    assert!(log.contains(&format!("generation={GENERATION}")));
}

#[tokio::test(start_paused = true)]
async fn native_attachment_warns_when_the_periodic_driver_is_missing() {
    let rig = Rig::new(RunnerMode::Rust, vec![group(NATIVE_GROUP, vec![])]);
    let log = trace_refusal(&rig, EPOCH);
    advance_and_settle(2 * BOUND).await;
    assert_eq!(rig.probe.runs(), 0);
    assert!(log.contains("no-worker native recovery attachment refused"));
    assert!(log.contains("reason=\"periodic driver missing\""));
    assert!(log.contains(&format!("generation={GENERATION}")));
}

#[tokio::test(start_paused = true)]
async fn a_current_recovery_outcome_attaches_once() {
    let mut delayed = group(NATIVE_GROUP, vec![]);
    delayed.cadence.first_run = 2 * BOUND;
    let rig = Rig::new(RunnerMode::Rust, vec![delayed]);
    rig.start().await;
    assert!(
        rig.attach(GENERATION, Some(EPOCH), &[], false),
        "current fenced recovery must attach"
    );
    advance_and_settle(Duration::ZERO).await;
    assert_eq!(rig.probe.runs(), 0, "a first run waits for its due time");
    advance_and_settle(2 * BOUND).await;
    assert_eq!(
        rig.probe.runs(),
        1,
        "one due run is observed after settling"
    );
    assert!(
        !rig.attach(GENERATION, Some(EPOCH), &[], false),
        "replayed recovery outcome"
    );
    advance_and_settle(BOUND).await;
    assert_eq!(rig.probe.runs(), 1);
    assert!(rig.supervisor.exchange_watch().borrow().is_none());
    rig.end().await;
}

#[tokio::test(start_paused = true)]
async fn authority_needs_the_start_form_and_the_held_fence() {
    let mut worker = Rig::new(RunnerMode::Rust, vec![group(NATIVE_GROUP, vec![])]);
    worker.supervisor.spawns = true;
    worker.start().await;
    assert!(
        !worker.attach(GENERATION, Some(EPOCH), &[], false),
        "worker start form"
    );
    worker.end().await;

    let python = Rig::new(RunnerMode::Python, vec![group(NATIVE_GROUP, vec![])]);
    python.start().await;
    assert!(
        !python.attach(GENERATION, Some(EPOCH), &[], false),
        "Python runner"
    );

    let mut rig = Rig::new(RunnerMode::Rust, vec![group(NATIVE_GROUP, vec![])]);
    rig.start().await;
    assert!(
        !rig.attach(GENERATION, Some(EPOCH - 1), &[], false),
        "stale lease"
    );
    assert!(
        !rig.attach(GENERATION, None, &[], false),
        "outcome without a lease"
    );
    assert!(
        !rig.attach(GENERATION - 1, Some(EPOCH), &[], false),
        "stale generation"
    );
    rig.lease.send_replace(LeaseState::Lost);
    assert!(
        !rig.attach(GENERATION, Some(EPOCH), &[], false),
        "lost lease"
    );
    rig.lease.send_replace(LeaseState::Active);
    let fence = rig.supervisor.fence.take();
    assert!(
        !rig.attach(GENERATION, Some(EPOCH), &[], false),
        "absent write fence"
    );
    assert_eq!(rig.probe.runs(), 0);
    rig.supervisor.fence = fence;
    assert!(
        rig.attach(GENERATION, Some(EPOCH), &[], false),
        "current held fence"
    );
    assert!(wait_until(BOUND, || rig.probe.runs() == 1).await);
    rig.lease.send_replace(LeaseState::Lost);
    rig.end().await;

    // Keep the same generation number to isolate the lease epoch check.
    rig.supervisor.fence = Some(WriteFence::new("no-worker-periodic-fixture", EPOCH + 1));
    rig.lease.send_replace(LeaseState::Active);
    rig.start().await;
    assert!(
        !rig.attach(GENERATION, Some(EPOCH), &[], false),
        "the retired epoch cannot attach after reacquisition"
    );
    assert!(rig.attach(GENERATION, Some(EPOCH + 1), &[], false));
    assert!(wait_until(BOUND, || rig.probe.runs() == 2).await);
    rig.end().await;
}

#[derive(Clone, Copy, Debug)]
enum Revocation {
    Stop,
    LeaseLost,
    Superseded,
}

impl Revocation {
    fn apply(self, rig: &Rig) {
        match self {
            Self::Stop => rig.supervisor.stop.commit_signal(Instant::now()),
            Self::LeaseLost => {
                rig.lease.send_replace(LeaseState::Lost);
            }
            Self::Superseded => {
                let mut next = reached(GENERATION + 2, &[], &[]);
                next.complete = false;
                rig.progress.send_replace(next);
            }
        }
    }
}

#[derive(Default)]
struct RetirementProbe {
    runs: AtomicUsize,
    retiring: Arc<Notify>,
    release: Arc<Notify>,
}

impl NativeStep for RetirementProbe {
    fn run(&self, mut stop: NativeStop) -> NativeFuture {
        let first = self.runs.fetch_add(1, Ordering::SeqCst) == 0;
        let retiring = Arc::clone(&self.retiring);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            if first {
                stop.stopped().await;
                retiring.notify_one();
                release.notified().await;
            }
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: None,
            }
        })
    }
}

async fn check_retirement(revoke: Option<Revocation>) {
    let mut rig = Rig::new(RunnerMode::Rust, Vec::new());
    let registry = Arc::new(Registry::new(vec![group(NATIVE_GROUP, vec![])]));
    let probe = Arc::new(RetirementProbe::default());
    registry
        .bind_native(NATIVE_STEP, probe.clone())
        .expect("bound before start");
    let built = Arc::clone(&registry);
    rig.supervisor = rig
        .supervisor
        .with_periodic(move || Arc::clone(&built), HUB);
    rig.start().await;
    assert!(rig.attach(GENERATION, Some(EPOCH), &[], false));
    assert!(wait_until(BOUND, || probe.runs.load(Ordering::SeqCst) == 1).await);
    rig.progress.send_replace(reached(GENERATION + 1, &[], &[]));
    assert!(rig.attach(GENERATION + 1, Some(EPOCH), &[], false));
    timeout(BOUND, probe.retiring.notified())
        .await
        .expect("previous owner is retiring");
    assert!(wait_until(BOUND, || registry.generation() == Some(GENERATION + 1)).await);
    assert_eq!(probe.runs.load(Ordering::SeqCst), 1);
    if let Some(revoke) = revoke {
        revoke.apply(&rig);
    }
    probe.release.notify_one();
    if revoke.is_none() {
        assert!(wait_until(BOUND, || probe.runs.load(Ordering::SeqCst) == 2).await);
    } else {
        advance_and_settle(BOUND).await;
        assert_eq!(
            probe.runs.load(Ordering::SeqCst),
            1,
            "revoked during retirement: {revoke:?}"
        );
    }
    rig.end().await;
}

#[tokio::test(start_paused = true)]
async fn a_lost_lease_or_committed_stop_prevents_attach() {
    for revoke in [
        Revocation::Stop,
        Revocation::LeaseLost,
        Revocation::Superseded,
    ] {
        let rig = Rig::new(RunnerMode::Rust, vec![group(NATIVE_GROUP, vec![])]);
        rig.start().await;
        revoke.apply(&rig);
        assert!(
            !rig.attach(GENERATION, Some(EPOCH), &[], false),
            "revoked after publication: {revoke:?}"
        );
        advance_and_settle(BOUND).await;
        assert_eq!(rig.probe.runs(), 0);
        rig.end().await;

        let rig = Rig::new(RunnerMode::Rust, vec![group(NATIVE_GROUP, vec![])]);
        rig.start().await;
        assert!(rig.attach(GENERATION, Some(EPOCH), &[], false));
        revoke.apply(&rig);
        advance_and_settle(BOUND).await;
        assert_eq!(rig.probe.runs(), 0, "revoked before dequeue: {revoke:?}");
        rig.end().await;

        let mut delayed = group(NATIVE_GROUP, vec![]);
        delayed.cadence.first_run = 2 * BOUND;
        let rig = Rig::new(RunnerMode::Rust, vec![delayed]);
        rig.start().await;
        assert!(rig.attach(GENERATION, Some(EPOCH), &[], false));
        assert!(
            wait_until(BOUND, || rig
                .probe
                .statuses()
                .unwrap()
                .group(NATIVE_GROUP)
                .unwrap()
                .enabled)
            .await
        );
        revoke.apply(&rig);
        advance_and_settle(2 * BOUND).await;
        assert_eq!(
            rig.probe.runs(),
            0,
            "revoked before first execution: {revoke:?}"
        );
        rig.end().await;

        check_retirement(Some(revoke)).await;
    }
    check_retirement(None).await;
}

#[tokio::test(start_paused = true)]
async fn only_the_final_outcome_admits_eligible_groups() {
    use RecoverySlot::{AgentLifecycleMonitor, HookBarrierClassification, PipelineRecovery};

    let mut worker_row = group("worker-row", vec![AgentLifecycleMonitor]);
    worker_row.origin = GroupOrigin::WorkerRow;
    let rig = Rig::new(
        RunnerMode::Rust,
        vec![
            group("succeeded", vec![AgentLifecycleMonitor]),
            group("failed", vec![PipelineRecovery]),
            group("skipped", vec![HookBarrierClassification]),
            worker_row,
        ],
    );
    rig.start().await;
    rig.progress.send_replace(reached(
        GENERATION,
        &[AgentLifecycleMonitor],
        &[HookBarrierClassification],
    ));
    assert!(!rig.attach(GENERATION, Some(EPOCH), &[AgentLifecycleMonitor], true));
    advance_and_settle(BOUND).await;
    assert_eq!(rig.probe.runs(), 0);

    let final_generation = GENERATION + 1;
    rig.progress.send_replace(reached(
        final_generation,
        &[AgentLifecycleMonitor],
        &[PipelineRecovery],
    ));
    assert!(rig.attach(
        final_generation,
        Some(EPOCH),
        &[AgentLifecycleMonitor],
        false
    ));
    assert!(wait_until(BOUND, || rig.probe.runs() == 1).await);
    let statuses = rig.probe.statuses().expect("lease registry");
    assert!(statuses.group("succeeded").unwrap().enabled);
    for withheld in ["failed", "skipped", "worker-row"] {
        assert!(!statuses.group(withheld).unwrap().enabled, "{withheld}");
    }
    rig.end().await;
}

struct DreamReadiness {
    configured: AtomicBool,
    calls: AtomicUsize,
}

impl NativeRecoveryStep for DreamReadiness {
    fn run<'a>(
        &'a self,
        _: &'a FamilyContext,
        _: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if !self.configured.load(Ordering::SeqCst) {
                return Err(HookError::Ordinary {
                    message: "Dream fixture config unavailable".into(),
                });
            }
            Ok(StepOutput::Done)
        })
    }
}

#[tokio::test]
async fn periodic_work_runs_before_optional_dream_recovery_retries() -> anyhow::Result<()> {
    use crate::startup::gate::tests::hub::hub_case;
    use RecoverySlot::MemoryDreamReconcile;
    use gobby_core::bootstrap::RunMode;

    const ORDER: &[SlotSpec] = &[SlotSpec {
        slot: MemoryDreamReconcile,
        python_op: None,
        owner: SlotOwner::R3,
        census: &[],
        hub_only: false,
        node_only: false,
    }];

    hub_case(async |hub| {
        let mut lease = hub.lease()?;
        anyhow::ensure!(lease.try_acquire().await?, "fixture must hold the lease");
        let fence = lease.write_fence().expect("held lease fence");
        tokio::time::pause();

        for stop_before_retry in [false, true] {
            let mut rig = Rig::new(RunnerMode::Rust, vec![group("general", vec![])]);
            let step = Arc::new(DreamReadiness {
                configured: AtomicBool::new(false),
                calls: AtomicUsize::new(0),
            });
            let registry = RecoveryRegistry::default();
            registry
                .register(
                    "fixture-memory",
                    MemoryDreamReconcile,
                    StepTiming::EveryStart,
                    step.clone(),
                )
                .expect("register the fixture Dream recovery step");
            let progress = RecoveryProgress::new();
            rig.supervisor.fence = Some(fence.clone());
            rig.supervisor.loss = Some(lease.loss());
            rig.supervisor = rig.supervisor.with_recovery(Arc::new(RecoveryDriver::new(
                ORDER,
                registry.freeze(),
                Vec::new(),
                FamilyContext::unconfigured(),
                progress.clone(),
                RunMode::Standalone,
                0,
            )));
            rig.start().await;

            let (stop, stopped) = watch::channel(false);
            let observe = async {
                assert!(
                    wait_until(BOUND / 2, || rig.probe.runs() == 1).await,
                    "periodic work must run before the first Dream retry"
                );
                let first = progress.current();
                assert!(first.complete);
                assert_eq!(first.failed, [MemoryDreamReconcile]);
                assert!(!first.succeeded.contains(&MemoryDreamReconcile));
                assert_eq!(step.calls.load(Ordering::SeqCst), 1);
                if stop_before_retry {
                    stop.send_replace(true);
                }
                step.configured.store(true, Ordering::SeqCst);
                first.spawn
            };
            let (outcome, generation) = tokio::join!(
                timeout(2 * BOUND, rig.supervisor.recover_without_worker(stopped)),
                observe,
            );
            let outcome = outcome
                .expect("bounded recovery")
                .expect("ordinary failure");
            if stop_before_retry {
                assert!(outcome.is_none());
                assert_eq!(step.calls.load(Ordering::SeqCst), 1);
                assert_eq!(progress.current().failed, [MemoryDreamReconcile]);
            } else {
                let outcome = outcome.expect("Dream reconciled");
                assert_eq!(outcome.generation(), generation);
                assert!(outcome.succeeded().contains(&MemoryDreamReconcile));
                assert!(outcome.failed().is_empty());
                assert_eq!(step.calls.load(Ordering::SeqCst), 2);
            }
            assert_eq!(rig.probe.runs(), 1);
            rig.end().await;
        }
        tokio::time::resume();
        lease.release().await?;
        Ok(())
    })
    .await
}

#[tokio::test(start_paused = true)]
async fn the_no_worker_proof_is_bound_to_its_generation() {
    let mut rig = Rig::new(RunnerMode::Rust, Vec::new());
    let registry = Arc::new(Registry::new(vec![
        group(NATIVE_GROUP, vec![]),
        group("no-receipt", vec![]),
        GroupSpec {
            segments: vec![SegmentSpec::Native {
                step: "unbound-step".to_owned(),
                skip_rest_on_error: false,
                error_scope: "pass".to_owned(),
            }],
            ..group("missing-binding", vec![])
        },
    ]));
    let probe = Arc::new(RetirementProbe::default());
    registry
        .bind_native(NATIVE_STEP, probe.clone())
        .expect("bound before start");
    registry.set_ready(NATIVE_GROUP, |generation| generation == GENERATION);
    registry.set_ready("no-receipt", |generation| generation == GENERATION - 1);
    let built = Arc::clone(&registry);
    rig.supervisor = rig
        .supervisor
        .with_periodic(move || Arc::clone(&built), HUB);
    rig.start().await;
    assert!(!rig.attach(GENERATION, Some(EPOCH + 1), &[], false));
    assert!(!rig.attach(GENERATION + 1, Some(EPOCH), &[], false));
    assert!(rig.attach(GENERATION, Some(EPOCH), &[], false));
    assert!(wait_until(BOUND, || probe.runs.load(Ordering::SeqCst) == 1).await);
    assert_eq!(registry.generation(), Some(GENERATION));
    let statuses = registry.statuses();
    assert!(statuses.group(NATIVE_GROUP).unwrap().enabled);
    for withheld in ["no-receipt", "missing-binding"] {
        assert!(!statuses.group(withheld).unwrap().enabled, "{withheld}");
    }
    probe.release.notify_one();
    rig.end().await;
}
