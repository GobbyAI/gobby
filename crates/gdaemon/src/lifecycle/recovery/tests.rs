//! The recovery driver over the scripted worker channel: the barrier carry between the drain,
//! the classification and their consumers, the isolation of each slot, the class of each
//! failure, the mode skips, the round captured before the spawn, and readiness.
//!
//! Native steps are synthetic recording steps registered under a synthetic family. Every
//! scripted reply envelope takes its operation id from its position in the script.

use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use axum::Router;
use gobby_core::bootstrap::RouteBackend;
use gobby_core::bootstrap::RunMode;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::ActivationEntry;
use gobby_core::family::lifecycle::{HookError, PublicRefusal, SpawnKind, StartFailure};
use gobby_core::recovery_step::{
    BarrierOutcome, BarrierProvenance, DrainFields, NativeRecoveryStep, Reached, RecoveryProgress,
    RecoveryRegistry, RecoverySlot, StepInput, StepOutput, StepTiming,
};
use gobby_core::route_family::BoxFut;
use gobby_core::route_family::RouteFamily;
use gobby_core::startup_step::StepOutcome;
use serde_json::{Value, json};
use tracing_subscriber::Registry;
use tracing_subscriber::layer::SubscriberExt as _;

use super::carry::{decode_outcome, hold_params, queued_hold_params, session_params};
use crate::lifecycle::worker_channel::FencedChannel;
use crate::lifecycle::worker_exchange::StopFlag;

use super::driver::{
    HorizonRule, OrderReport, RecoveryDriver, RecoveryRow, Round, has_no_work,
    reclassify_fenced_runs,
};
use super::{RECOVERY_ORDER, SlotSpec};
use crate::front_door::FrontDoorState;
use crate::lifecycle::backend::SupervisorExit;
use crate::lifecycle::test_channel::ScriptedChannel;
use crate::lifecycle::worker_handshake::{
    ChannelError, ProtocolViolation, RunnerMode, WorkerCallError, WorkerChannel, WorkerSession,
};
use crate::lifecycle::worker_phases::{RecoveryFailure, WorkerStartError};
use crate::startup::progress::UNNAMED_STEP;

#[path = "readiness_tests.rs"]
mod readiness_tests;
#[path = "restart_policy_tests.rs"]
mod restart_policy_tests;

const GENERATION: u64 = 7;
/// The bind instant a driver is built with.
const BIND_MS: i64 = 1_000;
/// The instant the handshake reports for the end of the initialize phases.
const PHASES_MS: i64 = 5_000;
/// The synthetic family every native step registers under.
const FAMILY: &str = "probe_family";
/// The degraded-set name of an incomplete barrier.
const BARRIER_DEGRADED: &str = "hook_replay_barrier";
const DRAIN: &str = "recovery.hook_inbox_drain";
const CLASSIFY: &str = "recovery.hook_barrier_classification";
const READY: &str = "recovery.restart_recovery_ready";
const SESSION: &str = "recovery.restart_session_reconciliation";
const HANDOFF: &str = "recovery.dead_handoff_resume";
const WAKE: &str = "recovery.wake_replay_open";

type OrderResult = Result<OrderReport, WorkerStartError>;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the scripted worker answers to one request.
enum Answer {
    Result(Value),
    OpFailed,
    Refused,
    Lost,
}

/// One reply envelope per answer, numbered by its position in the script.
fn script(answers: impl IntoIterator<Item = Answer>) -> ScriptedChannel {
    ScriptedChannel::replying(answers.into_iter().enumerate().map(|(index, answer)| {
        let operation_id = format!("{GENERATION}:{}", index + 1);
        let envelope = |key: &str, payload: Value| {
            json!({
                "protocol_version": 1,
                "generation": GENERATION,
                "operation_id": operation_id,
                (key): payload,
            })
            .to_string()
            .into_bytes()
        };
        match answer {
            Answer::Result(value) => Ok(envelope("result", value)),
            Answer::OpFailed => Ok(envelope(
                "error",
                json!({"code": "op_failed", "message": "probe"}),
            )),
            Answer::Refused => Ok(envelope(
                "error",
                json!({"code": "not_ready", "message": "worker is not ready"}),
            )),
            Answer::Lost => Err(ChannelError),
        }
    }))
}

fn drain_fields() -> DrainFields {
    DrainFields {
        replayed: 2,
        timed_out: false,
        unresolved_run_ids: vec!["r1".to_owned()],
        unresolved_session_ids: vec!["s1".to_owned()],
        residue_hook_count: 3,
        live_hook_count: 1,
        receipt_count: 4,
    }
}

/// The seven drain fields, as the classification receives them.
fn drain_params() -> Value {
    json!({
        "replayed": 2,
        "timed_out": false,
        "unresolved_run_ids": ["r1"],
        "unresolved_session_ids": ["s1"],
        "residue_hook_count": 3,
        "live_hook_count": 1,
        "receipt_count": 4,
    })
}

/// The drain's reply: its seven fields and the dataclass tag the worker's encoder adds.
fn drain_reply() -> Answer {
    let mut reply = drain_params();
    reply["_type"] = json!("HookInboxBarrierResult");
    Answer::Result(reply)
}

/// A classification reply with no queued run.
fn classified(settled: bool, safe: bool, excluded: &[&str]) -> Answer {
    Answer::Result(json!({
        "settled": settled,
        "session_recovery_safe": safe,
        "excluded_session_ids": excluded,
        "queued_run_ids": [],
        "queued_session_ids": [],
    }))
}

/// A settled, safe classification.
fn clean() -> Answer {
    classified(true, true, &[])
}

/// A returned classification whose lookup failed.
fn lookup_failed() -> Answer {
    classified(false, false, &[])
}

fn ready(marked: bool) -> Answer {
    Answer::Result(json!(marked))
}

fn clean_outcome() -> BarrierOutcome {
    BarrierOutcome {
        settled: true,
        session_recovery_safe: true,
        excluded_session_ids: Vec::new(),
        queued_run_ids: Vec::new(),
        queued_session_ids: Vec::new(),
    }
}

/// The driver's events in the order they happened: each native step's run and each request.
#[derive(Clone, Default)]
struct Events(Arc<Mutex<Vec<String>>>);

impl Events {
    fn push(&self, event: String) {
        lock(&self.0).push(event);
    }

    fn list(&self) -> Vec<String> {
        lock(&self.0).clone()
    }
}

fn native_event(slot: RecoverySlot) -> String {
    format!("native {}", slot.name())
}

fn op_event(op: &str) -> String {
    format!("op {op}")
}

/// The shared scripted channel, observed: each request is logged as an event, and the
/// published progress is kept as each request is sent.
struct Observed {
    inner: ScriptedChannel,
    progress: RecoveryProgress,
    events: Events,
    seen: Vec<Reached>,
}

impl WorkerChannel for Observed {
    async fn exchange(
        &mut self,
        request: &[u8],
        reply_limit: usize,
    ) -> Result<Vec<u8>, ChannelError> {
        self.seen.push(self.progress.current());
        let op = serde_json::from_slice::<Value>(request)
            .ok()
            .and_then(|value| value["body"]["op"].as_str().map(str::to_owned))
            .unwrap_or_default();
        self.events.push(op_event(&op));
        self.inner.exchange(request, reply_limit).await
    }
}

/// Each request's op and params, in the order sent.
fn sent(channel: &Observed) -> Vec<(String, Value)> {
    channel
        .inner
        .requests
        .iter()
        .map(|request| {
            let value: Value = serde_json::from_slice(request).unwrap_or(Value::Null);
            let op = value["body"]["op"].as_str().unwrap_or_default().to_owned();
            (op, value["body"]["params"].clone())
        })
        .collect()
}

fn ops(channel: &Observed) -> Vec<String> {
    sent(channel).into_iter().map(|(op, _)| op).collect()
}

/// The params of the first request for `op`.
fn params(channel: &Observed, op: &str) -> Option<Value> {
    sent(channel)
        .into_iter()
        .find(|(sent_op, _)| sent_op == op)
        .map(|(_, params)| params)
}

fn failed_steps(channel: &Observed) -> Option<Value> {
    params(channel, READY).map(|params| params["failed_steps"].clone())
}

fn drained_horizon(channel: &Observed) -> Option<Value> {
    params(channel, DRAIN).map(|params| params["restart_horizon_ms"].clone())
}

/// The step of an order that ended on an incomplete barrier.
fn incomplete_step(result: &OrderResult) -> Option<&'static str> {
    match result {
        Err(WorkerStartError::Recovery {
            step,
            cause: RecoveryFailure::BarrierIncomplete,
        }) => Some(*step),
        _ => None,
    }
}

/// What a recording native step returns.
#[derive(Clone, Copy)]
enum Gives {
    Done,
    Drain,
    Outcome,
    Ordinary,
    Fatal,
    Refused,
}

impl Gives {
    /// The output `slot` requires.
    fn required(slot: RecoverySlot) -> Self {
        match slot {
            RecoverySlot::HookInboxDrain => Self::Drain,
            RecoverySlot::HookBarrierClassification => Self::Outcome,
            _ => Self::Done,
        }
    }

    fn output(self) -> Result<StepOutput, HookError> {
        match self {
            Self::Done => Ok(StepOutput::Done),
            Self::Drain => Ok(StepOutput::Drain(drain_fields())),
            Self::Outcome => Ok(StepOutput::Outcome(clean_outcome())),
            Self::Ordinary => Err(HookError::Ordinary {
                message: "probe".into(),
            }),
            Self::Fatal => Err(HookError::Fatal {
                message: "probe".into(),
                relaunch_could_clear: true,
            }),
            Self::Refused => Err(HookError::Refused {
                message: "probe".into(),
                public_reason: PublicRefusal("the public reason".into()),
            }),
        }
    }
}

/// The barrier values one native step received.
#[derive(Clone, Debug, PartialEq)]
struct Seen {
    outcome: Option<BarrierOutcome>,
    barrier: Option<BarrierProvenance>,
    barrier_complete: Option<bool>,
}

/// A native step that records each run and returns what it was told to.
struct Probe {
    slot: RecoverySlot,
    gives: Gives,
    events: Events,
    seen: Mutex<Vec<Seen>>,
}

impl Probe {
    fn calls(&self) -> usize {
        lock(&self.seen).len()
    }

    fn last_seen(&self) -> Option<Seen> {
        lock(&self.seen).last().cloned()
    }
}

impl NativeRecoveryStep for Probe {
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        let seen = Seen {
            outcome: input.outcome.cloned(),
            barrier: input.barrier,
            barrier_complete: input.barrier_complete,
        };
        Box::pin(async move {
            self.events.push(native_event(self.slot));
            lock(&self.seen).push(seen);
            self.gives.output()
        })
    }
}

/// A startup row that records each call.
#[derive(Default)]
struct FakeRow {
    calls: Mutex<Vec<String>>,
}

impl FakeRow {
    fn calls(&self) -> Vec<String> {
        lock(&self.calls).clone()
    }

    fn count(&self, call: &str) -> usize {
        lock(&self.calls)
            .iter()
            .filter(|entry| entry.as_str() == call)
            .count()
    }
}

impl RecoveryRow for FakeRow {
    fn pending(&self) {
        lock(&self.calls).push("pending".to_owned());
    }

    fn ready(&self) {
        lock(&self.calls).push("ready".to_owned());
    }

    fn record(&self, name: &'static str, outcome: StepOutcome) {
        lock(&self.calls).push(format!("record {name} {}", outcome.as_str()));
    }
}

/// A driver over `order` with a recording native step for each listed slot.
struct Fixture {
    driver: RecoveryDriver,
    progress: RecoveryProgress,
    ctx: FamilyContext,
    events: Events,
    probes: Vec<Arc<Probe>>,
}

impl Fixture {
    fn new(order: &'static [SlotSpec], natives: &[(RecoverySlot, Gives)], mode: RunMode) -> Self {
        let events = Events::default();
        let registry = RecoveryRegistry::default();
        let mut probes = Vec::new();
        for &(slot, gives) in natives {
            let probe = Arc::new(Probe {
                slot,
                gives,
                events: events.clone(),
                seen: Mutex::new(Vec::new()),
            });
            registry
                .register(FAMILY, slot, StepTiming::EveryStart, probe.clone())
                .expect("each slot takes one registration");
            probes.push(probe);
        }
        let ctx = FamilyContext::unconfigured();
        let progress = RecoveryProgress::new();
        let driver = RecoveryDriver::new(
            order,
            registry.freeze(),
            Vec::new(),
            ctx.clone(),
            progress.clone(),
            mode,
            BIND_MS,
        );
        // These orders run with no periodic registry, which a Rust-mode readiness slot refuses.
        driver.monitor_readiness.set_runner_mode(RunnerMode::Python);
        Self {
            driver,
            progress,
            ctx,
            events,
            probes,
        }
    }

    /// A driver over the compiled order with no native step.
    fn compiled() -> Self {
        Self::new(RECOVERY_ORDER, &[], RunMode::Standalone)
    }

    fn probe(&self, slot: RecoverySlot) -> &Probe {
        self.probes
            .iter()
            .find(|probe| probe.slot == slot)
            .expect("the slot has a probe")
    }

    fn channel(&self, answers: impl IntoIterator<Item = Answer>) -> Observed {
        Observed {
            inner: script(answers),
            progress: self.progress.clone(),
            events: self.events.clone(),
            seen: Vec::new(),
        }
    }

    async fn run(&self, channel: &mut Observed, round: Round, row: &FakeRow) -> OrderResult {
        let mut session = WorkerSession::new(GENERATION).expect("a nonzero generation");
        self.driver
            .run_order(channel, &mut session, round, PHASES_MS, row)
            .await
    }

    /// Begins a round, counts its spawn and runs the order of the stored round.
    async fn attempt(&self, channel: &mut Observed, row: &FakeRow) -> OrderResult {
        self.driver.begin_round(row);
        self.driver.note_spawned();
        self.run(channel, self.driver.round(), row).await
    }
}

fn first_round() -> Round {
    Round {
        n: 1,
        kind: SpawnKind::FirstStart,
        horizon: HorizonRule::Bind(BIND_MS),
    }
}

fn respawn_round(n: u64) -> Round {
    Round {
        n,
        kind: SpawnKind::Respawn,
        horizon: HorizonRule::PhaseEnd,
    }
}

/// The compiled order's entries for `slots`, in table order.
fn order_of(slots: &[RecoverySlot]) -> &'static [SlotSpec] {
    let entries: Vec<SlotSpec> = RECOVERY_ORDER
        .iter()
        .copied()
        .filter(|entry| slots.contains(&entry.slot))
        .collect();
    Box::leak(entries.into_boxed_slice())
}

/// Records the message of every warn event.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

impl Warnings {
    fn messages(&self) -> Vec<String> {
        lock(&self.0).clone()
    }
}

/// The `message` field of one event.
#[derive(Default)]
struct MessageOf(String);

impl tracing::field::Visit for MessageOf {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if *event.metadata().level() != tracing::Level::WARN {
            return;
        }
        let mut message = MessageOf::default();
        event.record(&mut message);
        lock(&self.0).push(message.0);
    }
}

/// Awaits `work` with every warn event of this thread captured.
pub(super) async fn capturing<F: Future>(work: F) -> (F::Output, Vec<String>) {
    let warnings = Warnings::default();
    let subscriber = Registry::default().with(warnings.clone());
    let _guard = tracing::subscriber::set_default(subscriber);
    let output = work.await;
    (output, warnings.messages())
}

// The order's request sequence and the barrier carry.

#[tokio::test]
async fn drain_then_classification_then_ready_in_order() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let mut channel = fx.channel(replies(&CLEAN_ORDER_OPS, []));
    let result = fx.run(&mut channel, first_round(), &row).await;
    assert_eq!(ops(&channel), CLEAN_ORDER_OPS);
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
}

