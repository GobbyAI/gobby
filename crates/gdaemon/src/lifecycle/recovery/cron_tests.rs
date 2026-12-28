//! The `CronScheduler` slot through the recovery driver over the scripted worker channel: it
//! calls the cron startup reconcile op only after a complete barrier and a successful agent run
//! reconciliation, and otherwise withholds the slot with no frame, never in succeeded or failed,
//! with a withheld warning and `withheld:CronScheduler` on the cron groups' statuses. A
//! decodable reply succeeds the slot, a failed op fails it, and an undecodable reply fails it
//! with a crash-class call error that replaces the worker, whose replacement calls the op again.
//! A run the op held shows on the cron groups' statuses for that spawn only.
//!
//! Every script is derived from the compiled order: each slot's request is its Python op, and
//! the cron slot's request is the cron startup reconcile op.

use std::sync::Arc;
use std::time::Duration;

use gobby_core::bootstrap::RunMode;
use gobby_core::family::{FamilyContext, lifecycle::HookError};
use gobby_core::recovery_step::{
    BarrierOutcome, DrainFields, NativeRecoveryStep, Reached, RecoveryProgress, RecoveryRegistry,
    RecoverySlot, StepInput, StepOutput, StepTiming,
};
use gobby_core::route_family::BoxFut;
use gobby_core::startup_step::StepOutcome;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::carry::{CallClass, classify};
use super::driver::{OrderReport, RecoveryDriver, RecoveryRow};
use super::tests::capturing;
use super::{RECOVERY_ORDER, SlotSpec};
use crate::front_door::registry::{FAMILIES, activation_plan};
use crate::lifecycle::ownership::{OWNER_TABLE, OwnerKey, OwnerSnapshot};
use crate::lifecycle::test_channel::ScriptedChannel;
use crate::lifecycle::worker_handshake::{ChannelError, RunnerMode, WorkerSession};
use crate::lifecycle::worker_phases::{RecoveryFailure, WorkerStartError};
use crate::periodic::{
    self, AdmissionDeps, Attachment, PeriodicRequest, PortError, PortFuture, Registry, WorkerPort,
    steps,
};

const GENERATION: u64 = 7;
const BIND_MS: i64 = 1_000;
const PHASES_MS: i64 = 5_000;
const CRON: &str = "cron.startup_reconcile";
const DRAIN: &str = "recovery.hook_inbox_drain";
const CLASSIFY: &str = "recovery.hook_barrier_classification";
const AGENT_RUN: &str = "recovery.agent_run_reconciliation";
const MONITOR: &str = "recovery.agent_lifecycle_monitor";
const PIPELINE: &str = "recovery.pipeline_recovery";
const READY: &str = "recovery.restart_recovery_ready";
const SESSION: &str = "recovery.restart_session_reconciliation";
const DREAM: &str = "recovery.memory_dream_reconcile";
const WAKE: &str = "recovery.wake_replay_open";
const COMPLETION: &str = "recovery.completion_subscriber_recovery";
/// The reason a decodable-looking but unreadable cron reply fails its slot with.
const MALFORMED: &str = "cron_reconcile_malformed";
/// The status the cron groups carry when their slot did not succeed.
const WITHHELD_STATUS: &str = "withheld:CronScheduler";
/// The status line of the run `cron_output` holds: its id, reason and candidate ids.
const HELD_STATUS: &str = "run-held:probe:agent-a";
/// How long a test waits for the periodic driver's admission to reach `periodic.schedule`.
const ADMISSION_BOUND: Duration = Duration::from_secs(5);

type OrderResult = Result<OrderReport, WorkerStartError>;

/// What the scripted worker answers to one request.
enum Answer {
    Result(Value),
    OpFailed,
}

/// The request a slot of the compiled order sends: its Python op, and for the cron slot the
/// cron startup reconcile op.
fn request_of(entry: &SlotSpec) -> Option<&'static str> {
    if entry.slot == RecoverySlot::CronScheduler {
        return Some(CRON);
    }
    entry.python_op
}

