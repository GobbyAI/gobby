use std::time::Duration;

use tokio::sync::mpsc;

use super::*;
use crate::lifecycle::worker_handshake::RunnerMode;
use crate::periodic::{
    AdmissionDeps, Cadence, NativeFuture, NativeOutcome, NativeStep, NativeStop,
    Registry as PeriodicRegistry, SegmentSpec, start, steps,
};

const NOT_ADMITTABLE: &str = "periodic_monitor_not_admittable";
const RECORDS: [&str; 2] = [MONITOR, PIPELINE];
const ORDER: [RecoverySlot; 8] = [
    RecoverySlot::HookInboxDrain,
    RecoverySlot::HookBarrierClassification,
    RecoverySlot::DeadHandoffResume,
    RecoverySlot::WakeReplayOpen,
    RecoverySlot::CompletionSubscriberRecovery,
    RecoverySlot::AgentLifecycleMonitor,
    RecoverySlot::PipelineRecovery,
    RecoverySlot::RecoveryReady,
];

struct ReadyPeer {
    inner: Observed,
    ready: bool,
}

impl WorkerChannel for ReadyPeer {
    async fn exchange(
        &mut self,
        request: &[u8],
        reply_limit: usize,
    ) -> Result<Vec<u8>, ChannelError> {
        let reply = self.inner.exchange(request, reply_limit).await?;
        let request: Value = serde_json::from_slice(request).unwrap();
        if request["body"]["op"] != READY {
            return Ok(reply);
        }
        self.ready = request["body"]["params"]["failed_steps"] == json!([]);
        let mut reply: Value = serde_json::from_slice(&reply).unwrap();
        reply["result"] = json!(self.ready);
        Ok(serde_json::to_vec(&reply).unwrap())
    }
}

async fn attempt(
    mode: RunMode,
    built: bool,
    omitted: Option<RecoverySlot>,
) -> (Fixture, ReadyPeer, FakeRow) {
    let groups = if built { steps::groups() } else { Vec::new() };
    let registry = Arc::new(PeriodicRegistry::new(groups));
    attempt_with_registry(mode, registry, omitted).await
}

async fn attempt_with_registry(
    mode: RunMode,
    registry: Arc<PeriodicRegistry>,
    omitted: Option<RecoverySlot>,
) -> (Fixture, ReadyPeer, FakeRow) {
    let slots: Vec<_> = ORDER
        .into_iter()
        .filter(|slot| Some(*slot) != omitted)
        .collect();
    let order = order_of(&slots);
    let fixture = Fixture::new(order, &[], mode);
    fixture
        .driver
        .monitor_readiness
        .set_runner_mode(RunnerMode::Rust);
    fixture.driver.monitor_readiness.set_registry(&registry);
    let answers = order
        .iter()
        .filter(|entry| !(entry.hub_only && mode == RunMode::Node))
        .filter_map(|entry| entry.python_op)
        .map(|op| match op {
            DRAIN => drain_reply(),
            CLASSIFY => clean(),
            op if RECORDS.contains(&op) => Answer::Result(json!({"completed": [], "errors": []})),
            _ => Answer::Result(Value::Null),
        });
    let mut peer = ReadyPeer {
        inner: fixture.channel(answers),
        ready: false,
    };
    let row = FakeRow::default();
    let round = fixture.driver.begin_round(&row);
    fixture.driver.note_spawned();
    fixture
        .driver
        .run_order(
            &mut peer,
            &mut WorkerSession::new(GENERATION).unwrap(),
            round,
            PHASES_MS,
            &row,
        )
        .await
        .unwrap();
    (fixture, peer, row)
}