#[tokio::test]
async fn classification_receives_the_drain_fields_verbatim() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let mut channel = fx.channel(replies(&CLEAN_ORDER_OPS, []));
    fx.run(&mut channel, first_round(), &row).await.ok();
    assert_eq!(
        params(&channel, CLASSIFY),
        Some(drain_params()),
        "the seven fields, without the dataclass tag"
    );
}

#[test]
fn classification_reply_decodes_to_the_outcome() {
    let reply = json!({
        "settled": false,
        "session_recovery_safe": true,
        "excluded_session_ids": ["s2", "s1"],
        "queued_run_ids": ["r2", "r1"],
        "queued_session_ids": ["s2"],
    });
    assert_eq!(
        decode_outcome(&reply),
        Ok(BarrierOutcome {
            settled: false,
            session_recovery_safe: true,
            excluded_session_ids: vec!["s1".to_owned(), "s2".to_owned()],
            queued_run_ids: vec!["r1".to_owned(), "r2".to_owned()],
            queued_session_ids: vec!["s2".to_owned()],
        })
    );
    for key in ["queued_run_ids", "queued_session_ids"] {
        let mut missing = reply.clone();
        missing
            .as_object_mut()
            .expect("the reply is an object")
            .remove(key);
        assert_eq!(
            decode_outcome(&missing),
            Err(ProtocolViolation::Malformed),
            "a reply without {key}"
        );
    }
}

#[tokio::test]
async fn a_lookup_failure_fails_the_classification_slot_and_keeps_readiness_closed() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let sent = incomplete_order(false);
    let mut channel = fx.channel(replies(
        &sent,
        [
            (CLASSIFY, classified(false, false, &["s1"])),
            (READY, ready(false)),
        ],
    ));
    let result = fx.run(&mut channel, first_round(), &row).await;
    assert_eq!(ops(&channel), sent);
    assert_eq!(
        failed_steps(&channel),
        Some(json!(["hook_barrier_classification"]))
    );
    let reached = fx.progress.current();
    assert_eq!(reached.failed, [RecoverySlot::HookBarrierClassification]);
    assert!(
        !reached
            .succeeded
            .contains(&RecoverySlot::HookBarrierClassification),
        "{reached:?}"
    );
    assert!(reached.complete, "{reached:?}");
    assert_eq!(row.count("ready"), 0, "{:?}", row.calls());
    assert_eq!(
        incomplete_step(&result),
        Some("hook_barrier_classification"),
        "{result:?}"
    );
}

#[tokio::test]
async fn a_queued_run_keeps_the_barrier_complete() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let mut channel = fx.channel(replies(
        &CLEAN_ORDER_OPS,
        [(
            CLASSIFY,
            Answer::Result(json!({
                "settled": false,
                "session_recovery_safe": true,
                "excluded_session_ids": ["c1"],
                "queued_run_ids": ["r1"],
                "queued_session_ids": ["c1"],
            })),
        )],
    ));
    let result = fx.run(&mut channel, first_round(), &row).await;
    assert_eq!(failed_steps(&channel), Some(json!([])));
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
    assert!(
        fx.progress
            .current()
            .succeeded
            .contains(&RecoverySlot::HookBarrierClassification)
    );
    assert_eq!(row.count("ready"), 1, "{:?}", row.calls());
}

#[tokio::test]
async fn an_incomplete_barrier_marks_the_barrier_degraded_and_a_complete_one_clears_it() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let mut lookup = fx.channel(replies(
        &incomplete_order(false),
        [
            (CLASSIFY, classified(false, false, &["s1"])),
            (READY, ready(false)),
        ],
    ));
    fx.attempt(&mut lookup, &row).await.ok();
    assert!(
        fx.ctx.degraded().contains(BARRIER_DEGRADED),
        "a lookup failure marks the barrier: {:?}",
        fx.ctx.degraded().names()
    );
    let mut raised = fx.channel(replies(
        &incomplete_order(false),
        [(CLASSIFY, Answer::OpFailed), (READY, ready(false))],
    ));
    fx.attempt(&mut raised, &row).await.ok();
    assert!(
        fx.ctx.degraded().contains(BARRIER_DEGRADED),
        "a failed classification marks the barrier"
    );
    let mut complete = fx.channel(replies(&CLEAN_ORDER_OPS, []));
    fx.attempt(&mut complete, &row).await.ok();
    assert!(
        !fx.ctx.degraded().contains(BARRIER_DEGRADED),
        "the replacement's complete barrier clears the mark"
    );
    assert_eq!(ops(&complete), CLEAN_ORDER_OPS);

    let control = Fixture::compiled();
    let mut queued = control.channel(replies(
        &CLEAN_ORDER_OPS,
        [(
            CLASSIFY,
            Answer::Result(json!({
                "settled": false,
                "session_recovery_safe": true,
                "excluded_session_ids": ["c1"],
                "queued_run_ids": ["r1"],
                "queued_session_ids": ["c1"],
            })),
        )],
    ));
    control.attempt(&mut queued, &row).await.ok();
    assert!(!control.ctx.degraded().contains(BARRIER_DEGRADED));
}

// The round and the restart horizon.

#[tokio::test]
async fn a_first_start_drains_with_the_bind_instant_and_a_respawn_with_the_phase_end() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let bind = Round {
        n: 1,
        kind: SpawnKind::FirstStart,
        horizon: HorizonRule::Bind(BIND_MS),
    };
    let mut first = fx.channel(replies(&CLEAN_ORDER_OPS, []));
    fx.run(&mut first, bind, &row).await.ok();
    assert_eq!(drained_horizon(&first), Some(json!(BIND_MS)));
    let mut second = fx.channel(replies(&CLEAN_ORDER_OPS, []));
    fx.run(&mut second, respawn_round(2), &row).await.ok();
    assert_eq!(drained_horizon(&second), Some(json!(PHASES_MS)));
}

#[tokio::test]
async fn a_round_begun_before_the_spawn_keeps_first_start_and_the_bind_instant_after_note_spawned()
{
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    fx.driver.begin_round(&row);
    fx.driver.note_spawned();
    assert_eq!(fx.driver.round(), first_round());
    let mut first = fx.channel(replies(&CLEAN_ORDER_OPS, []));
    fx.run(&mut first, fx.driver.round(), &row).await.ok();
    assert_eq!(drained_horizon(&first), Some(json!(BIND_MS)));

    fx.driver.begin_round(&row);
    fx.driver.note_spawned();
    assert_eq!(fx.driver.round(), respawn_round(2));
    let mut second = fx.channel(replies(&CLEAN_ORDER_OPS, []));
    fx.run(&mut second, fx.driver.round(), &row).await.ok();
    assert_eq!(drained_horizon(&second), Some(json!(PHASES_MS)));
}

#[test]
fn begin_round_marks_the_row_pending() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    row.ready();
    fx.driver.begin_round(&row);
    assert_eq!(row.calls(), ["ready", "pending"]);
}

#[test]
fn note_child_exited_marks_the_row_pending() {
    let fx = Fixture::compiled();
    fx.driver.begin_round(&FakeRow::default());
    fx.driver.note_spawned();
    let row = FakeRow::default();
    row.ready();
    let before = fx.driver.round();
    fx.driver.note_child_exited(&row);
    assert_eq!(row.calls(), ["ready", "pending"]);
    assert_eq!(fx.driver.round(), before);
}

#[tokio::test]
async fn a_round_retried_without_a_child_starts_with_no_failures() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    fx.driver.begin_round(&row);
    fx.progress
        .fail(fx.driver.round().n, RecoverySlot::PendingInteractionExpire);
    fx.driver.begin_round(&row);
    let mut channel = fx.channel(replies(&CLEAN_ORDER_OPS, []));
    let result = fx.run(&mut channel, fx.driver.round(), &row).await;
    assert_eq!(failed_steps(&channel), Some(json!([])));
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
    assert_eq!(row.count("ready"), 1, "{:?}", row.calls());
}

#[tokio::test]
async fn run_order_carries_this_attempts_pre_spawn_failures() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    fx.driver.begin_round(&row);
    fx.progress
        .fail(fx.driver.round().n, RecoverySlot::PendingInteractionExpire);
    let mut channel = fx.channel(replies(&CLEAN_ORDER_OPS, [(READY, ready(false))]));
    let result = fx.run(&mut channel, fx.driver.round(), &row).await;
    assert_eq!(ops(&channel), CLEAN_ORDER_OPS);
    assert_eq!(
        failed_steps(&channel),
        Some(json!(["pending_interaction_expire"]))
    );
    assert_eq!(
        result.ok(),
        Some(OrderReport {
            failed: vec![RecoverySlot::PendingInteractionExpire],
        })
    );
    assert_eq!(row.count("ready"), 0, "{:?}", row.calls());
    assert!(fx.progress.current().complete);
}

// Provenance and the fail-closed outcome.

/// Runs the compiled order with a recording consumer in the session slot. Every other request
/// is answered, the wake and completion requests only when `complete` says the classification
/// completes the barrier; an incomplete barrier withholds them.
async fn consumer_after(classification: Answer, complete: bool) -> (Option<Seen>, OrderResult) {
    let fx = Fixture::new(
        RECOVERY_ORDER,
        &[(RecoverySlot::RestartSessionReconciliation, Gives::Done)],
        RunMode::Standalone,
    );
    let row = FakeRow::default();
    let sent = if complete {
        order_without(&[SESSION])
    } else {
        order_without(&[SESSION, WAKE, COMPLETION, CRON])
    };
    let mut channel = fx.channel(replies(
        &sent,
        [(CLASSIFY, classification), (READY, ready(false))],
    ));
    let result = fx.run(&mut channel, first_round(), &row).await;
    (
        fx.probe(RecoverySlot::RestartSessionReconciliation)
            .last_seen(),
        result,
    )
}

#[tokio::test]
async fn a_native_consumer_sees_the_barrier_provenance_not_the_payload() {
    let (returned, result) = consumer_after(lookup_failed(), false).await;
    assert_eq!(
        returned,
        Some(Seen {
            outcome: Some(BarrierOutcome::fail_closed()),
            barrier: Some(BarrierProvenance::Succeeded),
            barrier_complete: Some(false),
        }),
        "a returned lookup failure"
    );
    assert_eq!(
        incomplete_step(&result),
        Some("hook_barrier_classification")
    );

    let (raised, result) = consumer_after(Answer::OpFailed, false).await;
    assert_eq!(
        raised,
        Some(Seen {
            outcome: Some(BarrierOutcome::fail_closed()),
            barrier: Some(BarrierProvenance::Failed),
            barrier_complete: Some(false),
        }),
        "a failed classification"
    );
    assert_eq!(
        returned.and_then(|seen| seen.outcome),
        raised.and_then(|seen| seen.outcome),
        "only the provenance differs"
    );
    assert_eq!(
        incomplete_step(&result),
        Some("hook_barrier_classification")
    );

    let (safe, result) = consumer_after(classified(false, true, &["s1"]), true).await;
    assert_eq!(
        safe.map(|seen| (seen.barrier, seen.barrier_complete)),
        Some((Some(BarrierProvenance::Succeeded), Some(true))),
        "a safe classification"
    );
    assert!(result.is_ok(), "{result:?}");
}

/// What an order whose drain failed leaves behind.
#[derive(Debug, PartialEq)]
struct AfterFailedDrain {
    ops: Vec<String>,
    failed_steps: Option<Value>,
    ready_calls: usize,
    failed: Vec<RecoverySlot>,
    complete: bool,
    consumer: Option<Seen>,
    step: Option<&'static str>,
}

/// Runs the compiled order, with a recording consumer in the session slot, over `drain`.
async fn after_a_failed_drain(drain: Answer) -> AfterFailedDrain {
    let fx = Fixture::new(
        RECOVERY_ORDER,
        &[(RecoverySlot::RestartSessionReconciliation, Gives::Done)],
        RunMode::Standalone,
    );
    let row = FakeRow::default();
    let sent = order_without(&[CLASSIFY, SESSION, WAKE, COMPLETION, CRON]);
    let mut channel = fx.channel(replies(&sent, [(DRAIN, drain), (READY, ready(false))]));
    let result = fx.run(&mut channel, first_round(), &row).await;
    let reached = fx.progress.current();
    AfterFailedDrain {
        ops: ops(&channel),
        failed_steps: failed_steps(&channel),
        ready_calls: row.count("ready"),
        failed: reached.failed,
        complete: reached.complete,
        consumer: fx
            .probe(RecoverySlot::RestartSessionReconciliation)
            .last_seen(),
        step: incomplete_step(&result),
    }
}

/// No classification is sent, the consumer gets the fail-closed outcome, the handoff request
/// follows but no wake or completion request, readiness stays closed, progress completes with
/// the drain failed, and the attempt ends at the drain.
fn the_fail_closed_outcome_handed_on() -> AfterFailedDrain {
    AfterFailedDrain {
        ops: order_without(&[CLASSIFY, SESSION, WAKE, COMPLETION, CRON])
            .into_iter()
            .map(str::to_owned)
            .collect(),
        failed_steps: Some(json!(["hook_inbox_drain"])),
        ready_calls: 0,
        failed: vec![RecoverySlot::HookInboxDrain],
        complete: true,
        consumer: Some(Seen {
            outcome: Some(BarrierOutcome::fail_closed()),
            barrier: Some(BarrierProvenance::Failed),
            barrier_complete: Some(false),
        }),
        step: Some("hook_inbox_drain"),
    }
}

#[tokio::test]
async fn an_op_failed_drain_hands_the_fail_closed_outcome_on() {
    assert_eq!(
        after_a_failed_drain(Answer::OpFailed).await,
        the_fail_closed_outcome_handed_on()
    );
}

#[tokio::test]
async fn a_refused_op_fails_only_its_slot() {
    assert_eq!(
        after_a_failed_drain(Answer::Refused).await,
        the_fail_closed_outcome_handed_on(),
        "a refused drain behaves as an op_failed one"
    );
}

#[tokio::test]
async fn an_op_failed_classification_hands_the_fail_closed_outcome_on() {
    let (seen, result) = consumer_after(Answer::OpFailed, false).await;
    assert_eq!(
        seen,
        Some(Seen {
            outcome: Some(BarrierOutcome::fail_closed()),
            barrier: Some(BarrierProvenance::Failed),
            barrier_complete: Some(false),
        })
    );
    assert_eq!(
        incomplete_step(&result),
        Some("hook_barrier_classification")
    );
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let sent = incomplete_order(false);
    let mut channel = fx.channel(replies(
        &sent,
        [(CLASSIFY, Answer::OpFailed), (READY, ready(false))],
    ));
    fx.run(&mut channel, first_round(), &row).await.ok();
    assert_eq!(ops(&channel), sent);
    assert_eq!(
        failed_steps(&channel),
        Some(json!(["hook_barrier_classification"]))
    );
    assert_eq!(row.count("ready"), 0, "{:?}", row.calls());
}

// Slot isolation.

/// Whether the compiled order runs `slot` in the worker order of a hub.
fn runs_in_a_hub_worker(entry: &SlotSpec) -> bool {
    !entry.slot.pre_spawn() && !entry.node_only
}