/// The requests of an order in a hub mode over the compiled table, in order, without
/// `left_out`.
fn order_requests(left_out: &[&str]) -> Vec<&'static str> {
    RECOVERY_ORDER
        .iter()
        .filter(|entry| !entry.slot.pre_spawn() && !entry.node_only)
        .filter_map(request_of)
        .filter(|op| !left_out.contains(op))
        .collect()
}

/// The cron reply the worker's encoder sends for one linked, one held, two interrupted and one
/// requeued run.
fn cron_output() -> Value {
    json!({
        "_type": "CronReconcileOutput",
        "linked": 1,
        "held": [{"cron_run_id": "run-held", "reason": "probe", "candidates": ["agent-a"]}],
        "interrupted": 2,
        "requeued": 1,
    })
}

/// What the scripted worker answers to `op` unless a test says otherwise.
fn default_reply(op: &str) -> Answer {
    match op {
        DRAIN => Answer::Result(json!({
            "_type": "HookInboxBarrierResult",
            "replayed": 0,
            "timed_out": false,
            "unresolved_run_ids": [],
            "unresolved_session_ids": [],
            "residue_hook_count": 0,
            "live_hook_count": 0,
            "receipt_count": 0,
        })),
        CLASSIFY => classified(true, true),
        DREAM | SESSION => Answer::Result(json!([])),
        MONITOR | PIPELINE => Answer::Result(json!({"completed": [], "errors": []})),
        READY => Answer::Result(json!(true)),
        CRON => Answer::Result(cron_output()),
        WAKE => Answer::Result(Value::Null),
        _ => Answer::Result(json!(0)),
    }
}

fn classified(settled: bool, safe: bool) -> Answer {
    Answer::Result(json!({
        "settled": settled,
        "session_recovery_safe": safe,
        "excluded_session_ids": [],
        "queued_run_ids": [],
        "queued_session_ids": [],
    }))
}

/// One reply per request of `requests`, in order: the override that names the op, or else its
/// default reply.
fn replies(requests: &[&str], mut overrides: Vec<(&str, Answer)>) -> Vec<Answer> {
    requests
        .iter()
        .map(
            |op| match overrides.iter().position(|(named, _)| named == op) {
                Some(index) => overrides.remove(index).1,
                None => default_reply(op),
            },
        )
        .collect()
}

/// One reply envelope per answer, numbered by its position in the script.
fn script(answers: Vec<Answer>) -> ScriptedChannel {
    ScriptedChannel::replying(answers.into_iter().enumerate().map(|(index, answer)| {
        let operation_id = format!("{GENERATION}:{}", index + 1);
        let (key, payload) = match answer {
            Answer::Result(value) => ("result", value),
            Answer::OpFailed => ("error", json!({"code": "op_failed", "message": "probe"})),
        };
        Ok::<_, ChannelError>(
            json!({
                "protocol_version": 1,
                "generation": GENERATION,
                "operation_id": operation_id,
                (key): payload,
            })
            .to_string()
            .into_bytes(),
        )
    }))
}

/// Each request's op and params, in the order sent.
fn sent(channel: &ScriptedChannel) -> Vec<(String, Value)> {
    channel
        .requests
        .iter()
        .map(|request| {
            let value: Value = serde_json::from_slice(request).unwrap_or(Value::Null);
            let op = value["body"]["op"].as_str().unwrap_or_default().to_owned();
            (op, value["body"]["params"].clone())
        })
        .collect()
}

fn ops(channel: &ScriptedChannel) -> Vec<String> {
    sent(channel).into_iter().map(|(op, _)| op).collect()
}

fn cron_frames(channel: &ScriptedChannel) -> usize {
    ops(channel).iter().filter(|op| op.as_str() == CRON).count()
}

/// A startup row that records nothing.
struct QuietRow;

impl RecoveryRow for QuietRow {
    fn pending(&self) {}

    fn ready(&self) {}

    fn record(&self, _name: &'static str, _outcome: StepOutcome) {}
}

/// A driver over the compiled order in a hub mode.
struct Fixture {
    driver: RecoveryDriver,
    progress: RecoveryProgress,
}

impl Fixture {
    fn new() -> Self {
        Self::with_registry(RecoveryRegistry::default())
    }