#[test]
fn an_unrecorded_registry_keeps_only_the_rust_runner_pending() {
    use crate::lifecycle::backend::{BackendConfig, BackendSupervisor};
    use crate::lifecycle::pid_file::{Role, claim_pid_file};

    for (runner, expected) in [
        (RunnerMode::Python, &[][..]),
        (RunnerMode::Rust, &[NOT_ADMITTABLE][..]),
    ] {
        let home = tempfile::tempdir().unwrap();
        let claim = claim_pid_file(&home.path().join("gobby.pid"), Role::Daemon)
            .unwrap()
            .unwrap();
        let config = BackendConfig::from_command_json(home.path(), Some(r#"["probe"]"#)).unwrap();
        let recovery = Arc::new(Fixture::compiled().driver);
        let _supervisor = BackendSupervisor::with_runner(None, claim, config, runner)
            .with_recovery(Arc::clone(&recovery));

        let failed =
            recovery
                .monitor_readiness
                .failed_steps(&[], Default::default(), RunMode::Standalone);
        assert_eq!(failed, expected, "{runner:?} with no recorded registry");
    }
}

#[tokio::test]
async fn order_end_requires_a_built_monitor_and_every_applicable_hold_slot() {
    for mode in [RunMode::Node, RunMode::Standalone] {
        let (fixture, peer, row) = attempt(mode, true, None).await;
        assert_eq!(failed_steps(&peer.inner), Some(json!([])));
        assert!(peer.ready);
        assert_eq!(row.count("ready"), 1);
        assert!(
            fixture
                .driver
                .succeeded()
                .contains(&RecoverySlot::RecoveryReady)
        );

        let (_, peer, row) = attempt(mode, false, None).await;
        assert_eq!(failed_steps(&peer.inner), Some(json!([NOT_ADMITTABLE])));
        assert!(!peer.ready);
        assert_eq!(row.count("ready"), 0);
    }
}

struct CountNative(mpsc::UnboundedSender<tokio::time::Instant>);

impl NativeStep for CountNative {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        self.0.send(tokio::time::Instant::now()).unwrap();
        Box::pin(async {
            NativeOutcome {
                ok: true,
                error: None,
            }
        })
    }
}

#[tokio::test(start_paused = true)]
async fn a_sealed_order_stays_pending_while_native_cadence_continues() {
    let interval = Duration::from_millis(50);
    let mut groups = steps::groups();
    let native = groups
        .iter_mut()
        .find(|spec| spec.is_native_only())
        .unwrap();
    native.group = "probe-cadence".to_owned();
    native.cadence = Cadence {
        first_run: Duration::ZERO,
        next: interval,
    };
    let SegmentSpec::Native { step, .. } = &native.segments[0] else {
        unreachable!("the native-only spec declares a native step");
    };
    let step = step.clone();
    let registry = Arc::new(PeriodicRegistry::new(groups));
    let (send, mut ticks) = mpsc::unbounded_channel();
    registry
        .bind_native(&step, Arc::new(CountNative(send)))
        .unwrap();
    let driver = start(
        RunnerMode::Rust,
        Arc::clone(&registry),
        AdmissionDeps { hub: true },
    )
    .unwrap();
    let (fixture, peer, row) =
        attempt_with_registry(RunMode::Hub, registry, Some(RecoverySlot::WakeReplayOpen)).await;
    let first = tokio::time::timeout(Duration::from_secs(1), ticks.recv())
        .await
        .unwrap()
        .unwrap();
    let second = tokio::time::timeout(Duration::from_secs(1), ticks.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second - first, interval);
    driver.drain().await;
    assert!(
        !fixture
            .driver
            .succeeded()
            .contains(&RecoverySlot::WakeReplayOpen)
    );
    assert_eq!(failed_steps(&peer.inner), Some(json!([NOT_ADMITTABLE])));
    assert!(!peer.ready);
    assert_eq!(row.count("ready"), 0);
    let frames = ops(&peer.inner);
    assert!(
        frames
            .iter()
            .all(|op| !matches!(op.as_str(), "periodic.schedule" | "periodic.start")),
        "the sealed generation must receive no schedule or start frame: {frames:?}"
    );
}

#[tokio::test]
async fn an_unsucceeded_monitor_or_hold_slot_keeps_both_flags_pending() {
    for slot in [
        RecoverySlot::AgentLifecycleMonitor,
        RecoverySlot::DeadHandoffResume,
        RecoverySlot::WakeReplayOpen,
        RecoverySlot::CompletionSubscriberRecovery,
        RecoverySlot::PipelineRecovery,
    ] {
        let (fixture, peer, row) = attempt(RunMode::Standalone, true, Some(slot)).await;
        assert!(!fixture.driver.succeeded().contains(&slot));
        assert_eq!(
            failed_steps(&peer.inner),
            Some(json!([NOT_ADMITTABLE])),
            "an unsucceeded {slot:?} must block readiness"
        );
        assert!(!peer.ready);
        assert_eq!(row.count("ready"), 0);
    }
}