#[tokio::test]
async fn a_failure_in_each_slot_leaves_every_later_slot_run() {
    let worker_slots: Vec<RecoverySlot> = RECOVERY_ORDER
        .iter()
        .filter(|entry| !entry.slot.pre_spawn() && entry.slot != RecoverySlot::RecoveryReady)
        .map(|entry| entry.slot)
        .collect();
    let running: Vec<RecoverySlot> = RECOVERY_ORDER
        .iter()
        .filter(|entry| runs_in_a_hub_worker(entry) && entry.slot != RecoverySlot::RecoveryReady)
        .map(|entry| entry.slot)
        .collect();
    for &failing in &running {
        let natives: Vec<(RecoverySlot, Gives)> = worker_slots
            .iter()
            .map(|&slot| {
                let gives = if slot == failing {
                    Gives::Ordinary
                } else {
                    Gives::required(slot)
                };
                (slot, gives)
            })
            .collect();
        let fx = Fixture::new(RECOVERY_ORDER, &natives, RunMode::Hub);
        let row = FakeRow::default();
        let mut channel = fx.channel([ready(false)]);
        let result = fx.run(&mut channel, first_round(), &row).await;
        let barrier_failed = matches!(
            failing,
            RecoverySlot::HookInboxDrain | RecoverySlot::HookBarrierClassification
        );
        let mut expected: Vec<String> = running
            .iter()
            .copied()
            .filter(|&slot| {
                !(failing == RecoverySlot::HookInboxDrain
                    && slot == RecoverySlot::HookBarrierClassification)
            })
            .filter(|&slot| {
                !(barrier_failed
                    && matches!(
                        slot,
                        RecoverySlot::WakeReplayOpen | RecoverySlot::CompletionSubscriberRecovery
                    ))
            })
            // The cron slot is withheld after an incomplete barrier or a failed agent run step.
            .filter(|&slot| {
                !(slot == RecoverySlot::CronScheduler
                    && (barrier_failed || failing == RecoverySlot::AgentRunReconciliation))
            })
            .map(native_event)
            .collect();
        expected.push(op_event(READY));
        assert_eq!(fx.events.list(), expected, "a failure in {failing:?}");
        // As in Python, a failed Dream reconcile only degrades memory and never blocks readiness.
        let blocking: Vec<RecoverySlot> = Some(failing)
            .filter(|&slot| slot != RecoverySlot::MemoryDreamReconcile)
            .into_iter()
            .collect();
        let names: Vec<&str> = blocking.iter().map(|slot| slot.name()).collect();
        assert_eq!(
            failed_steps(&channel),
            Some(json!(names)),
            "a failure in {failing:?}"
        );
        assert_eq!(
            fx.progress.current().failed,
            [failing],
            "a failure in {failing:?}"
        );
        if barrier_failed {
            assert_eq!(
                incomplete_step(&result),
                Some(failing.name()),
                "a failure in {failing:?}: {result:?}"
            );
        } else {
            assert_eq!(
                result.ok(),
                Some(OrderReport { failed: blocking }),
                "a failure in {failing:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_native_ordinary_error_fails_its_slot_and_degrades_the_family() {
    let fx = Fixture::new(
        RECOVERY_ORDER,
        &[(RecoverySlot::WorktreeDeleteRecovery, Gives::Ordinary)],
        RunMode::Standalone,
    );
    let row = FakeRow::default();
    let mut channel = fx.channel(replies(
        &order_without(&[WORKTREE]),
        [(READY, ready(false))],
    ));
    fx.run(&mut channel, first_round(), &row).await.ok();
    assert_eq!(
        fx.progress.current().failed,
        [RecoverySlot::WorktreeDeleteRecovery]
    );
    assert!(
        fx.ctx.degraded().contains(FAMILY),
        "{:?}",
        fx.ctx.degraded().names()
    );
}

#[tokio::test]
async fn a_wrong_native_output_fails_its_slot() {
    let fx = Fixture::new(
        RECOVERY_ORDER,
        &[
            (RecoverySlot::HookInboxDrain, Gives::Done),
            (RecoverySlot::RestartSessionReconciliation, Gives::Done),
        ],
        RunMode::Standalone,
    );
    let row = FakeRow::default();
    let sent = order_without(&[DRAIN, CLASSIFY, SESSION, WAKE, COMPLETION, CRON]);
    let mut channel = fx.channel(replies(&sent, [(READY, ready(false))]));
    let result = fx.run(&mut channel, first_round(), &row).await;
    assert_eq!(
        ops(&channel),
        sent,
        "no classification follows the drain, and the wake and completion requests are withheld"
    );
    assert_eq!(fx.progress.current().failed, [RecoverySlot::HookInboxDrain]);
    assert_eq!(
        fx.probe(RecoverySlot::RestartSessionReconciliation)
            .last_seen()
            .and_then(|seen| seen.outcome),
        Some(BarrierOutcome::fail_closed())
    );
    assert_eq!(
        incomplete_step(&result),
        Some("hook_inbox_drain"),
        "{result:?}"
    );
}

// Readiness.

#[tokio::test]
async fn ready_with_a_failed_slot_keeps_the_row_pending_and_sends_the_failures() {
    let fx = Fixture::new(
        RECOVERY_ORDER,
        &[(RecoverySlot::WorktreeDeleteRecovery, Gives::Ordinary)],
        RunMode::Standalone,
    );
    let row = FakeRow::default();
    let mut channel = fx.channel(replies(
        &order_without(&[WORKTREE]),
        [(READY, ready(false))],
    ));
    let result = fx.run(&mut channel, first_round(), &row).await;
    assert_eq!(
        failed_steps(&channel),
        Some(json!(["worktree_delete_recovery"]))
    );
    assert_eq!(row.count("pending"), 1, "{:?}", row.calls());
    assert_eq!(row.count("ready"), 0, "{:?}", row.calls());
    assert_eq!(
        result.ok(),
        Some(OrderReport {
            failed: vec![RecoverySlot::WorktreeDeleteRecovery],
        }),
        "a failed slot outside the barrier does not end the attempt"
    );
}

#[tokio::test]
async fn ready_marks_the_row_ready_and_completes_progress() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let mut channel = fx.channel(replies(&CLEAN_ORDER_OPS, []));
    let result = fx.run(&mut channel, first_round(), &row).await;
    assert_eq!(failed_steps(&channel), Some(json!([])));
    assert_eq!(row.count("ready"), 1, "{:?}", row.calls());
    assert!(fx.progress.current().complete);
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
}

#[tokio::test]
async fn a_raising_ready_op_leaves_the_row_pending_and_still_completes_progress() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let mut channel = fx.channel(replies(&CLEAN_ORDER_OPS, [(READY, Answer::OpFailed)]));
    let result = fx.run(&mut channel, first_round(), &row).await;
    assert_eq!(ops(&channel), CLEAN_ORDER_OPS);
    assert_eq!(row.count("ready"), 0, "{:?}", row.calls());
    assert_eq!(
        result.ok(),
        Some(OrderReport {
            failed: vec![RecoverySlot::RecoveryReady],
        })
    );
    let reached = fx.progress.current();
    assert!(reached.complete, "{reached:?}");
    assert_eq!(reached.failed, [RecoverySlot::RecoveryReady]);
}

#[tokio::test]
async fn a_ready_op_that_set_no_flag_leaves_the_row_pending() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let mut channel = fx.channel(replies(&CLEAN_ORDER_OPS, [(READY, ready(false))]));
    let result = fx.run(&mut channel, first_round(), &row).await;
    assert_eq!(failed_steps(&channel), Some(json!([])));
    assert_eq!(row.count("ready"), 0, "{:?}", row.calls());
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
    assert!(fx.progress.current().complete);
}

#[tokio::test]
async fn ready_is_succeeded_only_when_the_row_is_marked_ready() {
    let marked = Fixture::compiled();
    let row = FakeRow::default();
    let mut channel = marked.channel(replies(&CLEAN_ORDER_OPS, []));
    marked.run(&mut channel, first_round(), &row).await.ok();
    let mut all_run = ORDER_STEPS.to_vec();
    all_run.push(RecoverySlot::RecoveryReady);
    assert_eq!(marked.progress.current().succeeded, all_run);

    let unmarked = Fixture::compiled();
    let row = FakeRow::default();
    let mut channel = unmarked.channel(replies(&CLEAN_ORDER_OPS, [(READY, ready(false))]));
    unmarked.run(&mut channel, first_round(), &row).await.ok();
    let reached = unmarked.progress.current();
    assert_eq!(reached.succeeded, ORDER_STEPS);
    assert_eq!(reached.last, Some(RecoverySlot::RecoveryReady));
}

/// Every filled or no-work worker slot before the readiness slot, in order: what a clean
/// standalone order succeeds before readiness.
const ORDER_STEPS: [RecoverySlot; 17] = [
    RecoverySlot::FeedbackOrphanMark,
    RecoverySlot::MemoryDreamReconcile,
    RecoverySlot::WorktreeDeleteRecovery,
    RecoverySlot::CommunicationsStart,
    RecoverySlot::HookInboxDrain,
    RecoverySlot::HookBarrierClassification,
    RecoverySlot::RestartSessionReconciliation,
    RecoverySlot::DeadHandoffResume,
    RecoverySlot::WakeReplayOpen,
    RecoverySlot::AgentRunReconciliation,
    RecoverySlot::SandboxReaping,
    RecoverySlot::CompletionSubscriberRecovery,
    RecoverySlot::CoreServices,
    RecoverySlot::AgentLifecycleMonitor,
    RecoverySlot::CronScheduler,
    RecoverySlot::PipelineRecovery,
    RecoverySlot::SystemAutomationStart,
];

// Crash classes.

#[tokio::test]
async fn an_undecodable_ready_reply_is_a_recovery_crash() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let mut channel = fx.channel(replies(
        &CLEAN_ORDER_OPS,
        [(READY, Answer::Result(Value::Null))],
    ));
    let result = fx.run(&mut channel, first_round(), &row).await;
    assert!(
        matches!(
            result,
            Err(WorkerStartError::Recovery {
                step: "restart_recovery_ready",
                cause: RecoveryFailure::Call(WorkerCallError::Protocol(
                    ProtocolViolation::Malformed
                )),
            })
        ),
        "{result:?}"
    );
    assert_eq!(row.count("ready"), 0, "{:?}", row.calls());
}

#[tokio::test]
async fn a_lost_reply_is_a_recovery_crash() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let sent = [FEEDBACK, DREAM, WORKTREE, COMMUNICATIONS, DRAIN];
    let mut channel = fx.channel(replies(&sent, [(DRAIN, Answer::Lost)]));
    let result = fx.run(&mut channel, first_round(), &row).await;
    assert!(
        matches!(
            result,
            Err(WorkerStartError::Recovery {
                step: "hook_inbox_drain",
                cause: RecoveryFailure::Call(_),
            })
        ),
        "{result:?}"
    );
    assert_eq!(ops(&channel), sent, "nothing follows the crash");
}

#[tokio::test]
async fn a_native_fatal_error_ends_the_spawn_with_its_failure() {
    let cases = [
        (Gives::Fatal, true, None),
        (
            Gives::Refused,
            false,
            Some(PublicRefusal("the public reason".to_owned())),
        ),
    ];
    for (gives, relaunch_could_clear, public_reason) in cases {
        let fx = Fixture::new(
            RECOVERY_ORDER,
            &[
                (RecoverySlot::WorktreeDeleteRecovery, gives),
                (RecoverySlot::SandboxReaping, Gives::Done),
            ],
            RunMode::Standalone,
        );
        let row = FakeRow::default();
        let before = [FEEDBACK, DREAM];
        let mut channel = fx.channel(replies(&before, []));
        let result = fx.run(&mut channel, first_round(), &row).await;
        let failure = match &result {
            Err(WorkerStartError::Recovery {
                cause: RecoveryFailure::Fatal(failure),
                ..
            }) => Some(failure.clone()),
            _ => None,
        };
        assert_eq!(
            failure,
            Some(StartFailure {
                family: FAMILY,
                message: "probe".to_owned(),
                relaunch_could_clear,
                public_reason,
            }),
            "a fatal native error ends the spawn: {result:?}"
        );
        assert_eq!(
            ops(&channel),
            before,
            "only the slots before the fatal one ran; no later slot runs"
        );
        assert_eq!(fx.probe(RecoverySlot::SandboxReaping).calls(), 0);
    }
}

#[tokio::test]
async fn an_undecodable_drain_reply_is_a_recovery_crash() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let sent = [FEEDBACK, DREAM, WORKTREE, COMMUNICATIONS, DRAIN];
    let mut channel = fx.channel(replies(
        &sent,
        [(DRAIN, Answer::Result(json!({"replayed": "two"})))],
    ));
    let result = fx.run(&mut channel, first_round(), &row).await;
    assert!(
        matches!(
            result,
            Err(WorkerStartError::Recovery {
                step: "hook_inbox_drain",
                cause: RecoveryFailure::Call(WorkerCallError::Protocol(
                    ProtocolViolation::Malformed
                )),
            })
        ),
        "{result:?}"
    );
    assert_eq!(ops(&channel), sent, "nothing follows the crash");
}

// Native registrations, skips and publication.

#[tokio::test]
async fn a_native_registration_runs_in_its_slot_and_suppresses_the_python_op() {
    let cases = [
        (RecoverySlot::HookInboxDrain, DRAIN),
        (RecoverySlot::HookBarrierClassification, CLASSIFY),
        (RecoverySlot::SandboxReaping, SANDBOX),
    ];
    for (slot, suppressed) in cases {
        let fx = Fixture::new(
            RECOVERY_ORDER,
            &[(slot, Gives::required(slot))],
            RunMode::Standalone,
        );
        let row = FakeRow::default();
        let remaining = order_without(&[suppressed]);
        let mut channel = fx.channel(replies(&remaining, []));
        fx.run(&mut channel, first_round(), &row).await.ok();
        assert_eq!(
            fx.probe(slot).calls(),
            1,
            "the native step of {slot:?} runs"
        );
        assert_eq!(ops(&channel), remaining, "{slot:?}'s Python op is not sent");
    }
}

#[tokio::test]
async fn mapped_barrier_slots_require_bindings_and_prove_current_omissions() {
    use crate::lifecycle::ownership::{OwnerKey, OwnerRow, OwnerSnapshot};

    struct BarrierFamily;

    impl RouteFamily<FrontDoorState> for BarrierFamily {
        fn name(&self) -> &'static str {
            FAMILY
        }

        fn prefixes(&self) -> &'static [&'static str] {
            &[]
        }

        fn router(&self) -> Router<FrontDoorState> {
            Router::new()
        }
    }

    const DRAIN_SLOT: RecoverySlot = RecoverySlot::HookInboxDrain;
    const CLASSIFY_SLOT: RecoverySlot = RecoverySlot::HookBarrierClassification;
    const KEYS: &[OwnerKey; 2] = &[
        OwnerKey::Recovery(DRAIN_SLOT),
        OwnerKey::Recovery(CLASSIFY_SLOT),
    ];
    let registrations = [(DRAIN_SLOT, Gives::Drain), (CLASSIFY_SLOT, Gives::Outcome)];
    let mut proof_by_binding = Vec::new();
    for bound in [false, true] {
        let natives = if bound { registrations.as_slice() } else { &[] };
        let fx = Fixture::new(RECOVERY_ORDER, natives, RunMode::Standalone);
        let owners = OwnerSnapshot::resolve(
            &[OwnerRow {
                keys: KEYS,
                family: FAMILY,
                cut: |_| true,
            }],
            &[ActivationEntry {
                family: &BarrierFamily,
                backend: RouteBackend::Native,
            }],
            &fx.ctx,
        )
        .expect("valid synthetic barrier ownership row");
        fx.driver.install_owners(Arc::new(owners));

        let sent = if bound {
            order_without(&[DRAIN, CLASSIFY])
        } else {
            order_without(&[DRAIN, CLASSIFY, WAKE, COMPLETION, CRON])
        };
        let mut channel = fx.channel(replies(&sent, [(READY, ready(bound))]));
        let row = FakeRow::default();
        let mut session = WorkerSession::new(GENERATION).expect("nonzero test generation");
        let result = fx
            .driver
            .run_order(&mut channel, &mut session, first_round(), PHASES_MS, &row)
            .await;
        let reached = fx.progress.current();
        assert_eq!(ops(&channel), sent);
        assert_eq!(row.count("ready"), if bound { 1 } else { 0 });
        assert_eq!(reached.succeeded.contains(&DRAIN_SLOT), bound);
        assert_eq!(reached.succeeded.contains(&CLASSIFY_SLOT), bound);
        if bound {
            assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
            assert_eq!(fx.probe(DRAIN_SLOT).calls(), 1);
            assert_eq!(fx.probe(CLASSIFY_SLOT).calls(), 1);
        } else {
            assert_eq!(incomplete_step(&result), Some("hook_inbox_drain"));
            assert_eq!(reached.failed, [DRAIN_SLOT]);
            assert!(fx.probes.is_empty());
        }
        proof_by_binding.push(KEYS.map(|key| session.proved_owner_skip(key)));
    }
    assert_eq!(proof_by_binding, [[false, false], [true, true]]);
}