    fn with_registry(registry: RecoveryRegistry) -> Self {
        let progress = RecoveryProgress::new();
        let driver = RecoveryDriver::new(
            RECOVERY_ORDER,
            registry.freeze(),
            Vec::new(),
            FamilyContext::unconfigured(),
            progress.clone(),
            RunMode::Standalone,
            BIND_MS,
        );
        Self { driver, progress }
    }

    /// Begins a round, counts its spawn and runs the order of the stored round over `answers`.
    /// Returns the order's result, the channel and every warning the order logged.
    async fn attempt(&self, answers: Vec<Answer>) -> (OrderResult, ScriptedChannel, Vec<String>) {
        let row = QuietRow;
        self.driver.begin_round(&row);
        self.driver.note_spawned();
        let mut channel = script(answers);
        let mut session = WorkerSession::new(GENERATION).expect("a nonzero generation");
        let round = self.driver.round();
        let (result, warnings) =
            capturing(
                self.driver
                    .run_order(&mut channel, &mut session, round, PHASES_MS, &row),
            )
            .await;
        (result, channel, warnings)
    }

    fn reached(&self) -> Reached {
        self.progress.current()
    }
}

/// Whether the order logged the warning a withheld cron slot logs, which the startup row's
/// operator reads.
fn warned_withheld(warnings: &[String]) -> bool {
    let marker = format!(
        "recovery step {} withheld",
        RecoverySlot::CronScheduler.name()
    );
    warnings.iter().any(|line| line.contains(&marker))
}

/// A worker port that reports each `periodic.schedule` and then closes, so admission records
/// its gates and starts no group.
struct ScheduleProbe(mpsc::UnboundedSender<u64>);

impl WorkerPort for ScheduleProbe {
    fn request(&self, request: PeriodicRequest) -> PortFuture {
        if let PeriodicRequest::Schedule { generation, .. } = request {
            let _ = self.0.send(generation);
        }
        Box::pin(async { Err(PortError::Closed) })
    }
}

/// One cron group's status fields that the cron slot decides.
#[derive(Debug, PartialEq, Eq)]
struct GroupSeen {
    group: String,
    withheld: Option<String>,
    held: Vec<String>,
}

/// The `withheld` and `held` status of each cron group once a generation with the driver's
/// succeeded slots and held runs is admitted by a Rust-mode periodic driver over the compiled
/// step table's cron groups.
async fn cron_group_statuses(driver: &RecoveryDriver) -> Vec<GroupSeen> {
    let groups: Vec<_> = steps::groups()
        .into_iter()
        .filter(|spec| spec.group.starts_with("cron-"))
        .collect();
    assert!(!groups.is_empty(), "the step table has the cron groups");
    let registry = Arc::new(Registry::new(groups));
    let handle = periodic::start(
        RunnerMode::Rust,
        Arc::clone(&registry),
        AdmissionDeps { hub: true },
    )
    .expect("a Rust-mode driver starts");
    let (scheduled, mut schedules) = mpsc::unbounded_channel();
    handle.attach(Attachment {
        generation: GENERATION,
        port: Arc::new(ScheduleProbe(scheduled)),
        succeeded: driver.succeeded(),
        owner_proof: None,
        held: driver.held(),
    });
    let generation = tokio::time::timeout(ADMISSION_BOUND, schedules.recv()).await;
    handle.drain().await;
    assert_eq!(
        generation,
        Ok(Some(GENERATION)),
        "admission reached periodic.schedule"
    );
    registry
        .statuses()
        .groups
        .into_iter()
        .map(|status| GroupSeen {
            group: status.group,
            withheld: status.withheld,
            held: status.held,
        })
        .collect()
}

// The positive control: a complete barrier and a succeeded agent run reconciliation.

#[tokio::test]
async fn a_complete_order_calls_the_cron_reconcile_op_once_with_no_params_and_succeeds() {
    let fx = Fixture::new();
    let requests = order_requests(&[]);
    let (result, channel, _) = fx.attempt(replies(&requests, Vec::new())).await;
    assert_eq!(
        ops(&channel),
        requests,
        "the order sends the cron op in its slot"
    );
    let cron_params: Vec<Value> = sent(&channel)
        .into_iter()
        .filter(|(op, _)| op == CRON)
        .map(|(_, params)| params)
        .collect();
    assert_eq!(
        cron_params,
        vec![json!({})],
        "one cron frame, with no barrier flag"
    );
    let reached = fx.reached();
    assert!(
        reached.succeeded.contains(&RecoverySlot::CronScheduler),
        "a decodable reply succeeds the cron slot: {reached:?}"
    );
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
    let statuses = cron_group_statuses(&fx.driver).await;
    assert!(
        statuses.iter().all(|status| status.withheld.is_none()),
        "no cron group is withheld once the slot succeeded: {statuses:?}"
    );
}

#[tokio::test]
async fn a_run_the_cron_reconcile_held_shows_on_every_cron_group_status() {
    let fx = Fixture::new();
    let requests = order_requests(&[]);
    let (result, _, _) = fx.attempt(replies(&requests, Vec::new())).await;
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
    let statuses = cron_group_statuses(&fx.driver).await;
    assert!(!statuses.is_empty(), "the cron groups have statuses");
    for status in &statuses {
        assert_eq!(
            status.held,
            [HELD_STATUS],
            "{}: the held run of the op's output",
            status.group
        );
    }
}

#[tokio::test]
async fn a_later_spawn_whose_cron_slot_is_withheld_shows_no_earlier_held_run() {
    let fx = Fixture::new();
    let complete = order_requests(&[]);
    let (result, _, _) = fx.attempt(replies(&complete, Vec::new())).await;
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
    assert!(
        cron_group_statuses(&fx.driver)
            .await
            .iter()
            .all(|status| status.held == [HELD_STATUS]),
        "the first spawn's hold is shown"
    );
    let requests = order_requests(&[CLASSIFY, WAKE, COMPLETION, CRON]);
    let (_, channel, _) = fx
        .attempt(replies(&requests, vec![(DRAIN, Answer::OpFailed)]))
        .await;
    assert_eq!(
        cron_frames(&channel),
        0,
        "the later spawn withholds the cron slot"
    );
    let statuses = cron_group_statuses(&fx.driver).await;
    assert!(!statuses.is_empty(), "the cron groups have statuses");
    assert!(
        statuses.iter().all(|status| status.held.is_empty()),
        "{statuses:?}"
    );
}

#[tokio::test]
async fn the_cron_op_runs_after_the_agent_run_reconciliation_and_the_monitor() {
    let fx = Fixture::new();
    let requests = order_requests(&[]);
    let (_, channel, _) = fx.attempt(replies(&requests, Vec::new())).await;
    let sent_ops = ops(&channel);
    let position = |op: &str| sent_ops.iter().position(|sent| sent == op);
    let cron = position(CRON);
    assert!(cron.is_some(), "the cron op was sent: {sent_ops:?}");
    assert!(position(AGENT_RUN) < cron, "{sent_ops:?}");
    assert!(position(MONITOR) < cron, "{sent_ops:?}");
}

// Withheld: an incomplete barrier, either cause, or a failed agent run reconciliation.

/// What one order showed about the cron slot, and what a complete order on a fresh driver
/// showed as the case's positive control.
#[derive(Debug, PartialEq, Eq)]
struct CronSlotSeen {
    cron_frames: usize,
    in_succeeded: bool,
    in_failed: bool,
    order_complete: bool,
    warned_withheld: bool,
    group_statuses: Vec<GroupSeen>,
    control_cron_frames: usize,
    control_succeeded: bool,
}

impl CronSlotSeen {
    /// A withheld slot: no frame, in neither set, every slot processed, the withheld warning
    /// logged and every cron group shown withheld; the control sends one frame and succeeds.
    fn withheld() -> Self {
        Self {
            cron_frames: 0,
            in_succeeded: false,
            in_failed: false,
            order_complete: true,
            warned_withheld: true,
            group_statuses: steps::groups()
                .into_iter()
                .filter(|spec| spec.group.starts_with("cron-"))
                .map(|spec| GroupSeen {
                    group: spec.group.to_owned(),
                    withheld: Some(WITHHELD_STATUS.to_owned()),
                    held: Vec::new(),
                })
                .collect(),
            control_cron_frames: 1,
            control_succeeded: true,
        }
    }
}

/// Runs one order over the compiled table without `left_out` and with `overrides`, then a
/// complete order on a fresh driver, and returns what both showed about the cron slot.
async fn cron_slot_seen(left_out: &[&str], overrides: Vec<(&str, Answer)>) -> CronSlotSeen {
    cron_slot_seen_and_sent(left_out, overrides).await.0
}

/// [`cron_slot_seen`], with each request's op and params from the first order.
async fn cron_slot_seen_and_sent(
    left_out: &[&str],
    overrides: Vec<(&str, Answer)>,
) -> (CronSlotSeen, Vec<(String, Value)>) {
    let fx = Fixture::new();
    let requests = order_requests(left_out);
    let (_, channel, warnings) = fx.attempt(replies(&requests, overrides)).await;
    let reached = fx.reached();
    let group_statuses = cron_group_statuses(&fx.driver).await;

    let control = Fixture::new();
    let complete = order_requests(&[]);
    let (_, control_channel, _) = control.attempt(replies(&complete, Vec::new())).await;
    let seen = CronSlotSeen {
        cron_frames: cron_frames(&channel),
        in_succeeded: reached.succeeded.contains(&RecoverySlot::CronScheduler),
        in_failed: reached.failed.contains(&RecoverySlot::CronScheduler),
        order_complete: reached.complete,
        warned_withheld: warned_withheld(&warnings),
        group_statuses,
        control_cron_frames: cron_frames(&control_channel),
        control_succeeded: control
            .reached()
            .succeeded
            .contains(&RecoverySlot::CronScheduler),
    };
    (seen, sent(&channel))
}

#[tokio::test]
async fn a_drain_that_raised_withholds_the_cron_slot() {
    let seen = cron_slot_seen(
        &[CLASSIFY, WAKE, COMPLETION, CRON],
        vec![(DRAIN, Answer::OpFailed)],
    )
    .await;
    assert_eq!(seen, CronSlotSeen::withheld(), "a raised drain");
}

/// A drain that reached its bound with hooks left unreplayed, naming the run and session the
/// classification has to look up.
fn timed_out_drain() -> Answer {
    Answer::Result(json!({
        "_type": "HookInboxBarrierResult",
        "replayed": 1,
        "timed_out": true,
        "unresolved_run_ids": ["run-unresolved"],
        "unresolved_session_ids": ["session-unresolved"],
        "residue_hook_count": 2,
        "live_hook_count": 0,
        "receipt_count": 1,
    }))
}

#[tokio::test]
async fn a_drain_that_timed_out_withholds_the_cron_slot() {
    // A timed-out drain leaves the barrier incomplete through its classification. Its unresolved
    // run could not be looked up, so the classification answers unsettled and unsafe, as the
    // worker's classifier does for a timed-out drain whose lookups failed.
    let (seen, sent) = cron_slot_seen_and_sent(
        &[WAKE, COMPLETION, CRON],
        vec![
            (DRAIN, timed_out_drain()),
            (CLASSIFY, classified(false, false)),
        ],
    )
    .await;
    let classified_drains: Vec<Value> = sent
        .into_iter()
        .filter(|(op, _)| op == CLASSIFY)
        .map(|(_, params)| params["timed_out"].clone())
        .collect();
    assert_eq!(
        classified_drains,
        vec![json!(true)],
        "the classification was given the timed-out drain"
    );
    assert_eq!(seen, CronSlotSeen::withheld(), "a timed-out drain");
}

#[tokio::test]
async fn a_classification_that_raised_withholds_the_cron_slot() {
    let seen = cron_slot_seen(
        &[WAKE, COMPLETION, CRON],
        vec![(CLASSIFY, Answer::OpFailed)],
    )
    .await;
    assert_eq!(seen, CronSlotSeen::withheld(), "a raised classification");
}

struct TimedOutDrain;

impl NativeRecoveryStep for TimedOutDrain {
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        _input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async {
            Ok(StepOutput::Drain(DrainFields {
                timed_out: true,
                replayed: 1,
                unresolved_run_ids: vec!["run-unresolved".into()],
                unresolved_session_ids: vec!["session-unresolved".into()],
                residue_hook_count: 2,
                live_hook_count: 0,
                receipt_count: 1,
            }))
        })
    }
}