#[tokio::test]
async fn a_native_drain_feeds_the_python_classification() {
    let fx = Fixture::new(
        RECOVERY_ORDER,
        &[(RecoverySlot::HookInboxDrain, Gives::Drain)],
        RunMode::Standalone,
    );
    let row = FakeRow::default();
    let sent = order_without(&[DRAIN]);
    let mut channel = fx.channel(replies(&sent, []));
    fx.run(&mut channel, first_round(), &row).await.ok();
    assert_eq!(ops(&channel), sent);
    assert_eq!(params(&channel, CLASSIFY), Some(drain_params()));
}

#[tokio::test]
async fn unfilled_and_reserved_slots_are_skipped_and_published() {
    let barrier = [
        RecoverySlot::HookInboxDrain,
        RecoverySlot::HookBarrierClassification,
        RecoverySlot::RecoveryReady,
    ];
    // A no-work slot succeeds with no call, so it is not one of the skipped slots here.
    let unfilled: Vec<RecoverySlot> = RECOVERY_ORDER
        .iter()
        .filter(|entry| {
            entry.python_op.is_none() && !entry.slot.pre_spawn() && !has_no_work(entry.slot)
        })
        .map(|entry| entry.slot)
        .collect();
    for slot in unfilled {
        let mut slots = barrier.to_vec();
        slots.push(slot);
        let fx = Fixture::new(order_of(&slots), &[], RunMode::Standalone);
        let row = FakeRow::default();
        let mut channel = fx.channel([drain_reply(), clean(), ready(true)]);
        fx.run(&mut channel, first_round(), &row).await.ok();
        assert_eq!(ops(&channel), [DRAIN, CLASSIFY, READY], "{slot:?}");
        // The request right after the slot shows the slot as the spawn's position.
        let next = usize::from(slot > RecoverySlot::HookBarrierClassification) * 2;
        assert_eq!(
            channel.seen.get(next).and_then(|reached| reached.last),
            Some(slot),
            "{slot:?} is published before the next slot runs"
        );
        assert_eq!(fx.progress.current().succeeded, barrier, "{slot:?}");
    }

    let fx = Fixture::new(
        order_of(&[
            RecoverySlot::PendingInteractionExpire,
            RecoverySlot::HookInboxDrain,
            RecoverySlot::HookBarrierClassification,
            RecoverySlot::RecoveryReady,
        ]),
        &[],
        RunMode::Standalone,
    );
    let row = FakeRow::default();
    let mut channel = fx.channel([drain_reply(), clean(), ready(true)]);
    fx.run(&mut channel, first_round(), &row).await.ok();
    assert_eq!(ops(&channel), [DRAIN, CLASSIFY, READY]);
    assert_eq!(
        channel.seen.first().map(|reached| reached.last),
        Some(None),
        "the worker order does not publish the pre-spawn slot"
    );
}

#[tokio::test]
async fn empty_memory_projection_repair_preserves_worker_startup() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let mut channel = fx.channel(replies(&CLEAN_ORDER_OPS, []));
    let result = fx.run(&mut channel, first_round(), &row).await;

    assert_eq!(ops(&channel), CLEAN_ORDER_OPS);
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
    assert_eq!(row.count("ready"), 1, "startup readiness is unchanged");
    let reached = fx.progress.current();
    assert!(reached.complete);
    assert_eq!(reached.last, Some(RecoverySlot::RecoveryReady));
    assert!(
        !reached
            .succeeded
            .contains(&RecoverySlot::MemoryProjectionRepair)
    );
    assert_eq!(
        channel.seen.last().and_then(|reached| reached.last),
        Some(RecoverySlot::MemoryProjectionRepair),
        "the empty repair slot must advance directly to the existing readiness call"
    );
}

#[tokio::test]
async fn a_pre_spawn_registration_is_not_run_in_the_worker_order() {
    let fx = Fixture::new(
        RECOVERY_ORDER,
        &[(RecoverySlot::PendingInteractionExpire, Gives::Done)],
        RunMode::Standalone,
    );
    let row = FakeRow::default();
    for n in 1..=3 {
        let mut channel = fx.channel(replies(&CLEAN_ORDER_OPS, []));
        fx.run(&mut channel, respawn_round(n), &row).await.ok();
        assert_eq!(ops(&channel), CLEAN_ORDER_OPS, "order {n} runs");
        assert!(
            channel
                .seen
                .iter()
                .chain([&fx.progress.current()])
                .all(|reached| reached.last != Some(RecoverySlot::PendingInteractionExpire)),
            "order {n} publishes no pre-spawn slot"
        );
        assert!(fx.progress.current().complete, "order {n} completes");
    }
    assert_eq!(fx.probe(RecoverySlot::PendingInteractionExpire).calls(), 0);
}

/// Runs the compiled order in `mode` with natives in hub-only, node-only and unrestricted slots.
async fn mode_fixture(mode: RunMode) -> Fixture {
    let fx = Fixture::new(
        RECOVERY_ORDER,
        &[
            (RecoverySlot::CommunicationsStart, Gives::Done),
            (RecoverySlot::CoreServices, Gives::Done),
            (RecoverySlot::NodeMachineLocalLifecycle, Gives::Done),
            (RecoverySlot::SandboxReaping, Gives::Done),
        ],
        mode,
    );
    let row = FakeRow::default();
    // The communications slot's native runs in place of its op outside node mode.
    let sent = if mode == RunMode::Node {
        order_without(&[COMMUNICATIONS, SANDBOX, CRON, PIPELINE])
    } else {
        order_without(&[COMMUNICATIONS, SANDBOX])
    };
    let mut channel = fx.channel(replies(&sent, []));
    let result = fx.run(&mut channel, first_round(), &row).await;
    assert_eq!(ops(&channel), sent, "{mode:?}");
    assert_eq!(
        result.ok(),
        Some(OrderReport { failed: vec![] }),
        "{mode:?}"
    );
    fx
}

fn mode_calls(fx: &Fixture) -> [usize; 4] {
    [
        RecoverySlot::CommunicationsStart,
        RecoverySlot::CoreServices,
        RecoverySlot::NodeMachineLocalLifecycle,
        RecoverySlot::SandboxReaping,
    ]
    .map(|slot| fx.probe(slot).calls())
}

#[tokio::test]
async fn node_mode_skips_hub_only_slots() {
    let fx = mode_fixture(RunMode::Node).await;
    assert_eq!(mode_calls(&fx), [0, 0, 1, 1]);
}

#[tokio::test]
async fn standalone_mode_skips_node_only_slots() {
    let fx = mode_fixture(RunMode::Standalone).await;
    assert_eq!(mode_calls(&fx), [1, 1, 0, 1]);
}

#[tokio::test]
async fn hub_mode_runs_hub_only_slots() {
    let fx = mode_fixture(RunMode::Hub).await;
    assert_eq!(mode_calls(&fx), [1, 1, 0, 1]);
}

#[tokio::test]
async fn drain_runs_after_its_prerequisite_slots() {
    let prerequisites = [
        RecoverySlot::FeedbackOrphanMark,
        RecoverySlot::MemoryDreamReconcile,
        RecoverySlot::WorktreeDeleteRecovery,
        RecoverySlot::CommunicationsStart,
    ];
    let natives = prerequisites.map(|slot| (slot, Gives::Done));
    let fx = Fixture::new(RECOVERY_ORDER, &natives, RunMode::Hub);
    let row = FakeRow::default();
    let sent = order_without(&[FEEDBACK, DREAM, WORKTREE, COMMUNICATIONS]);
    let mut channel = fx.channel(replies(&sent, []));
    fx.run(&mut channel, first_round(), &row).await.ok();
    let mut expected: Vec<String> = prerequisites.into_iter().map(native_event).collect();
    expected.extend(sent.into_iter().map(op_event));
    assert_eq!(fx.events.list(), expected);
}

// An incomplete barrier.

#[tokio::test]
async fn an_incomplete_barrier_ends_the_attempt_after_every_slot_ran() {
    let natives = [
        (RecoverySlot::WorktreeDeleteRecovery, Gives::Done),
        (RecoverySlot::RestartSessionReconciliation, Gives::Done),
        (RecoverySlot::SandboxReaping, Gives::Done),
    ];
    let cases = [
        (
            (CLASSIFY, lookup_failed()),
            "hook_barrier_classification",
            vec![DRAIN, CLASSIFY],
        ),
        ((DRAIN, Answer::OpFailed), "hook_inbox_drain", vec![DRAIN]),
    ];
    for (barrier, step, barrier_ops) in cases {
        let fx = Fixture::new(RECOVERY_ORDER, &natives, RunMode::Standalone);
        let row = FakeRow::default();
        let mut sent = incomplete_order(!barrier_ops.contains(&CLASSIFY));
        sent.retain(|op| ![WORKTREE, SESSION, SANDBOX].contains(op));
        let mut channel = fx.channel(replies(&sent, [barrier, (READY, ready(false))]));
        let result = fx.run(&mut channel, first_round(), &row).await;
        let mut expected = vec![
            op_event(FEEDBACK),
            op_event(DREAM),
            native_event(RecoverySlot::WorktreeDeleteRecovery),
            op_event(COMMUNICATIONS),
        ];
        expected.extend(barrier_ops.into_iter().map(op_event));
        expected.extend([
            native_event(RecoverySlot::RestartSessionReconciliation),
            op_event(HANDOFF),
            op_event(AGENT_RUN),
            native_event(RecoverySlot::SandboxReaping),
            op_event(MONITOR),
            op_event(PIPELINE),
            op_event(READY),
        ]);
        assert_eq!(fx.events.list(), expected, "{step}");
        for slot in [
            RecoverySlot::RestartSessionReconciliation,
            RecoverySlot::SandboxReaping,
        ] {
            assert_eq!(
                fx.probe(slot)
                    .last_seen()
                    .and_then(|seen| seen.barrier_complete),
                Some(false),
                "{step}: {slot:?}"
            );
        }
        assert_eq!(failed_steps(&channel), Some(json!([step])));
        assert_eq!(row.count("ready"), 0, "{step}: {:?}", row.calls());
        assert!(fx.progress.current().complete, "{step}");
        assert_eq!(incomplete_step(&result), Some(step), "{result:?}");
    }

    let fx = Fixture::new(RECOVERY_ORDER, &natives, RunMode::Standalone);
    let row = FakeRow::default();
    let sent = order_without(&[WORKTREE, SESSION, SANDBOX]);
    let mut channel = fx.channel(replies(&sent, []));
    let result = fx.run(&mut channel, first_round(), &row).await;
    assert_eq!(ops(&channel), sent);
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
}

fn withheld(slot: RecoverySlot) -> String {
    format!(
        "recovery step {} withheld: the hook replay barrier is incomplete",
        slot.name()
    )
}

#[tokio::test]
async fn an_incomplete_barrier_withholds_the_wake_delivering_slots() {
    let natives = [
        (RecoverySlot::WakeReplayOpen, Gives::Done),
        (RecoverySlot::CompletionSubscriberRecovery, Gives::Done),
        (RecoverySlot::SandboxReaping, Gives::Done),
    ];
    let wake_slots = [
        RecoverySlot::WakeReplayOpen,
        RecoverySlot::CompletionSubscriberRecovery,
    ];
    let cases = [
        (
            (CLASSIFY, lookup_failed()),
            false,
            "hook_barrier_classification",
        ),
        ((DRAIN, Answer::OpFailed), true, "hook_inbox_drain"),
    ];
    for (barrier, drain_failed, step) in cases {
        let fx = Fixture::new(RECOVERY_ORDER, &natives, RunMode::Standalone);
        let row = FakeRow::default();
        let mut sent = incomplete_order(drain_failed);
        sent.retain(|op| *op != SANDBOX);
        let mut channel = fx.channel(replies(&sent, [barrier, (READY, ready(false))]));
        let (result, warnings) = capturing(fx.run(&mut channel, first_round(), &row)).await;
        assert_eq!(
            fx.probe(RecoverySlot::SandboxReaping)
                .last_seen()
                .map(|seen| seen.barrier_complete),
            Some(Some(false)),
            "{step}: the control slot runs"
        );
        assert_eq!(failed_steps(&channel), Some(json!([step])));
        let reached = fx.progress.current();
        assert_eq!(reached.last, Some(RecoverySlot::RecoveryReady), "{step}");
        for slot in wake_slots {
            assert_eq!(fx.probe(slot).calls(), 0, "{step}: {slot:?} is withheld");
            assert!(
                !reached.succeeded.contains(&slot) && !reached.failed.contains(&slot),
                "{step}: {slot:?} is only published: {reached:?}"
            );
            assert!(warnings.contains(&withheld(slot)), "{step}: {warnings:?}");
        }
        assert_eq!(incomplete_step(&result), Some(step), "{result:?}");
    }

    let fx = Fixture::new(RECOVERY_ORDER, &natives, RunMode::Standalone);
    let row = FakeRow::default();
    let sent = order_without(&[WAKE, SANDBOX, COMPLETION]);
    let mut channel = fx.channel(replies(&sent, []));
    let (result, warnings) = capturing(fx.run(&mut channel, first_round(), &row)).await;
    assert_eq!(ops(&channel), sent);
    let reached = fx.progress.current();
    for slot in wake_slots {
        assert_eq!(
            fx.probe(slot).last_seen().map(|seen| seen.barrier_complete),
            Some(Some(true)),
            "{slot:?} runs after a complete barrier"
        );
        assert_eq!(fx.probe(slot).calls(), 1, "{slot:?}");
        assert!(reached.succeeded.contains(&slot), "{slot:?}: {reached:?}");
    }
    assert!(
        !warnings.iter().any(|line| line.contains("withheld")),
        "{warnings:?}"
    );
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
}

// The session, handoff and wake slots.

/// The session op's reply: the ids it idled.
fn idled(ids: &[&str]) -> Answer {
    Answer::Result(json!(ids))
}

/// The reply of an op that returns nothing.
fn nothing() -> Answer {
    Answer::Result(Value::Null)
}

/// A classification reply that queued run `r1`, whose child session `c1` it excluded.
fn queued_child() -> Answer {
    Answer::Result(json!({
        "settled": false,
        "session_recovery_safe": true,
        "excluded_session_ids": ["c1"],
        "queued_run_ids": ["r1"],
        "queued_session_ids": ["c1"],
    }))
}

/// The session request's params.
fn session_request(horizon: i64, excluded: &[&str], recovery_safe: bool) -> Value {
    json!({
        "restart_horizon_ms": horizon,
        "excluded_session_ids": excluded,
        "recovery_safe": recovery_safe,
    })
}

/// The handoff request's params.
fn handoff_request(barrier_complete: bool, held: &[&str]) -> Value {
    json!({ "barrier_complete": barrier_complete, "held_session_ids": held })
}

/// The wake request's params.
fn wake_request(held: &[&str]) -> Value {
    json!({ "held_session_ids": held })
}

/// The two failed barriers, as scripts that answer every request the order sends: a failed
/// drain and a failed classification, each with the step that ends the attempt and the
/// requests it sends.
fn failed_barriers() -> [(Vec<Answer>, &'static str, Vec<&'static str>); 2] {
    let drain_failed = incomplete_order(true);
    let classification_failed = incomplete_order(false);
    [
        (
            replies(
                &drain_failed,
                [(DRAIN, Answer::OpFailed), (READY, ready(false))],
            ),
            "hook_inbox_drain",
            drain_failed,
        ),
        (
            replies(
                &classification_failed,
                [(CLASSIFY, Answer::OpFailed), (READY, ready(false))],
            ),
            "hook_barrier_classification",
            classification_failed,
        ),
    ]
}

#[test]
fn session_params_send_recovery_safe_only_when_the_barrier_is_complete() {
    let horizon = 4_242;
    let safe = BarrierOutcome {
        settled: false,
        session_recovery_safe: true,
        excluded_session_ids: vec!["s1".to_owned()],
        queued_run_ids: Vec::new(),
        queued_session_ids: Vec::new(),
    };
    assert_eq!(
        session_params(&safe, Some(true), horizon),
        session_request(horizon, &["s1"], true),
        "a safe outcome of a complete barrier"
    );
    for complete in [Some(false), None] {
        assert_eq!(
            session_params(&safe, complete, horizon),
            session_request(horizon, &["s1"], false),
            "a safe outcome with completeness {complete:?}"
        );
    }
    let unsafe_outcome = BarrierOutcome {
        session_recovery_safe: false,
        ..safe
    };
    assert_eq!(
        session_params(&unsafe_outcome, Some(true), horizon),
        session_request(horizon, &["s1"], false),
        "an unsafe outcome of a complete barrier"
    );
}

#[test]
fn hold_params_carry_the_predicate_and_the_queued_children() {
    let queued = ["c1".to_owned()];
    assert_eq!(hold_params(Some(true), &[]), handoff_request(true, &[]));
    assert_eq!(
        hold_params(Some(true), &queued),
        handoff_request(true, &["c1"])
    );
    assert_eq!(
        hold_params(Some(false), &queued),
        handoff_request(false, &[]),
        "an incomplete barrier holds no queued child"
    );
    assert_eq!(hold_params(None, &[]), handoff_request(false, &[]));
}

#[test]
fn queued_hold_params_name_the_queued_children() {
    assert_eq!(queued_hold_params(&[]), wake_request(&[]));
    let wake = queued_hold_params(&["c1".to_owned()]);
    assert_eq!(wake, wake_request(&["c1"]));
    assert!(
        wake.get("barrier_complete").is_none(),
        "the wake request takes no barrier predicate: {wake}"
    );
}

#[tokio::test]
async fn session_step_receives_the_outcome_fields_and_the_horizon() {
    for (round, horizon) in [(first_round(), BIND_MS), (respawn_round(2), PHASES_MS)] {
        let fx = Fixture::compiled();
        let row = FakeRow::default();
        let mut channel = fx.channel(replies(
            &CLEAN_ORDER_OPS,
            [(CLASSIFY, classified(false, true, &["s1"]))],
        ));
        let result = fx.run(&mut channel, round, &row).await;
        assert_eq!(
            params(&channel, SESSION),
            Some(session_request(horizon, &["s1"], true)),
            "{round:?}"
        );
        assert_eq!(
            params(&channel, SESSION).map(|session| session["restart_horizon_ms"].clone()),
            drained_horizon(&channel),
            "{round:?}: the session step takes the drain's horizon"
        );
        assert_eq!(
            result.ok(),
            Some(OrderReport { failed: vec![] }),
            "{round:?}"
        );
    }
}

#[tokio::test]
async fn a_settled_barrier_sends_recovery_safe_true() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let mut channel = fx.channel(replies(&CLEAN_ORDER_OPS, []));
    let result = fx.run(&mut channel, first_round(), &row).await;
    assert_eq!(
        params(&channel, SESSION),
        Some(session_request(BIND_MS, &[], true))
    );
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
}

#[tokio::test]
async fn a_native_classification_feeds_the_python_session_step() {
    let fx = Fixture::new(
        RECOVERY_ORDER,
        &[(RecoverySlot::HookBarrierClassification, Gives::Outcome)],
        RunMode::Standalone,
    );
    let row = FakeRow::default();
    let mut channel = fx.channel(replies(&order_without(&[CLASSIFY]), []));
    let result = fx.run(&mut channel, first_round(), &row).await;
    assert_eq!(
        params(&channel, SESSION),
        Some(session_request(BIND_MS, &[], true)),
        "the native outcome reaches the Python session step"
    );
    assert_eq!(fx.probe(RecoverySlot::HookBarrierClassification).calls(), 1);
    assert_eq!(
        params(&channel, CLASSIFY),
        None,
        "no classification request"
    );
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
}

#[tokio::test]
async fn a_failed_barrier_sends_the_session_step_recovery_safe_false_and_no_exclusions() {
    for (answers, step, _) in failed_barriers() {
        let fx = Fixture::compiled();
        let row = FakeRow::default();
        let mut channel = fx.channel(answers);
        let result = fx.run(&mut channel, first_round(), &row).await;
        assert_eq!(
            params(&channel, SESSION),
            Some(session_request(BIND_MS, &[], false)),
            "{step}"
        );
        assert_eq!(
            ops(&channel).last().map(String::as_str),
            Some(READY),
            "{step}"
        );
        assert_eq!(incomplete_step(&result), Some(step), "{step}: {result:?}");
    }
}

#[tokio::test]
async fn an_op_failed_session_step_still_runs_the_handoff_and_wake_slots() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let mut channel = fx.channel(replies(
        &CLEAN_ORDER_OPS,
        [(SESSION, Answer::OpFailed), (READY, ready(false))],
    ));
    let result = fx.run(&mut channel, first_round(), &row).await;
    assert_eq!(ops(&channel), CLEAN_ORDER_OPS);
    assert_eq!(
        failed_steps(&channel),
        Some(json!(["restart_session_reconciliation"]))
    );
    assert_eq!(
        result.ok(),
        Some(OrderReport {
            failed: vec![RecoverySlot::RestartSessionReconciliation],
        })
    );
    assert_eq!(row.count("ready"), 0, "{:?}", row.calls());
}

#[tokio::test]
async fn a_failed_barrier_sends_the_handoff_op_barrier_complete_false_and_withholds_the_wake_op() {
    for (answers, step, expected) in failed_barriers() {
        let fx = Fixture::compiled();
        let row = FakeRow::default();
        let mut channel = fx.channel(answers);
        let result = fx.run(&mut channel, first_round(), &row).await;
        assert_eq!(
            params(&channel, HANDOFF),
            Some(handoff_request(false, &[])),
            "{step}"
        );
        assert!(
            !expected.contains(&WAKE),
            "{step}: the expected requests hold no wake request"
        );
        assert_eq!(ops(&channel), expected, "{step}: no wake request is sent");
        let reached = fx.progress.current();
        assert!(
            !reached.succeeded.contains(&RecoverySlot::WakeReplayOpen)
                && !reached.failed.contains(&RecoverySlot::WakeReplayOpen),
            "{step}: the wake slot is withheld: {reached:?}"
        );
        assert_eq!(incomplete_step(&result), Some(step), "{step}: {result:?}");
    }
}

#[tokio::test]
async fn a_lookup_failure_sends_the_handoff_op_barrier_complete_false_and_withholds_the_wake_op() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let sent = incomplete_order(false);
    let mut channel = fx.channel(replies(
        &sent,
        [
            (CLASSIFY, classified(false, false, &["s1"])),
            (READY, ready(false)),
        ],
    ));
    let result = fx.run(&mut channel, first_round(), &row).await;
    assert_eq!(
        params(&channel, HANDOFF),
        Some(handoff_request(false, &[])),
        "a returned classification whose lookup failed"
    );
    assert_eq!(ops(&channel), sent);
    assert_eq!(
        params(&channel, SESSION),
        Some(session_request(BIND_MS, &["s1"], false))
    );
    assert_eq!(
        incomplete_step(&result),
        Some("hook_barrier_classification"),
        "{result:?}"
    );
}

#[tokio::test]
async fn a_queued_run_sends_the_session_step_recovery_safe_true_with_its_child_excluded() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let mut channel = fx.channel(replies(&CLEAN_ORDER_OPS, [(CLASSIFY, queued_child())]));
    let result = fx.run(&mut channel, first_round(), &row).await;
    assert_eq!(
        params(&channel, SESSION),
        Some(session_request(BIND_MS, &["c1"], true))
    );
    assert_eq!(
        params(&channel, HANDOFF),
        Some(handoff_request(true, &["c1"]))
    );
    assert_eq!(params(&channel, WAKE), Some(wake_request(&["c1"])));
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
}

#[tokio::test]
async fn a_complete_classification_sends_the_handoff_op_barrier_complete_true_and_invokes_the_wake_op()
 {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let mut channel = fx.channel(replies(
        &CLEAN_ORDER_OPS,
        [(CLASSIFY, classified(false, true, &["s1"]))],
    ));
    let result = fx.run(&mut channel, first_round(), &row).await;
    assert_eq!(params(&channel, HANDOFF), Some(handoff_request(true, &[])));
    assert_eq!(params(&channel, WAKE), Some(wake_request(&[])));
    let sent = ops(&channel);
    let position = |op: &str| sent.iter().position(|sent_op| sent_op == op);
    assert!(
        position(HANDOFF) < position(WAKE),
        "the handoff request precedes the wake request: {sent:?}"
    );
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
}

#[tokio::test]
async fn handoff_and_wake_run_in_order_after_the_session_step() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let mut channel = fx.channel(replies(&CLEAN_ORDER_OPS, [(SESSION, idled(&["s2"]))]));
    let result = fx.run(&mut channel, first_round(), &row).await;
    assert_eq!(ops(&channel), CLEAN_ORDER_OPS);
    let succeeded = fx.progress.current().succeeded;
    for slot in [
        RecoverySlot::RestartSessionReconciliation,
        RecoverySlot::DeadHandoffResume,
        RecoverySlot::WakeReplayOpen,
    ] {
        assert!(succeeded.contains(&slot), "{slot:?}: {succeeded:?}");
    }
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
    assert_eq!(row.count("ready"), 1, "{:?}", row.calls());
}

// The construction, agent-run, sandbox, completion, monitor and pipeline slots.

const FEEDBACK: &str = "recovery.feedback_orphan_mark";
const DREAM: &str = "recovery.memory_dream_reconcile";
const WORKTREE: &str = "recovery.worktree_delete_recovery";
const AGENT_RUN: &str = "recovery.agent_run_reconciliation";
const SANDBOX: &str = "recovery.sandbox_reaping";
const COMPLETION: &str = "recovery.completion_subscriber_recovery";
const MONITOR: &str = "recovery.agent_lifecycle_monitor";
const PIPELINE: &str = "recovery.pipeline_recovery";
const COMMUNICATIONS: &str = "services.communications_start";
/// The cron slot's op, sent only past a complete barrier and a succeeded agent run step.
const CRON: &str = super::cron::CRON_RECONCILE_OP;
/// The two record names the worker's tracker reports for the row.
const MONITOR_STEP: &str = "Agent lifecycle monitor";
const PIPELINE_STEP: &str = "Pipeline recovery";
/// The error text of the monitor's and the pipeline step's skip records.
const SKIPPED: &str = "skipped: the hook replay barrier is incomplete";
/// Every request of a clean order over the compiled table in a hub-capable mode, in order.
const CLEAN_ORDER_OPS: [&str; 16] = [
    FEEDBACK,
    DREAM,
    WORKTREE,
    COMMUNICATIONS,
    DRAIN,
    CLASSIFY,
    SESSION,
    HANDOFF,
    WAKE,
    AGENT_RUN,
    SANDBOX,
    COMPLETION,
    MONITOR,
    CRON,
    PIPELINE,
    READY,
];

/// The cron op's reply: an output that linked, held and interrupted nothing.
fn cron_output() -> Answer {
    Answer::Result(json!({
        "_type": "CronReconcileOutput",
        "linked": 0,
        "held": [],
        "interrupted": 0,
        "requeued": 0,
    }))
}

/// The reply of an op that returns a count.
fn count(n: u64) -> Answer {
    Answer::Result(json!(n))
}

/// A monitor or pipeline reply: the tracker's completed names and its `[name, text]` errors.
fn step_records(completed: &[&str], errors: &[(&str, &str)]) -> Answer {
    let errors: Vec<Value> = errors
        .iter()
        .map(|(name, text)| json!([name, text]))
        .collect();
    Answer::Result(json!({ "completed": completed, "errors": errors }))
}

/// The requests of a clean order without `skipped`, in order.
fn order_without(skipped: &[&str]) -> Vec<&'static str> {
    CLEAN_ORDER_OPS
        .into_iter()
        .filter(|op| !skipped.contains(op))
        .collect()
}

/// The requests of an order whose barrier is incomplete: the wake, completion and cron
/// requests are withheld, and the classification is not sent when the drain failed.
fn incomplete_order(drain_failed: bool) -> Vec<&'static str> {
    if drain_failed {
        order_without(&[CLASSIFY, WAKE, COMPLETION, CRON])
    } else {
        order_without(&[WAKE, COMPLETION, CRON])
    }
}

/// What the scripted worker answers to `op` unless a test says otherwise: each step returns,
/// the classification completes the barrier, the monitor and pipeline steps record nothing,
/// and the readiness op sets the flag.
fn default_reply(op: &str) -> Answer {
    match op {
        DREAM | SESSION => idled(&[]),
        DRAIN => drain_reply(),
        CLASSIFY => clean(),
        MONITOR | PIPELINE => step_records(&[], &[]),
        READY => ready(true),
        FEEDBACK | AGENT_RUN | SANDBOX | COMPLETION => count(0),
        CRON => cron_output(),
        _ => nothing(),
    }
}

/// One reply per request of `ops`, in order: the first override that names the op, or else
/// its default reply.
fn replies<'a>(
    ops: &[&str],
    overrides: impl IntoIterator<Item = (&'a str, Answer)>,
) -> Vec<Answer> {
    let mut overrides: Vec<(&str, Option<Answer>)> = overrides
        .into_iter()
        .map(|(op, answer)| (op, Some(answer)))
        .collect();
    ops.iter()
        .map(|op| {
            overrides
                .iter_mut()
                .find(|(named, answer)| named == op && answer.is_some())
                .and_then(|(_, answer)| answer.take())
                .unwrap_or_else(|| default_reply(op))
        })
        .collect()
}

/// One order's replies over the compiled table, which the script answers in request order.
struct Replies {
    /// The drain's reply, then the classification's when the drain returned.
    barrier: Vec<Answer>,
    /// Whether the barrier is complete. The wake and completion steps are withheld, and so
    /// take no reply, when it is not.
    complete: bool,
    /// `None` when the mode skips the communications slot.
    communications: Option<Answer>,
    sandbox: Answer,
    monitor: Answer,
    /// `None` when the mode skips the pipeline slot.
    pipeline: Option<Answer>,
    ready: Answer,
}

impl Replies {
    /// A complete barrier whose classification answers `classification`; every later step
    /// returns, and the readiness op sets the flag.
    fn complete(classification: Answer) -> Self {
        Self {
            barrier: vec![drain_reply(), classification],
            complete: true,
            communications: Some(nothing()),
            sandbox: count(0),
            monitor: step_records(&[MONITOR_STEP], &[]),
            pipeline: Some(step_records(&[PIPELINE_STEP], &[])),
            ready: ready(true),
        }
    }

    /// An incomplete barrier from `barrier`; the monitor and pipeline ops return their skip
    /// records, and the readiness op sets no flag.
    fn incomplete(barrier: Vec<Answer>) -> Self {
        Self {
            barrier,
            complete: false,
            communications: Some(nothing()),
            sandbox: count(0),
            monitor: step_records(&[], &[(MONITOR_STEP, SKIPPED)]),
            pipeline: Some(step_records(&[], &[(PIPELINE_STEP, SKIPPED)])),
            ready: ready(false),
        }
    }