struct Classification(Option<bool>);

impl NativeRecoveryStep for Classification {
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async move {
            let fields = input
                .drain
                .expect("Native classification receives the drain");
            assert!(fields.timed_out);
            assert_eq!(fields.unresolved_run_ids, ["run-unresolved"]);
            assert_eq!(fields.unresolved_session_ids, ["session-unresolved"]);
            let Some(safe) = self.0 else {
                return Err(HookError::Ordinary {
                    message: "synthetic classification failure".into(),
                });
            };
            Ok(StepOutput::Outcome(BarrierOutcome {
                settled: false,
                session_recovery_safe: safe,
                excluded_session_ids: Vec::new(),
                queued_run_ids: safe
                    .then(|| "run-unresolved".to_owned())
                    .into_iter()
                    .collect(),
                queued_session_ids: Vec::new(),
            }))
        })
    }
}

#[tokio::test]
async fn native_cron_without_a_binding_refuses_recovery_and_worker_fallback() {
    let ctx = FamilyContext::unconfigured();
    let cron = FAMILIES
        .iter()
        .copied()
        .find(|family| family.name() == "cron")
        .expect("cron family");
    let activation = [gobby_core::family::lifecycle::ActivationEntry {
        family: cron,
        backend: gobby_core::bootstrap::RouteBackend::Native,
    }];
    let owners = OwnerSnapshot::resolve(OWNER_TABLE, &activation, &ctx).expect("owner table");
    let fx = Fixture::new();
    fx.driver.install_owners(Arc::new(owners));
    let requests = order_requests(&[CRON]);
    let (_, channel, _) = fx.attempt(replies(&requests, Vec::new())).await;
    assert_eq!(cron_frames(&channel), 0);
    assert!(fx.reached().failed.contains(&RecoverySlot::CronScheduler));
    assert!(
        !fx.reached()
            .succeeded
            .contains(&RecoverySlot::CronScheduler)
    );
}