    fn answers(self) -> Vec<Answer> {
        // The feedback mark's count, the dream reconcile's ids and the worktree task's null,
        // then the communications start's null.
        let mut answers = vec![count(0), Answer::Result(json!([])), nothing()];
        answers.extend(self.communications);
        answers.extend(self.barrier);
        answers.extend([idled(&[]), nothing()]);
        if self.complete {
            answers.push(nothing());
        }
        answers.extend([count(0), self.sandbox]);
        if self.complete {
            answers.push(count(0));
        }
        answers.push(self.monitor);
        // The cron op is hub-only, like the pipeline step, and runs only past a complete
        // barrier.
        if self.complete && self.pipeline.is_some() {
            answers.push(cron_output());
        }
        answers.extend(self.pipeline);
        answers.push(self.ready);
        answers
    }
}

/// The two barriers whose slot failed: an `op_failed` drain and an `op_failed`
/// classification, each with the step that ends the attempt.
fn failed_slot_barriers() -> [(Vec<Answer>, &'static str); 2] {
    [
        (vec![Answer::OpFailed], "hook_inbox_drain"),
        (
            vec![drain_reply(), Answer::OpFailed],
            "hook_barrier_classification",
        ),
    ]
}

/// The three incomplete barriers: the two failed slots and a returned lookup failure.
fn incomplete_barriers() -> [(Vec<Answer>, &'static str); 3] {
    let [drain, classification] = failed_slot_barriers();
    [
        drain,
        classification,
        (
            vec![drain_reply(), lookup_failed()],
            "hook_barrier_classification",
        ),
    ]
}

/// The agent-run request's params.
fn agent_run_request(run_ids: Value, excluded: &[&str]) -> Value {
    json!({ "run_ids": run_ids, "excluded_run_ids": excluded })
}

/// The monitor request's params.
fn monitor_request(barrier_complete: bool) -> Value {
    json!({ "barrier_complete": barrier_complete })
}

/// The pipeline request's params.
fn pipeline_request(barrier_complete: bool, held: &[&str]) -> Value {
    json!({ "barrier_complete": barrier_complete, "held_session_ids": held })
}

/// The row's recovery records, in order.
fn row_records(row: &FakeRow) -> Vec<String> {
    row.calls()
        .into_iter()
        .filter(|call| call.starts_with("record "))
        .collect()
}

/// Runs the compiled order in a standalone start over `replies`.
async fn run_replies(replies: Replies) -> (Fixture, Observed, FakeRow, OrderResult) {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let mut channel = fx.channel(replies.answers());
    let result = fx.run(&mut channel, first_round(), &row).await;
    (fx, channel, row, result)
}

#[tokio::test]
async fn monitor_and_pipeline_records_reach_the_row_with_pythons_names() {
    let (_fx, _channel, row, result) = run_replies(Replies::complete(clean())).await;
    assert_eq!(
        row_records(&row),
        [
            format!("record {MONITOR_STEP} completed"),
            format!("record {PIPELINE_STEP} completed"),
        ],
        "{:?}",
        row.calls()
    );
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
}

#[tokio::test]
async fn a_suffixed_pipeline_record_is_recorded_under_the_base_name() {
    let mut replies = Replies::complete(clean());
    replies.pipeline = Some(step_records(
        &[],
        &[("Pipeline recovery (p1)", "boom"), ("probe step", "boom")],
    ));
    let (_fx, _channel, row, _result) = run_replies(replies).await;
    assert_eq!(
        row_records(&row),
        [
            format!("record {MONITOR_STEP} completed"),
            format!("record {PIPELINE_STEP} failed"),
            format!("record {UNNAMED_STEP} failed"),
        ],
        "a project's pipeline record takes the base name, and an unknown name is unnamed: {:?}",
        row.calls()
    );
}

/// A communications start failure reaches the row as its declared id. A null reply, which an
/// older worker sends for every outcome, records nothing, and an undeclared id, a non-string
/// or a non-list `errors` is ignored; none of them fails the slot.
#[tokio::test]
async fn a_communications_start_failure_reaches_the_row_as_its_declared_id() {
    let clean_records = [
        format!("record {MONITOR_STEP} completed"),
        format!("record {PIPELINE_STEP} completed"),
    ];
    let mut replies = Replies::complete(clean());
    replies.communications = Some(Answer::Result(
        json!({"errors": ["communications", "probe id", 7, "communications"]}),
    ));
    let (_fx, _channel, row, result) = run_replies(replies).await;
    let mut expected = vec!["record communications failed".to_owned()];
    expected.extend(clean_records.iter().cloned());
    assert_eq!(row_records(&row), expected, "{:?}", row.calls());
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));

    for reply in [
        Value::Null,
        json!({"errors": "communications"}),
        json!({"errors": [{"id": "communications"}]}),
        json!({"errors": ["mcp_servers_typo"]}),
    ] {
        let mut replies = Replies::complete(clean());
        replies.communications = Some(Answer::Result(reply.clone()));
        let (_fx, _channel, row, result) = run_replies(replies).await;
        assert_eq!(
            row_records(&row),
            clean_records,
            "{reply}: {:?}",
            row.calls()
        );
        assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }), "{reply}");
    }
}

#[tokio::test]
async fn a_settled_barrier_sends_the_agent_run_step_null() {
    let (_fx, channel, _row, result) = run_replies(Replies::complete(clean())).await;
    assert_eq!(
        params(&channel, AGENT_RUN),
        Some(agent_run_request(Value::Null, &[]))
    );
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
}

#[tokio::test]
async fn a_failed_barrier_sends_the_agent_run_step_an_empty_id_list() {
    for (barrier, step) in failed_slot_barriers() {
        let (_fx, channel, _row, result) = run_replies(Replies::incomplete(barrier)).await;
        assert_eq!(
            params(&channel, AGENT_RUN),
            Some(agent_run_request(json!([]), &[])),
            "{step}"
        );
        assert_eq!(
            ops(&channel).last().map(String::as_str),
            Some(READY),
            "{step}"
        );
        assert_eq!(incomplete_step(&result), Some(step), "{step}: {result:?}");
    }
}

#[tokio::test]
async fn the_same_outcome_payload_after_success_and_after_failure_gives_the_same_barrier_inputs() {
    let orders = [
        (
            "a returned lookup failure",
            vec![drain_reply(), lookup_failed()],
        ),
        (
            "an op_failed classification",
            vec![drain_reply(), Answer::OpFailed],
        ),
    ];
    let mut session_requests = Vec::new();
    for (label, barrier) in orders {
        let (_fx, channel, _row, result) = run_replies(Replies::incomplete(barrier)).await;
        assert_eq!(
            params(&channel, AGENT_RUN),
            Some(agent_run_request(json!([]), &[])),
            "{label}"
        );
        assert_eq!(
            params(&channel, PIPELINE),
            Some(pipeline_request(false, &[])),
            "{label}"
        );
        assert_eq!(
            params(&channel, MONITOR),
            Some(monitor_request(false)),
            "{label}"
        );
        assert!(
            !ops(&channel).iter().any(|op| op == COMPLETION),
            "{label}: no completion request is sent: {:?}",
            ops(&channel)
        );
        assert_eq!(
            failed_steps(&channel),
            Some(json!(["hook_barrier_classification"])),
            "{label}"
        );
        assert_eq!(
            ops(&channel).last().map(String::as_str),
            Some(READY),
            "{label}"
        );
        assert_eq!(
            incomplete_step(&result),
            Some("hook_barrier_classification"),
            "{label}: {result:?}"
        );
        session_requests.push(params(&channel, SESSION));
    }
    assert_eq!(
        session_requests[0], session_requests[1],
        "the session step cannot tell the two barriers apart"
    );
    assert_eq!(
        session_requests[0],
        Some(session_request(BIND_MS, &[], false))
    );
}

#[tokio::test]
async fn a_complete_barrier_sends_the_agent_run_step_null_and_the_consumers_true() {
    let (_fx, channel, _row, result) =
        run_replies(Replies::complete(classified(false, true, &["s1"]))).await;
    assert_eq!(
        params(&channel, AGENT_RUN),
        Some(agent_run_request(Value::Null, &[]))
    );
    assert_eq!(params(&channel, COMPLETION), Some(wake_request(&[])));
    assert_eq!(
        params(&channel, PIPELINE),
        Some(pipeline_request(true, &[]))
    );
    assert_eq!(params(&channel, MONITOR), Some(monitor_request(true)));
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
}

#[tokio::test]
async fn an_unsettled_complete_barrier_sends_the_monitor_barrier_complete_true() {
    let (_fx, channel, _row, result) =
        run_replies(Replies::complete(classified(false, true, &["s1"]))).await;
    assert_eq!(
        params(&channel, MONITOR),
        Some(monitor_request(true)),
        "the monitor's gate is the barrier's completeness alone, never `settled`"
    );
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
}

#[tokio::test]
async fn a_failed_barrier_sends_the_monitor_barrier_complete_false() {
    for (barrier, step) in failed_slot_barriers() {
        let (_fx, channel, _row, result) = run_replies(Replies::incomplete(barrier)).await;
        assert_eq!(
            params(&channel, MONITOR),
            Some(monitor_request(false)),
            "{step}"
        );
        assert_eq!(
            ops(&channel).last().map(String::as_str),
            Some(READY),
            "{step}"
        );
        assert_eq!(incomplete_step(&result), Some(step), "{step}: {result:?}");
    }
}

#[tokio::test]
async fn a_lookup_failure_sends_the_monitor_false_and_the_agent_step_no_runs() {
    let (_fx, channel, _row, result) =
        run_replies(Replies::incomplete(vec![drain_reply(), lookup_failed()])).await;
    assert_eq!(params(&channel, MONITOR), Some(monitor_request(false)));
    assert_eq!(
        params(&channel, AGENT_RUN),
        Some(agent_run_request(json!([]), &[]))
    );
    assert_eq!(
        failed_steps(&channel),
        Some(json!(["hook_barrier_classification"]))
    );
    assert_eq!(ops(&channel).last().map(String::as_str), Some(READY));
    assert_eq!(
        incomplete_step(&result),
        Some("hook_barrier_classification"),
        "{result:?}"
    );
}

#[tokio::test]
async fn a_queued_run_is_excluded_from_the_agent_step_and_its_child_held() {
    let (_fx, channel, _row, result) = run_replies(Replies::complete(queued_child())).await;
    assert_eq!(
        params(&channel, AGENT_RUN),
        Some(agent_run_request(Value::Null, &["r1"]))
    );
    assert_eq!(params(&channel, COMPLETION), Some(wake_request(&["c1"])));
    assert_eq!(
        params(&channel, PIPELINE),
        Some(pipeline_request(true, &["c1"]))
    );
    assert_eq!(params(&channel, MONITOR), Some(monitor_request(true)));
    assert_eq!(failed_steps(&channel), Some(json!([])));
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
}

#[tokio::test]
async fn a_failed_barrier_sends_the_pipeline_op_barrier_complete_false_and_withholds_the_completion_op()
 {
    for (barrier, step) in incomplete_barriers() {
        let (fx, channel, _row, result) = run_replies(Replies::incomplete(barrier)).await;
        assert_eq!(
            params(&channel, PIPELINE),
            Some(pipeline_request(false, &[])),
            "{step}"
        );
        let sent = ops(&channel);
        let sandbox_at = sent.iter().position(|op| op == SANDBOX);
        assert_eq!(
            sandbox_at
                .and_then(|at| sent.get(at + 1))
                .map(String::as_str),
            Some(MONITOR),
            "{step}: the monitor request follows the sandbox request: {sent:?}"
        );
        assert!(
            !sent.iter().any(|op| op == COMPLETION),
            "{step}: no completion request is sent: {sent:?}"
        );
        let reached = fx.progress.current();
        assert!(
            !reached
                .succeeded
                .contains(&RecoverySlot::CompletionSubscriberRecovery)
                && !reached
                    .failed
                    .contains(&RecoverySlot::CompletionSubscriberRecovery),
            "{step}: the completion slot is withheld: {reached:?}"
        );
        assert_eq!(
            sent.last().map(String::as_str),
            Some(READY),
            "{step}: {sent:?}"
        );
        assert_eq!(incomplete_step(&result), Some(step), "{step}: {result:?}");
    }
}

#[tokio::test]
async fn a_skipped_monitor_record_reaches_the_row_as_a_failed_record() {
    let ((_fx, _channel, row, _result), warnings) =
        capturing(run_replies(Replies::incomplete(vec![
            drain_reply(),
            lookup_failed(),
        ])))
        .await;
    assert_eq!(
        row_records(&row),
        [
            format!("record {MONITOR_STEP} failed"),
            format!("record {PIPELINE_STEP} failed"),
        ],
        "{:?}",
        row.calls()
    );
    let logged = format!("recovery record {MONITOR_STEP} failed: {SKIPPED}");
    assert!(warnings.contains(&logged), "{warnings:?}");
}

#[tokio::test]
async fn a_failed_monitor_slot_still_runs_pipeline_recovery() {
    let mut replies = Replies::complete(clean());
    replies.monitor = Answer::OpFailed;
    replies.ready = ready(false);
    let (_fx, channel, _row, result) = run_replies(replies).await;
    assert_eq!(
        failed_steps(&channel),
        Some(json!(["agent_lifecycle_monitor"]))
    );
    assert_eq!(
        params(&channel, PIPELINE),
        Some(pipeline_request(true, &[])),
        "the pipeline slot runs after the failed monitor slot"
    );
    assert_eq!(
        result.ok(),
        Some(OrderReport {
            failed: vec![RecoverySlot::AgentLifecycleMonitor],
        })
    );
}

#[tokio::test]
async fn a_caught_sandbox_failure_continues_to_completion_recovery() {
    let mut replies = Replies::complete(clean());
    replies.sandbox = Answer::OpFailed;
    replies.ready = ready(false);
    let (fx, channel, _row, result) = run_replies(replies).await;
    let sent = ops(&channel);
    let sandbox_at = sent.iter().position(|op| op == SANDBOX);
    assert_eq!(
        sandbox_at
            .and_then(|at| sent.get(at + 1))
            .map(String::as_str),
        Some(COMPLETION),
        "the completion request follows the failed sandbox request: {sent:?}"
    );
    let reached = fx.progress.current();
    assert!(
        reached.failed.contains(&RecoverySlot::SandboxReaping)
            && !reached.succeeded.contains(&RecoverySlot::SandboxReaping),
        "the sandbox failure is recorded: {reached:?}"
    );
    assert_eq!(failed_steps(&channel), Some(json!(["sandbox_reaping"])));
    assert_eq!(
        result.ok(),
        Some(OrderReport {
            failed: vec![RecoverySlot::SandboxReaping],
        })
    );
}

#[tokio::test]
async fn pipeline_recovery_is_skipped_in_node_mode() {
    let fx = Fixture::new(RECOVERY_ORDER, &[], RunMode::Node);
    let row = FakeRow::default();
    let mut replies = Replies::complete(clean());
    replies.communications = None;
    replies.pipeline = None;
    let mut channel = fx.channel(replies.answers());
    let result = fx.run(&mut channel, first_round(), &row).await;
    let expected = order_without(&[COMMUNICATIONS, CRON, PIPELINE]);
    assert_eq!(
        ops(&channel),
        expected,
        "the monitor request is sent, and the communications and the hub-only cron and \
         pipeline requests are not"
    );
    let reached = fx.progress.current();
    assert!(
        !reached.succeeded.contains(&RecoverySlot::PipelineRecovery)
            && !reached.failed.contains(&RecoverySlot::PipelineRecovery),
        "{reached:?}"
    );
    assert_eq!(
        row_records(&row),
        [format!("record {MONITOR_STEP} completed")]
    );
    assert_eq!(result.ok(), Some(OrderReport { failed: vec![] }));
}

// Send and Sync.

/// Returns `value`, which must be `Send + Sync`.
fn assert_send_sync<T: Send + Sync>(value: &T) -> &T {
    value
}

/// Returns `future`, which must be `Send`.
fn assert_send<F: Send>(future: F) -> F {
    future
}

#[test]
fn the_driver_is_send_and_sync() {
    let fx = Fixture::compiled();
    let driver: &RecoveryDriver = assert_send_sync(&fx.driver);
    let elsewhere = std::thread::scope(|scope| scope.spawn(|| driver.round()).join());
    assert_eq!(elsewhere.ok(), Some(driver.round()));
}

#[tokio::test]
async fn the_order_future_is_send() {
    let fx = Fixture::compiled();
    let row = FakeRow::default();
    let row: &dyn RecoveryRow = &row;
    let mut channel = script(replies(&CLEAN_ORDER_OPS, []));
    let mut session = WorkerSession::new(GENERATION).expect("a nonzero generation");
    let order =
        assert_send(
            fx.driver
                .run_order(&mut channel, &mut session, first_round(), PHASES_MS, row),
        );
    let result = order.await;
    assert!(result.is_ok(), "{result:?}");
}

#[tokio::test]
async fn the_reclassification_future_is_send() {
    let fx = Fixture::compiled();
    let mut channel = script([
        Answer::Result(json!(FENCED_IDS)),
        drain_reply(),
        clean(),
        count(1),
    ]);
    let mut session = WorkerSession::new(GENERATION).expect("a nonzero generation");
    let iteration = assert_send(reclassify_fenced_runs(
        &fx.driver,
        &mut channel,
        &mut session,
    ));
    let result = iteration.await;
    assert_eq!(result.expect("the iteration succeeds"), 1);
}

// Once-per-process steps, lease lifetimes and recovery completion.

/// A synthetic family that records, for each recovery completion it is given, the spawn its
/// bound progress had reached.
pub(super) struct Completions {
    progress: OnceLock<RecoveryProgress>,
    spawns: Mutex<Vec<u64>>,
}

impl Completions {
    /// A leaked family and the one native activation entry that holds it.
    pub(super) fn entry() -> (&'static Self, Vec<ActivationEntry<FrontDoorState>>) {
        let family: &'static Self = Box::leak(Box::new(Self {
            progress: OnceLock::new(),
            spawns: Mutex::new(Vec::new()),
        }));
        let entries = vec![ActivationEntry {
            family,
            backend: RouteBackend::Native,
        }];
        (family, entries)
    }

    /// Binds the progress whose spawn each completion records.
    pub(super) fn bind(&self, progress: &RecoveryProgress) {
        assert!(
            self.progress.set(progress.clone()).is_ok(),
            "the family is bound once"
        );
    }

    /// The spawn of each recovery completion, in order.
    pub(super) fn spawns(&self) -> Vec<u64> {
        lock(&self.spawns).clone()
    }
}

impl RouteFamily<FrontDoorState> for Completions {
    fn name(&self) -> &'static str {
        "probe_completion_family"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn recovery_complete<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
    ) -> BoxFut<'a, Result<(), HookError>> {
        let spawn = self
            .progress
            .get()
            .map_or(0, |progress| progress.current().spawn);
        lock(&self.spawns).push(spawn);
        Box::pin(async { Ok(()) })
    }
}

/// A native step that answers its k-th run with its k-th answer, and with its last answer
/// after that.
struct Answers {
    answers: Vec<Gives>,
    calls: AtomicUsize,
}

impl NativeRecoveryStep for Answers {
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        _input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let gives = self
            .answers
            .get(call)
            .or_else(|| self.answers.last())
            .copied()
            .unwrap_or(Gives::Done);
        Box::pin(async move { gives.output() })
    }
}

/// One native step of a [`Lifetimes`] driver: its slot, its timing and its answers by run.
type Timed = (RecoverySlot, StepTiming, &'static [Gives]);

const ONCE: StepTiming = StepTiming::OncePerProcess;
const EVERY: StepTiming = StepTiming::EveryStart;
const DONE: &[Gives] = &[Gives::Done];
const PRE_SPAWN: RecoverySlot = RecoverySlot::PendingInteractionExpire;
const WORKER_SLOT: RecoverySlot = RecoverySlot::SandboxReaping;

/// A driver over the compiled order whose native steps take their own timing, with the
/// completion family as its one activation entry. Each attempt begins a round, runs the
/// pre-spawn pass, counts the spawn and runs the order over a scripted channel.
struct Lifetimes {
    driver: RecoveryDriver,
    progress: RecoveryProgress,
    steps: Vec<(RecoverySlot, Arc<Answers>)>,
    completions: &'static Completions,
    row: FakeRow,
}

impl Lifetimes {
    fn new(natives: &[Timed]) -> Self {
        let registry = RecoveryRegistry::default();
        let mut steps = Vec::new();
        for &(slot, timing, answers) in natives {
            let step = Arc::new(Answers {
                answers: answers.to_vec(),
                calls: AtomicUsize::new(0),
            });
            registry
                .register(FAMILY, slot, timing, step.clone())
                .expect("each slot takes one registration");
            steps.push((slot, step));
        }
        let progress = RecoveryProgress::new();
        let (completions, entries) = Completions::entry();
        completions.bind(&progress);
        let driver = RecoveryDriver::new(
            RECOVERY_ORDER,
            registry.freeze(),
            entries,
            FamilyContext::unconfigured(),
            progress.clone(),
            RunMode::Standalone,
            BIND_MS,
        );
        // As in `Fixture::new`: no periodic registry here either.
        driver.monitor_readiness.set_runner_mode(RunnerMode::Python);
        Self {
            driver,
            progress,
            steps,
            completions,
            row: FakeRow::default(),
        }
    }

    /// How many times the native step in `slot` ran.
    fn calls(&self, slot: RecoverySlot) -> usize {
        self.steps
            .iter()
            .find(|(held, _)| *held == slot)
            .map_or(0, |(_, step)| step.calls.load(Ordering::SeqCst))
    }

    /// The requests of a clean order: a slot that a native step fills sends none, whether its
    /// step runs or not.
    fn order_ops(&self) -> Vec<&'static str> {
        CLEAN_ORDER_OPS
            .into_iter()
            .filter(|op| {
                !RECOVERY_ORDER.iter().any(|entry| {
                    entry.python_op == Some(*op)
                        && self.steps.iter().any(|(slot, _)| *slot == entry.slot)
                })
            })
            .collect()
    }

    /// One attempt whose requests take their default replies unless `overrides` names them.
    async fn attempt<'a>(
        &self,
        overrides: impl IntoIterator<Item = (&'a str, Answer)>,
    ) -> (Observed, OrderResult) {
        self.driver.begin_round(&self.row);
        let pre_spawn = self.driver.run_pre_spawn().await;
        assert!(
            pre_spawn.is_ok(),
            "the pre-spawn pass ends with no fatal error: {pre_spawn:?}"
        );
        self.driver.note_spawned();
        let mut channel = Observed {
            inner: script(replies(&self.order_ops(), overrides)),
            progress: self.progress.clone(),
            events: Events::default(),
            seen: Vec::new(),
        };
        let mut session = WorkerSession::new(GENERATION).expect("a nonzero generation");
        let result = self
            .driver
            .run_order(
                &mut channel,
                &mut session,
                self.driver.round(),
                PHASES_MS,
                &self.row,
            )
            .await;
        (channel, result)
    }

    /// An attempt in which every step returns; it ends with no failed slot.
    async fn clean_attempt(&self) {
        let (channel, result) = self.attempt([]).await;
        assert_eq!(
            ops(&channel),
            self.order_ops(),
            "the clean order's requests"
        );
        assert_eq!(
            result.ok(),
            Some(OrderReport { failed: vec![] }),
            "a clean attempt has no failed slot"
        );
    }

    /// Ends the lease lifetime with `exit`.
    fn end_lifetime(&self, exit: SupervisorExit) {
        self.driver.after_lifetime(&Ok(exit), &self.row);
    }
}

#[tokio::test]
async fn a_lost_lease_after_a_ready_order_leaves_the_row_pending() {
    let exits = [
        SupervisorExit::LeaseLost,
        SupervisorExit::Standby,
        SupervisorExit::RestartTerminals,
    ];
    let mut last_calls = Vec::new();
    for exit in exits {
        let lifetimes = Lifetimes::new(&[]);
        lifetimes.clean_attempt().await;
        assert_eq!(
            lifetimes.row.calls().last().map(String::as_str),
            Some("ready")
        );
        lifetimes.end_lifetime(exit);
        last_calls.push(lifetimes.row.calls().pop());
    }
    assert_eq!(
        last_calls,
        vec![Some("pending".to_owned()); exits.len()],
        "the recovery row must return to pending after each exit: {exits:?}"
    );
}

#[tokio::test]
async fn an_error_after_a_ready_order_leaves_the_row_pending() {
    let lifetimes = Lifetimes::new(&[]);
    lifetimes.clean_attempt().await;
    let row = &lifetimes.row;
    assert_eq!(row.calls().last().map(String::as_str), Some("ready"));
    lifetimes
        .driver
        .after_lifetime(&Err(anyhow::anyhow!("synthetic")), row);
    assert_eq!(
        row.calls().last().map(String::as_str),
        Some("pending"),
        "the recovery row must return to pending after an error"
    );
}

#[tokio::test]
async fn once_per_process_step_runs_at_the_whole_start_and_not_on_respawn() {
    let lifetimes = Lifetimes::new(&[(PRE_SPAWN, ONCE, DONE), (WORKER_SLOT, ONCE, DONE)]);
    for _ in 0..3 {
        lifetimes.clean_attempt().await;
    }
    assert_eq!(
        lifetimes.calls(PRE_SPAWN),
        1,
        "the pre-spawn step ran at the whole start only"
    );
    assert_eq!(
        lifetimes.calls(WORKER_SLOT),
        1,
        "the worker-order step ran at the whole start only"
    );
}

#[tokio::test]
async fn a_skipped_once_per_process_step_counts_as_succeeded_for_waiters() {
    let lifetimes = Lifetimes::new(&[(WORKER_SLOT, ONCE, DONE)]);
    lifetimes.clean_attempt().await;
    lifetimes.clean_attempt().await;
    let waited = lifetimes.progress.wait_satisfied(&[WORKER_SLOT]).await;
    let reached = waited.expect("a waiter on the step in spawn 2 is satisfied");
    assert_eq!(reached.spawn, 2, "the waiter sees spawn 2's progress");
    assert!(
        reached.succeeded.contains(&WORKER_SLOT),
        "the step's slot is succeeded in spawn 2: {reached:?}"
    );
    assert_eq!(
        lifetimes.calls(WORKER_SLOT),
        1,
        "spawn 2 skipped the step that already succeeded in this process"
    );
}

#[tokio::test]
async fn once_per_process_step_runs_on_the_respawn_after_a_spawn_died_before_it() {
    let lifetimes = Lifetimes::new(&[(WORKER_SLOT, ONCE, DONE)]);
    // Spawn 1's child dies before its order runs.
    lifetimes.driver.begin_round(&lifetimes.row);
    let pre_spawn = lifetimes.driver.run_pre_spawn().await;
    assert!(pre_spawn.is_ok(), "{pre_spawn:?}");
    lifetimes.driver.note_spawned();
    lifetimes.driver.note_child_exited(&lifetimes.row);
    assert_eq!(
        lifetimes.calls(WORKER_SLOT),
        0,
        "spawn 1 died before the step"
    );
    lifetimes.clean_attempt().await;
    assert_eq!(lifetimes.calls(WORKER_SLOT), 1, "the respawn runs the step");
    lifetimes.clean_attempt().await;
    assert_eq!(
        lifetimes.calls(WORKER_SLOT),
        1,
        "once the step succeeded, a later respawn skips it"
    );
}

#[tokio::test]
async fn a_failed_once_per_process_step_runs_again_on_the_next_spawn() {
    let lifetimes = Lifetimes::new(&[(WORKER_SLOT, ONCE, &[Gives::Ordinary, Gives::Done])]);
    let (channel, result) = lifetimes.attempt([(READY, ready(false))]).await;
    assert_eq!(failed_steps(&channel), Some(json!([WORKER_SLOT.name()])));
    assert_eq!(
        result.ok(),
        Some(OrderReport {
            failed: vec![WORKER_SLOT],
        })
    );
    lifetimes.clean_attempt().await;
    assert_eq!(
        lifetimes.calls(WORKER_SLOT),
        2,
        "the failed step runs again on the next spawn"
    );
    lifetimes.clean_attempt().await;
    assert_eq!(
        lifetimes.calls(WORKER_SLOT),
        2,
        "once the step succeeded, it is not run again"
    );
}

#[tokio::test]
async fn once_per_process_step_runs_again_after_the_lease_is_released() {
    for exit in [SupervisorExit::LeaseLost, SupervisorExit::Standby] {
        let lifetimes = Lifetimes::new(&[(PRE_SPAWN, ONCE, DONE), (WORKER_SLOT, ONCE, DONE)]);
        lifetimes.clean_attempt().await;
        lifetimes.end_lifetime(exit);
        lifetimes.clean_attempt().await;
        lifetimes.clean_attempt().await;
        assert_eq!(
            [lifetimes.calls(PRE_SPAWN), lifetimes.calls(WORKER_SLOT)],
            [2, 2],
            "after {exit:?} the next lifetime runs each step once more, and only once"
        );
    }
    let lifetimes = Lifetimes::new(&[(PRE_SPAWN, ONCE, DONE), (WORKER_SLOT, ONCE, DONE)]);
    lifetimes.clean_attempt().await;
    lifetimes.end_lifetime(SupervisorExit::RestartTerminals);
    lifetimes.clean_attempt().await;
    assert_eq!(
        [lifetimes.calls(PRE_SPAWN), lifetimes.calls(WORKER_SLOT)],
        [1, 1],
        "a terminal restart keeps the lease, so both steps stay skipped"
    );
}

#[tokio::test]
async fn subscriber_recovery_runs_again_after_standby_and_terminal_restart() {
    for (exit, once_calls) in [
        (SupervisorExit::Standby, 2),
        (SupervisorExit::RestartTerminals, 1),
    ] {
        let lifetimes = Lifetimes::new(&[(PRE_SPAWN, ONCE, DONE)]);
        lifetimes.clean_attempt().await;
        lifetimes.end_lifetime(exit);

        // Existing and Composed terminal rows both use the same startup recovery op. A reply
        // of two represents acknowledgement of both rows by the replacement worker.
        let (replacement, result) = lifetimes.attempt([(COMPLETION, count(2))]).await;
        assert_eq!(
            result.ok(),
            Some(OrderReport { failed: vec![] }),
            "{exit:?}"
        );
        let sent = ops(&replacement);
        assert_eq!(
            sent.iter().filter(|op| *op == COMPLETION).count(),
            1,
            "{exit:?}"
        );
        assert!(matches!(
            (sent.iter().position(|op| op == CLASSIFY), sent.iter().position(|op| op == COMPLETION)),
            (Some(barrier), Some(completion)) if barrier < completion
        ));
        assert_eq!(lifetimes.calls(PRE_SPAWN), once_calls, "{exit:?}");
    }
}

#[tokio::test]
async fn a_spawn_after_the_lease_is_released_drains_with_the_phase_end() {
    // A lifetime that ended before any child spawned.
    let lifetimes = Lifetimes::new(&[]);
    lifetimes.end_lifetime(SupervisorExit::LeaseLost);
    let (first, result) = lifetimes.attempt([]).await;
    assert!(result.is_ok(), "{result:?}");
    assert_eq!(
        lifetimes.driver.round().kind,
        SpawnKind::FirstStart,
        "no child had spawned in this process"
    );
    assert_eq!(
        drained_horizon(&first),
        Some(json!(PHASES_MS)),
        "the first spawn after a released lifetime drains with its phase end, not the bind \
         instant"
    );
    // A lifetime that spawned a child.
    let lifetimes = Lifetimes::new(&[]);
    let (whole_start, _) = lifetimes.attempt([]).await;
    assert_eq!(drained_horizon(&whole_start), Some(json!(BIND_MS)));
    lifetimes.end_lifetime(SupervisorExit::LeaseLost);
    let (next, _) = lifetimes.attempt([]).await;
    assert_eq!(drained_horizon(&next), Some(json!(PHASES_MS)));
}