#[tokio::test]
async fn activated_native_classification_controls_cron_without_a_worker_frame() {
    let ctx = FamilyContext::unconfigured();
    let hooks = FAMILIES
        .iter()
        .copied()
        .find(|family| family.name() == "hooks")
        .expect("the registered hooks family");
    let activation = activation_plan(&[hooks], &Default::default());
    let owners = Arc::new(OwnerSnapshot::resolve(OWNER_TABLE, &activation, &ctx).unwrap());
    let classifies_natively =
        owners.native_owns(OwnerKey::Recovery(RecoverySlot::HookBarrierClassification));
    assert!(owners.native_owns(OwnerKey::Recovery(RecoverySlot::HookInboxDrain)));

    for safe in [Some(false), None, Some(true)] {
        let registry = RecoveryRegistry::default();
        registry
            .register(
                "hooks",
                RecoverySlot::HookInboxDrain,
                StepTiming::EveryStart,
                Arc::new(TimedOutDrain),
            )
            .unwrap();
        if classifies_natively {
            registry
                .register(
                    "hooks",
                    RecoverySlot::HookBarrierClassification,
                    StepTiming::EveryStart,
                    Arc::new(Classification(safe)),
                )
                .unwrap();
        }
        let fx = Fixture::with_registry(registry);
        fx.driver.install_owners(Arc::clone(&owners));
        let mut skipped = vec![DRAIN];
        if classifies_natively {
            skipped.push(CLASSIFY);
        }
        if safe != Some(true) {
            skipped.extend([WAKE, COMPLETION, CRON]);
        }
        let requests = order_requests(&skipped);
        let worker_classification = safe.map_or(Answer::OpFailed, |safe| classified(false, safe));
        let (_, channel, warnings) = fx
            .attempt(replies(&requests, vec![(CLASSIFY, worker_classification)]))
            .await;
        assert!(
            !ops(&channel).iter().any(|op| op == CLASSIFY),
            "Native hooks must not send a worker classification frame"
        );
        assert_eq!(cron_frames(&channel), usize::from(safe == Some(true)));
        assert_eq!(warned_withheld(&warnings), safe != Some(true));
        // classification_slot records both an unsafe returned carry and a step error as failures.
        assert_eq!(
            fx.reached()
                .failed
                .contains(&RecoverySlot::HookBarrierClassification),
            safe != Some(true)
        );
    }
}

#[tokio::test]
async fn a_lookup_failure_withholds_the_cron_slot() {
    let seen = cron_slot_seen(
        &[WAKE, COMPLETION, CRON],
        vec![(CLASSIFY, classified(false, false))],
    )
    .await;
    assert_eq!(seen, CronSlotSeen::withheld(), "a lookup failure");
}

#[tokio::test]
async fn a_failed_agent_run_reconciliation_withholds_the_cron_slot() {
    let seen = cron_slot_seen(&[CRON], vec![(AGENT_RUN, Answer::OpFailed)]).await;
    assert_eq!(
        seen,
        CronSlotSeen::withheld(),
        "a failed agent run reconciliation"
    );
}

// The reply: a failed op fails the slot; an undecodable one fails it and replaces the worker.

#[tokio::test]
async fn a_failed_cron_op_fails_the_slot_and_the_order_continues() {
    let fx = Fixture::new();
    let requests = order_requests(&[]);
    let (result, channel, _) = fx
        .attempt(replies(&requests, vec![(CRON, Answer::OpFailed)]))
        .await;
    assert_eq!(ops(&channel), requests, "every later slot still runs");
    let reached = fx.reached();
    assert!(
        reached.failed.contains(&RecoverySlot::CronScheduler),
        "a failed op fails the cron slot: {reached:?}"
    );
    assert_eq!(
        result.ok(),
        Some(OrderReport {
            failed: vec![RecoverySlot::CronScheduler]
        }),
        "a failed slot keeps the worker"
    );
}