#[tokio::test]
async fn recovery_complete_runs_once_per_lease_lifetime() {
    let lifetimes = Lifetimes::new(&[]);
    lifetimes.clean_attempt().await;
    assert_eq!(
        lifetimes.completions.spawns(),
        [1],
        "the first order that marked the row ready sends the completion"
    );
    lifetimes.clean_attempt().await;
    lifetimes.clean_attempt().await;
    assert_eq!(
        lifetimes.completions.spawns(),
        [1],
        "later orders of the same lease lifetime send none"
    );
    lifetimes.end_lifetime(SupervisorExit::LeaseLost);
    lifetimes.clean_attempt().await;
    assert_eq!(
        lifetimes.completions.spawns(),
        [1, 4],
        "the next lease lifetime sends it once"
    );
    lifetimes.end_lifetime(SupervisorExit::RestartTerminals);
    lifetimes.clean_attempt().await;
    assert_eq!(
        lifetimes.completions.spawns(),
        [1, 4],
        "a terminal restart keeps the lease lifetime"
    );
}

/// The replies a test gives in place of the defaults, by op.
type Overrides = Vec<(&'static str, Answer)>;

#[tokio::test]
async fn recovery_complete_waits_for_an_order_with_no_failed_slot() {
    let failed_worker_slot = Lifetimes::new(&[]);
    let failed_pre_spawn = Lifetimes::new(&[(PRE_SPAWN, EVERY, &[Gives::Ordinary, Gives::Done])]);
    let cases: [(Lifetimes, Overrides, RecoverySlot); 2] = [
        (
            failed_worker_slot,
            vec![(SANDBOX, Answer::OpFailed), (READY, ready(false))],
            WORKER_SLOT,
        ),
        (failed_pre_spawn, vec![(READY, ready(false))], PRE_SPAWN),
    ];
    for (lifetimes, overrides, failed) in cases {
        let (channel, result) = lifetimes.attempt(overrides).await;
        assert_eq!(failed_steps(&channel), Some(json!([failed.name()])));
        assert_eq!(
            result.ok(),
            Some(OrderReport {
                failed: vec![failed],
            })
        );
        assert_eq!(
            lifetimes.completions.spawns(),
            Vec::<u64>::new(),
            "an order with a failed {failed:?} slot sends no completion"
        );
        lifetimes.clean_attempt().await;
        assert_eq!(
            lifetimes.completions.spawns(),
            [2],
            "the next clean order sends the completion once, after a failed {failed:?} slot"
        );
    }
}

#[tokio::test]
async fn every_start_steps_run_on_every_spawn() {
    let lifetimes = Lifetimes::new(&[(PRE_SPAWN, EVERY, DONE), (WORKER_SLOT, EVERY, DONE)]);
    lifetimes.clean_attempt().await;
    lifetimes.clean_attempt().await;
    lifetimes.end_lifetime(SupervisorExit::RestartTerminals);
    lifetimes.clean_attempt().await;
    lifetimes.end_lifetime(SupervisorExit::LeaseLost);
    lifetimes.clean_attempt().await;
    assert_eq!(
        [lifetimes.calls(PRE_SPAWN), lifetimes.calls(WORKER_SLOT)],
        [4, 4],
        "an every-start step runs on every spawn"
    );
}

const FENCED: &str = "recovery.fenced_run_ids";
const RECONCILE: &str = "recovery.agent_run_reconciliation";
const FENCED_IDS: [&str; 2] = ["run-1", "run-2"];

async fn run_reclassification(
    fx: &Fixture,
    channel: &mut Observed,
) -> Result<u64, WorkerCallError> {
    let mut session = WorkerSession::new(GENERATION).expect("a nonzero generation");
    reclassify_fenced_runs(&fx.driver, channel, &mut session).await
}

#[tokio::test]
async fn reclassify_iteration_sends_the_spawns_horizon_then_the_agent_step() {
    let fx = Fixture::compiled();
    let mut startup = fx.channel(replies(&CLEAN_ORDER_OPS, []));
    fx.run(&mut startup, respawn_round(2), &FakeRow::default())
        .await
        .expect("the respawn order succeeds");
    let horizon = fx.driver.current_horizon();
    assert_eq!(horizon, PHASES_MS);

    let mut channel = fx.channel([
        Answer::Result(json!(FENCED_IDS)),
        drain_reply(),
        clean(),
        Answer::Result(json!(1)),
    ]);
    let result = run_reclassification(&fx, &mut channel).await;

    assert_eq!(
        sent(&channel),
        [
            (FENCED.to_owned(), json!({})),
            (DRAIN.to_owned(), json!({"restart_horizon_ms": horizon})),
            (CLASSIFY.to_owned(), drain_params()),
            (
                RECONCILE.to_owned(),
                json!({"run_ids": FENCED_IDS, "excluded_run_ids": []}),
            ),
        ]
    );
    assert_eq!(result.expect("the iteration succeeds"), 1);
}

#[tokio::test]
async fn reclassify_iteration_after_a_whole_start_sends_the_bind_horizon() {
    let fx = Fixture::compiled();
    let mut startup = fx.channel(replies(&CLEAN_ORDER_OPS, []));
    fx.run(&mut startup, first_round(), &FakeRow::default())
        .await
        .expect("the whole-start order succeeds");

    let mut channel = fx.channel([
        Answer::Result(json!(FENCED_IDS)),
        drain_reply(),
        clean(),
        count(1),
    ]);
    let result = run_reclassification(&fx, &mut channel).await;

    assert_eq!(
        sent(&channel),
        [
            (FENCED.to_owned(), json!({})),
            (DRAIN.to_owned(), json!({"restart_horizon_ms": BIND_MS})),
            (CLASSIFY.to_owned(), drain_params()),
            (
                RECONCILE.to_owned(),
                json!({"run_ids": FENCED_IDS, "excluded_run_ids": []}),
            ),
        ],
        "the drain carries the whole start's bind instant, not the phase end"
    );
    assert_eq!(result.expect("the iteration succeeds"), 1);
}

#[tokio::test]
async fn reclassify_iteration_with_no_fenced_runs_drains_nothing() {
    let fx = Fixture::compiled();
    let mut channel = fx.channel([Answer::Result(json!([]))]);
    let result = run_reclassification(&fx, &mut channel).await;

    assert_eq!(sent(&channel), [(FENCED.to_owned(), json!({}))]);
    assert_eq!(result.expect("the iteration succeeds"), 0);
}

#[tokio::test]
async fn reclassify_iteration_on_an_unsettled_outcome_returns_zero() {
    let fx = Fixture::compiled();
    let mut channel = fx.channel([
        Answer::Result(json!(FENCED_IDS)),
        drain_reply(),
        classified(false, true, &[]),
    ]);
    let result = run_reclassification(&fx, &mut channel).await;

    assert_eq!(ops(&channel), [FENCED, DRAIN, CLASSIFY]);
    assert_eq!(result.expect("the iteration succeeds"), 0);
}

#[tokio::test]
async fn reclassify_iteration_on_a_queued_run_returns_zero_without_reconciling() {
    let fx = Fixture::compiled();
    // A queued run makes the outcome unsettled, so its ids never reach the reconciliation.
    let mut channel = fx.channel([
        Answer::Result(json!(FENCED_IDS)),
        drain_reply(),
        Answer::Result(json!({
            "settled": false,
            "session_recovery_safe": true,
            "excluded_session_ids": [],
            "queued_run_ids": ["run-3"],
            "queued_session_ids": ["session-3"],
        })),
    ]);
    let result = run_reclassification(&fx, &mut channel).await;

    assert_eq!(ops(&channel), [FENCED, DRAIN, CLASSIFY]);
    assert_eq!(result.expect("the iteration succeeds"), 0);
}

#[tokio::test]
async fn reclassify_iteration_on_a_settled_but_unsafe_outcome_sends_the_fenced_ids() {
    let fx = Fixture::compiled();
    let mut channel = fx.channel([
        Answer::Result(json!(FENCED_IDS)),
        drain_reply(),
        classified(true, false, &[]),
        Answer::Result(json!(2)),
    ]);
    let result = run_reclassification(&fx, &mut channel).await;

    assert_eq!(ops(&channel), [FENCED, DRAIN, CLASSIFY, RECONCILE]);
    assert_eq!(
        params(&channel, RECONCILE),
        Some(json!({"run_ids": FENCED_IDS, "excluded_run_ids": []}))
    );
    assert_eq!(result.expect("the iteration succeeds"), 2);
}

#[tokio::test]
async fn reclassify_iteration_returns_an_op_failure_to_its_caller() {
    let fx = Fixture::compiled();
    let mut channel = fx.channel([Answer::Result(json!(FENCED_IDS)), Answer::OpFailed]);
    let result = run_reclassification(&fx, &mut channel).await;

    assert!(
        matches!(result, Err(WorkerCallError::OpFailed { .. })),
        "{result:?}"
    );
    assert_eq!(ops(&channel), [FENCED, DRAIN]);
}

#[tokio::test]
async fn reclassify_iteration_returns_a_classification_op_failure() {
    let fx = Fixture::compiled();
    let mut channel = fx.channel([
        Answer::Result(json!(FENCED_IDS)),
        drain_reply(),
        Answer::OpFailed,
    ]);
    let result = run_reclassification(&fx, &mut channel).await;

    assert!(
        matches!(result, Err(WorkerCallError::OpFailed { .. })),
        "{result:?}"
    );
    assert_eq!(
        ops(&channel),
        [FENCED, DRAIN, CLASSIFY],
        "nothing after the failed classification is sent"
    );
}

#[tokio::test]
async fn reclassify_iteration_returns_a_reconciliation_op_failure() {
    let fx = Fixture::compiled();
    let mut channel = fx.channel([
        Answer::Result(json!(FENCED_IDS)),
        drain_reply(),
        clean(),
        Answer::OpFailed,
    ]);
    let result = run_reclassification(&fx, &mut channel).await;

    assert!(
        matches!(result, Err(WorkerCallError::OpFailed { .. })),
        "{result:?}"
    );
    assert_eq!(
        ops(&channel),
        [FENCED, DRAIN, CLASSIFY, RECONCILE],
        "the reconciliation is the last request sent"
    );
}

#[tokio::test]
async fn reclassify_iteration_returns_a_malformed_fenced_ids_reply() {
    let fx = Fixture::compiled();
    let mut channel = fx.channel([Answer::Result(json!({"run_ids": FENCED_IDS}))]);
    let result = run_reclassification(&fx, &mut channel).await;

    assert!(
        matches!(
            result,
            Err(WorkerCallError::Protocol(ProtocolViolation::Malformed))
        ),
        "{result:?}"
    );
    assert_eq!(
        ops(&channel),
        [FENCED],
        "no drain is sent after a bad id list"
    );
}

#[tokio::test]
async fn reclassify_iteration_returns_a_malformed_classification_reply() {
    let fx = Fixture::compiled();
    let mut channel = fx.channel([
        Answer::Result(json!(FENCED_IDS)),
        drain_reply(),
        Answer::Result(json!({
            "settled": true,
            "session_recovery_safe": true,
            "excluded_session_ids": [],
        })),
    ]);
    let result = run_reclassification(&fx, &mut channel).await;

    assert!(
        matches!(
            result,
            Err(WorkerCallError::Protocol(ProtocolViolation::Malformed))
        ),
        "{result:?}"
    );
    assert_eq!(
        ops(&channel),
        [FENCED, DRAIN, CLASSIFY],
        "nothing after the undecodable classification is sent"
    );
}

#[tokio::test]
async fn reclassify_iteration_returns_a_malformed_count_reply() {
    let fx = Fixture::compiled();
    let mut channel = fx.channel([
        Answer::Result(json!(FENCED_IDS)),
        drain_reply(),
        clean(),
        Answer::Result(json!("one")),
    ]);
    let result = run_reclassification(&fx, &mut channel).await;

    assert!(
        matches!(
            result,
            Err(WorkerCallError::Protocol(ProtocolViolation::Malformed))
        ),
        "{result:?}"
    );
    assert_eq!(
        ops(&channel),
        [FENCED, DRAIN, CLASSIFY, RECONCILE],
        "the count is the last reply read"
    );
}

#[tokio::test]
async fn reclassify_iteration_sends_no_wake_op_and_leaves_the_degraded_set() {
    let fx = Fixture::compiled();
    let mut startup = fx.channel(replies(
        &incomplete_order(false),
        [(CLASSIFY, lookup_failed()), (READY, ready(false))],
    ));
    fx.attempt(&mut startup, &FakeRow::default())
        .await
        .expect_err("a lookup failure leaves the barrier incomplete");
    assert!(fx.ctx.degraded().contains(BARRIER_DEGRADED));
    let degraded = fx.ctx.degraded().names();

    for safe in [false, true] {
        let mut channel = fx.channel([
            Answer::Result(json!(FENCED_IDS)),
            drain_reply(),
            classified(true, safe, &[]),
            Answer::Result(json!(2)),
        ]);
        run_reclassification(&fx, &mut channel)
            .await
            .expect("the iteration succeeds");
        for op in [
            HANDOFF,
            WAKE,
            "recovery.completion_subscriber_recovery",
            "recovery.pipeline_recovery",
        ] {
            assert_eq!(params(&channel, op), None, "{op} with safe={safe}");
        }
        assert_eq!(fx.ctx.degraded().names(), degraded, "safe={safe}");
    }
}

struct FenceAfterFirst<'a> {
    channel: &'a mut Observed,
    flag: StopFlag,
}

impl WorkerChannel for FenceAfterFirst<'_> {
    async fn exchange(
        &mut self,
        request: &[u8],
        reply_limit: usize,
    ) -> Result<Vec<u8>, ChannelError> {
        let reply = self.channel.exchange(request, reply_limit).await;
        self.flag.set();
        reply
    }
}

#[tokio::test]
async fn order_aborts_between_invokes_on_exit_intent() {
    let fixture = Fixture::compiled();
    let row = FakeRow::default();
    let mut observed = fixture.channel((0..32).map(|_| clean()));
    let flag = StopFlag::new();
    let mut underlying = FenceAfterFirst {
        channel: &mut observed,
        flag: flag.clone(),
    };
    let mut channel = FencedChannel::new(&mut underlying, flag);
    let mut session = WorkerSession::new(GENERATION).expect("a test generation");
    let result = fixture
        .driver
        .run_order(&mut channel, &mut session, first_round(), PHASES_MS, &row)
        .await;
    assert_eq!(
        ops(&observed),
        [FEEDBACK],
        "only the admitted invoke reaches the channel"
    );
    assert!(
        matches!(
            result,
            Err(WorkerStartError::Recovery {
                cause: RecoveryFailure::Aborted,
                ..
            })
        ),
        "order result was {result:?}"
    );
    assert_eq!(row.count("ready"), 0);
}

#[tokio::test]
async fn a_fenced_pre_ready_exchange_is_refused_and_is_not_counted_as_a_crash() {
    let fixture = Fixture::compiled();
    let row = FakeRow::default();
    let mut observed = fixture.channel([Answer::Lost]);
    let flag = StopFlag::new();
    flag.set();
    let mut channel = FencedChannel::new(&mut observed, flag);
    let mut session = WorkerSession::new(GENERATION).expect("a test generation");
    let result = fixture
        .driver
        .run_order(&mut channel, &mut session, first_round(), PHASES_MS, &row)
        .await;
    assert!(
        matches!(
            result,
            Err(WorkerStartError::Recovery {
                cause: RecoveryFailure::Aborted,
                ..
            })
        ),
        "a fenced refusal became {result:?}"
    );
    assert!(
        ops(&observed).is_empty(),
        "fenced attachment received a frame"
    );
}