#[tokio::test]
async fn a_malformed_cron_reply_fails_the_slot_and_replaces_the_worker() {
    let fx = Fixture::new();
    let requests = order_requests(&[]);
    let malformed = Answer::Result(json!({"_type": "CronReconcileOutput", "linked": "many"}));
    let (result, channel, warnings) = fx
        .attempt(replies(&requests, vec![(CRON, malformed)]))
        .await;
    assert_eq!(cron_frames(&channel), 1, "{:?}", ops(&channel));
    let reached = fx.reached();
    assert!(
        reached.failed.contains(&RecoverySlot::CronScheduler),
        "an undecodable reply fails the cron slot: {reached:?}"
    );
    assert!(
        warnings.iter().any(|line| line.contains(MALFORMED)),
        "the slot fails with {MALFORMED}: {warnings:?}"
    );
    assert!(
        matches!(
            result,
            Err(WorkerStartError::Recovery {
                cause: RecoveryFailure::Call(ref error),
                ..
            }) if classify(error) == CallClass::Crash
        ),
        "an undecodable reply is a crash-class call error that replaces the worker: {result:?}"
    );

    // The replacement's order calls the op again: only it can open the manual-run gate.
    let (result, channel, _) = fx.attempt(replies(&requests, Vec::new())).await;
    assert_eq!(
        cron_frames(&channel),
        1,
        "the replacement sends the cron op again"
    );
    assert!(
        fx.reached()
            .succeeded
            .contains(&RecoverySlot::CronScheduler),
        "the replacement's cron slot succeeded"
    );
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
}
