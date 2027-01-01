//! Paused-clock tests for the lifecycle op client over R4's exchange driver.
//!
//! The worker is a fake channel that records every frame it reads through a shared handle and
//! answers each one by its scripted answer. A held answer waits on a gate the test opens, and a
//! wedged one never answers. Op names are synthetic, except the one op an unadmitted call may
//! send.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::{JoinHandle, yield_now};
use tokio::time::Instant;

use super::*;
use crate::lifecycle::worker_exchange::{ExchangeDriver, QUEUE_DEPTH, UNADMITTED_BOUND};
use crate::lifecycle::worker_handshake::{ChannelError, WORKER_PROTOCOL_VERSION, WorkerSession};

#[path = "tests/short_callers.rs"]
mod short_callers;

#[cfg(unix)]
pub(crate) fn mcp_inventory_worker(
    generation: u64,
    inventory: McpInventory,
) -> anyhow::Result<(WorkerOpClient, ExchangeDriver, tokio::net::UnixStream)> {
    let (link, peer) = WorkerLink::test_pair()?;
    let (retire, _) = mpsc::unbounded_channel();
    let session = WorkerSession::new(generation).expect("a nonzero fixture generation");
    let (driver, client) = ExchangeDriver::spawn(link, session, retire.clone());
    let ops = WorkerOpClient::new(client, generation, StopFlag::new(), retire)
        .with_mcp_inventory(Some(inventory));
    Ok((ops, driver, peer))
}

const GENERATION: u64 = 7;
const PROBE_OP: &str = "probe.op";
/// A deadline no test reaches.
const FAR: Duration = Duration::from_secs(100);
/// A deadline a test runs past.
const NEAR: Duration = Duration::from_secs(1);
/// How many scheduler turns a test gives the driver to reach a point.
const TURNS: usize = 1000;

/// How the fake answers one frame.
#[derive(Debug, Clone)]
pub(crate) enum Answer {
    /// A result envelope with this payload.
    Reply(Value),
    /// An error envelope with this code and message.
    Error(&'static str, &'static str),
    /// The frame is read, but the reply transport closes.
    Lost,
    /// The reply envelope exists, but contains neither a result nor an error.
    MissingResult,
    /// A result envelope, once the gate gives a permit.
    Held(Value),
    /// An error envelope, once the gate gives a permit.
    HeldError(&'static str, &'static str),
    /// The frame is read and never answered.
    Wedged,
    /// The frame receipt is timestamped and never answered.
    TimestampedWedge(Arc<OnceLock<Instant>>),
    /// The frame is answered with bytes that are no reply envelope.
    Malformed,
}

#[derive(Default)]
struct FakeState {
    frames: Vec<(String, Value)>,
    answers: VecDeque<Answer>,
}

#[derive(Clone)]
pub(crate) struct FakeWorker {
    state: Arc<Mutex<FakeState>>,
    gate: Arc<Semaphore>,
}

impl FakeWorker {
    pub(crate) fn answering(answers: impl IntoIterator<Item = Answer>) -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeState {
                frames: Vec::new(),
                answers: answers.into_iter().collect(),
            })),
            gate: Arc::new(Semaphore::new(0)),
        }
    }

    pub(crate) fn ops(&self) -> Vec<String> {
        let state = self.state.lock().unwrap();
        state.frames.iter().map(|(op, _)| op.clone()).collect()
    }

    pub(crate) fn frames(&self) -> Vec<(String, Value)> {
        self.state.lock().unwrap().frames.clone()
    }

    pub(crate) fn release(&self) {
        self.gate.add_permits(1);
    }
}

fn envelope(generation: u64, operation_id: &str, body: Option<(&str, Value)>) -> Vec<u8> {
    let mut reply = json!({
        "protocol_version": WORKER_PROTOCOL_VERSION,
        "generation": generation,
        "operation_id": operation_id,
    });
    if let Some((key, payload)) = body {
        reply[key] = payload;
    }
    reply.to_string().into_bytes()
}

impl WorkerChannel for FakeWorker {
    async fn exchange(
        &mut self,
        request: &[u8],
        _reply_limit: usize,
    ) -> Result<Vec<u8>, ChannelError> {
        let request: Value = serde_json::from_slice(request).expect("the request frame is JSON");
        let generation = request["generation"].as_u64().unwrap_or(0);
        let operation_id = request["operation_id"].as_str().unwrap_or("").to_owned();
        let op = request["body"]["op"].as_str().unwrap_or("").to_owned();
        let params = request["body"]["params"].clone();
        let answer = {
            let mut state = self.state.lock().unwrap();
            state.frames.push((op, params));
            state
                .answers
                .pop_front()
                .unwrap_or(Answer::Reply(Value::Null))
        };
        if matches!(&answer, Answer::Held(_) | Answer::HeldError(_, _)) {
            let permit = self.gate.acquire().await.expect("the gate stays open");
            permit.forget();
        }
        let result = match answer {
            Answer::Reply(payload) | Answer::Held(payload) => payload,
            Answer::Wedged => return std::future::pending().await,
            Answer::TimestampedWedge(received) => {
                received.set(Instant::now()).expect("one frame receipt");
                return std::future::pending().await;
            }
            Answer::Lost => return Err(ChannelError),
            Answer::MissingResult => return Ok(envelope(generation, &operation_id, None)),
            Answer::Malformed => return Ok(b"not json".to_vec()),
            Answer::Error(code, message) | Answer::HeldError(code, message) => {
                return Ok(envelope(
                    generation,
                    &operation_id,
                    Some(("error", json!({"code": code, "message": message}))),
                ));
            }
        };
        Ok(envelope(
            generation,
            &operation_id,
            Some(("result", result)),
        ))
    }
}

pub(crate) struct Rig {
    pub(crate) worker: FakeWorker,
    pub(crate) driver: ExchangeDriver,
    pub(crate) ops: WorkerOpClient<FakeWorker>,
    pub(crate) stop: StopFlag,
    pub(crate) retires: mpsc::UnboundedReceiver<Retire>,
}

impl Rig {
    pub(crate) fn queued_requests(&self) -> usize {
        self.ops.client.queued_for_test()
    }
}

pub(crate) fn rig(answers: impl IntoIterator<Item = Answer>) -> Rig {
    rig_at(GENERATION, answers)
}

pub(crate) fn rig_at(generation: u64, answers: impl IntoIterator<Item = Answer>) -> Rig {
    rig_with_read_only_ops(generation, answers, &[])
}

fn rig_with_read_only_ops(
    generation: u64,
    answers: impl IntoIterator<Item = Answer>,
    read_only_ops: &'static [&'static str],
) -> Rig {
    let worker = FakeWorker::answering(answers);
    let (retire, retires) = mpsc::unbounded_channel();
    let session = WorkerSession::new(generation).expect("the generation is nonzero");
    let (driver, client) = ExchangeDriver::spawn(worker.clone(), session, retire.clone());
    let client = client.with_test_read_only_ops(read_only_ops);
    let stop = StopFlag::new();
    let ops = WorkerOpClient::new(client, driver.generation(), stop.clone(), retire);
    Rig {
        worker,
        driver,
        ops,
        stop,
        retires,
    }
}

fn spawn_invoke(
    ops: &WorkerOpClient<FakeWorker>,
    op: &'static str,
    within: Duration,
) -> JoinHandle<Result<Value, OpError>> {
    let ops = ops.clone();
    let deadline = Instant::now() + within;
    tokio::spawn(async move { ops.invoke(op, json!({"probe": op}), deadline).await })
}

/// Gives the driver up to [`TURNS`] scheduler turns for `ready` to hold.
async fn turns_until(ready: impl Fn() -> bool) -> bool {
    for _ in 0..TURNS {
        if ready() {
            return true;
        }
        yield_now().await;
    }
    ready()
}

pub(crate) async fn settle() {
    for _ in 0..TURNS {
        yield_now().await;
    }
}

#[tokio::test(start_paused = true)]
async fn invoke_sends_one_invoke_frame_and_returns_its_reply() {
    let rig = rig([Answer::Reply(json!({"done": true}))]);
    let reply = rig
        .ops
        .invoke(PROBE_OP, json!({"probe": 1}), Instant::now() + FAR)
        .await;
    assert_eq!(reply, Ok(json!({"done": true})));
    assert_eq!(
        rig.worker.frames(),
        vec![(PROBE_OP.to_owned(), json!({"probe": 1}))],
        "one invoke frame carries the op and its params"
    );
}

#[tokio::test(start_paused = true)]
async fn set_stop_flag_refuses_before_queueing_and_writes_no_frame() {
    let rig = rig([]);
    rig.stop.set();
    let reply = rig
        .ops
        .invoke(PROBE_OP, json!({}), Instant::now() + FAR)
        .await;
    assert_eq!(reply, Err(OpError::Channel));
    settle().await;
    assert!(
        rig.worker.ops().is_empty(),
        "no frame is written once the stop began"
    );
}

#[tokio::test(start_paused = true)]
async fn stop_flag_set_while_queued_refuses_at_dispatch_and_writes_no_frame() {
    let rig = rig([Answer::Held(json!("first")), Answer::Reply(json!("second"))]);
    let first = spawn_invoke(&rig.ops, "probe.first", FAR);
    assert!(
        turns_until(|| rig.worker.ops().len() == 1).await,
        "the first call is in flight"
    );
    let second = spawn_invoke(&rig.ops, "probe.second", FAR);
    settle().await;
    rig.stop.set();
    rig.worker.release();
    assert_eq!(first.await.unwrap(), Ok(json!("first")));
    assert_eq!(
        second.await.unwrap(),
        Err(OpError::Channel),
        "a call queued before the stop and dispatched after it is refused"
    );
    assert_eq!(
        rig.worker.ops(),
        vec!["probe.first"],
        "no frame follows the stop"
    );
}

#[tokio::test(start_paused = true)]
async fn deadline_before_dispatch_answers_unwritten_writes_no_frame_and_sends_no_retire() {
    let mut rig = rig([
        Answer::Held(json!("first")),
        Answer::Reply(json!("late")),
        Answer::Reply(json!("third")),
    ]);
    let first = spawn_invoke(&rig.ops, "probe.first", FAR);
    assert!(
        turns_until(|| rig.worker.ops().len() == 1).await,
        "the first call is in flight"
    );
    let late = spawn_invoke(&rig.ops, "probe.late", NEAR);
    assert_eq!(late.await.unwrap(), Err(OpError::Unwritten));
    rig.worker.release();
    assert_eq!(first.await.unwrap(), Ok(json!("first")));
    let third = rig
        .ops
        .invoke("probe.third", json!({}), Instant::now() + FAR)
        .await;
    assert_eq!(
        third,
        Ok(json!("late")),
        "the third call takes the next frame"
    );
    assert_eq!(
        rig.worker.ops(),
        vec!["probe.first", "probe.third"],
        "the late call never reached the worker"
    );
    assert!(
        rig.retires.try_recv().is_err(),
        "an unbegun call that missed its deadline retires nothing"
    );
}

#[tokio::test(start_paused = true)]
async fn a_written_notice_wake_deadline_keeps_the_same_worker() {
    for (op, wire_op) in [
        (NoticeWakeOp::Submit, "submit_notice_wakes"),
        (NoticeWakeOp::Poll, "poll_live_wakes"),
    ] {
        let mut rig = rig([
            Answer::Held(json!({"late": true})),
            Answer::Reply(json!({"next": true})),
        ]);
        let client = &rig.ops;
        let reply = client
            .invoke_notice_wake(op, json!({}), Instant::now() + NEAR)
            .await;
        assert_eq!(reply, Err(OpError::Deadline));
        assert_eq!(rig.worker.ops(), [wire_op], "the notice frame was written");
        assert!(
            rig.retires.try_recv().is_err(),
            "a written BACK wake's caller deadline must keep the worker"
        );

        rig.worker.release();
        assert_eq!(
            client
                .invoke(PROBE_OP, json!({}), Instant::now() + FAR)
                .await,
            Ok(json!({"next": true})),
            "the pinned generation answers the next op"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_composer_op_past_its_deadline_retires_nothing() {
    for (op, wire_op) in [
        (ComposerOp::RecordSubmit, "composer.record_submit"),
        (
            ComposerOp::RecordQueuedSubmit,
            "composer.record_queued_submit",
        ),
        (ComposerOp::OpenWait, "composer.open_wait"),
        (ComposerOp::CloseWait, "composer.close_wait"),
        (ComposerOp::Block, "composer.block"),
    ] {
        let mut rig = rig([Answer::Held(json!(true)), Answer::Wedged]);
        let reply = rig
            .ops
            .invoke_composer(op, json!({}), Instant::now() + NEAR)
            .await;
        assert_eq!(reply, Err((OpError::Deadline, "deadline_after_frame")));
        assert_eq!(
            rig.worker.ops(),
            [wire_op],
            "the composer frame was written"
        );
        assert!(
            rig.retires.try_recv().is_err(),
            "a late composer op keeps the worker"
        );

        rig.worker.release();
        let reply = rig
            .ops
            .invoke(PROBE_OP, json!({}), Instant::now() + NEAR)
            .await;
        assert_eq!(reply, Err(OpError::Deadline));
        assert_eq!(
            rig.retires.try_recv(),
            Ok(Retire {
                generation: GENERATION
            }),
            "an ordinary admitted call still retires it"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn deadline_after_write_answers_deadline_and_sends_one_retire_for_the_generation() {
    let mut rig = rig([Answer::Wedged]);
    let reply = rig
        .ops
        .invoke(PROBE_OP, json!({}), Instant::now() + NEAR)
        .await;
    assert_eq!(reply, Err(OpError::Deadline));
    assert_eq!(rig.worker.ops(), vec![PROBE_OP], "the call was written");
    assert_eq!(
        rig.retires.try_recv(),
        Ok(Retire {
            generation: GENERATION
        }),
        "a begun call that missed its deadline asks for the worker's replacement"
    );
    assert!(
        rig.retires.try_recv().is_err(),
        "exactly one Retire is sent"
    );
}

#[tokio::test(start_paused = true)]
async fn deadline_passed_at_dispatch_while_the_caller_is_unpolled_writes_no_frame() {
    let mut rig = rig([
        Answer::Held(json!("first")),
        Answer::Reply(json!("expired")),
    ]);
    let first = spawn_invoke(&rig.ops, "probe.first", FAR);
    assert!(
        turns_until(|| rig.worker.ops().len() == 1).await,
        "the first call is in flight"
    );
    let expired = rig
        .ops
        .invoke("probe.expired", json!({}), Instant::now() + NEAR);
    tokio::pin!(expired);
    // One poll queues the call; the caller is then left unpolled past its deadline.
    assert!(
        tokio::time::timeout(Duration::ZERO, &mut expired)
            .await
            .is_err(),
        "the call is queued behind the first"
    );
    tokio::time::advance(NEAR * 2).await;
    rig.worker.release();
    assert_eq!(first.await.unwrap(), Ok(json!("first")));
    settle().await;
    assert_eq!(
        rig.worker.ops(),
        vec!["probe.first"],
        "a call whose deadline passed in the queue is not written at dispatch"
    );
    assert_eq!(expired.await, Err(OpError::Unwritten));
    assert!(
        rig.retires.try_recv().is_err(),
        "a call refused at dispatch retires nothing"
    );
}

#[tokio::test(start_paused = true)]
async fn dropped_invoke_before_dispatch_writes_no_frame() {
    let rig = rig([Answer::Held(json!("first")), Answer::Reply(json!("next"))]);
    let first = spawn_invoke(&rig.ops, "probe.first", FAR);
    assert!(
        turns_until(|| rig.worker.ops().len() == 1).await,
        "the first call is in flight"
    );
    let dropped = spawn_invoke(&rig.ops, "probe.dropped", FAR);
    settle().await;
    dropped.abort();
    let _ = dropped.await;
    rig.worker.release();
    assert_eq!(first.await.unwrap(), Ok(json!("first")));
    let next = rig
        .ops
        .invoke("probe.next", json!({}), Instant::now() + FAR)
        .await;
    assert_eq!(next, Ok(json!("next")));
    assert_eq!(
        rig.worker.ops(),
        vec!["probe.first", "probe.next"],
        "a caller that went away gets no frame written for it"
    );
}

#[tokio::test(start_paused = true)]
async fn busy_exchange_answers_unwritten_and_closed_answers_channel() {
    let busy = rig([Answer::Held(json!("first"))]);
    let first = spawn_invoke(&busy.ops, "probe.first", FAR);
    assert!(
        turns_until(|| busy.worker.ops().len() == 1).await,
        "the first call is in flight"
    );
    let queued: Vec<_> = (0..QUEUE_DEPTH)
        .map(|_| spawn_invoke(&busy.ops, "probe.queued", FAR))
        .collect();
    settle().await;
    let over = busy
        .ops
        .invoke("probe.over", json!({}), Instant::now() + FAR)
        .await;
    assert_eq!(
        over,
        Err(OpError::Unwritten),
        "a full queue answers Unwritten"
    );
    busy.worker.release();
    let _ = first.await;
    for call in queued {
        call.abort();
    }

    let closed = rig([]);
    let ops = closed.ops.clone();
    closed.driver.drain().await;
    let reply = ops.invoke(PROBE_OP, json!({}), Instant::now() + FAR).await;
    assert_eq!(
        reply,
        Err(OpError::Channel),
        "a closed exchange answers Channel"
    );
    assert!(closed.worker.ops().is_empty());
}

#[tokio::test(start_paused = true)]
async fn refusals_and_op_failure_map_to_op_errors() {
    let rig = rig([
        Answer::Error("unknown_command", "unknown command"),
        Answer::Error("not_ready", "worker is not ready"),
        Answer::Error("op_failed", "probe raised"),
    ]);
    let mut replies = Vec::new();
    for _ in 0..3 {
        replies.push(
            rig.ops
                .invoke(PROBE_OP, json!({}), Instant::now() + FAR)
                .await,
        );
    }
    assert_eq!(
        replies,
        vec![
            Err(OpError::UnknownCommand),
            Err(OpError::NotServing),
            Err(OpError::OpFailed("probe raised".to_owned())),
        ]
    );
    assert_eq!(
        rig.worker.ops().len(),
        3,
        "none of these retired the generation"
    );
}

#[tokio::test(start_paused = true)]
async fn unattached_ops_answer_not_serving() {
    let (_current, attached) = watch::channel(None::<WorkerOpClient<FakeWorker>>);
    let ops = WorkerOps::new(attached);
    let reply = ops.invoke(PROBE_OP, json!({}), Instant::now() + FAR).await;
    assert_eq!(reply, Err(OpError::NotServing));
}

#[tokio::test(start_paused = true)]
async fn attached_ops_invoke_the_current_generation() {
    let rig = rig([Answer::Reply(json!("attached"))]);
    let (_current, attached) = watch::channel(Some(rig.ops.clone()));
    let ops = WorkerOps::new(attached);
    let reply = ops.invoke(PROBE_OP, json!({}), Instant::now() + FAR).await;
    assert_eq!(reply, Ok(json!("attached")));
}

#[tokio::test(start_paused = true)]
async fn a_new_generation_flag_is_unset_after_the_old_one_stopped() {
    let old = rig_at(GENERATION, []);
    old.stop.set();
    let new = rig_at(GENERATION + 1, [Answer::Reply(json!("fresh"))]);
    let reply = new
        .ops
        .invoke(PROBE_OP, json!({}), Instant::now() + FAR)
        .await;
    assert_eq!(
        reply,
        Ok(json!("fresh")),
        "the old generation's stop never refuses the next"
    );
    assert_eq!(new.ops.generation(), GENERATION + 1);
}

#[tokio::test(start_paused = true)]
async fn fenced_invoke_lend_writes_at_most_its_admitted_frame() {
    // One flag fences both the exchange task and the op client, as an attached generation's.
    let worker = FakeWorker::answering([
        Answer::Held(json!("admitted")),
        Answer::Reply(json!("late")),
    ]);
    let (retire, _retires) = mpsc::unbounded_channel();
    let session = WorkerSession::new(GENERATION).expect("the generation is nonzero");
    let fence = StopFlag::new();
    let (driver, client) = ExchangeDriver::spawn_fenced(
        worker.clone(),
        session,
        retire.clone(),
        fence.clone(),
        QUEUE_DEPTH,
    );
    let ops = WorkerOpClient::new(client, driver.generation(), fence.clone(), retire);
    let admitted = spawn_invoke(&ops, "probe.admitted", FAR);
    assert!(
        turns_until(|| worker.ops().len() == 1).await,
        "the admitted lend wrote its frame"
    );
    let queued = spawn_invoke(&ops, "probe.queued", FAR);
    settle().await;
    fence.set();
    worker.release();
    assert_eq!(
        admitted.await.expect("the admitted caller finishes"),
        Ok(json!("admitted")),
        "the lend admitted before the fence completes its one frame"
    );
    assert_eq!(
        queued.await.expect("the queued caller finishes"),
        Err(OpError::Channel),
        "the lend dispatched after the fence is refused"
    );
    settle().await;
    assert_eq!(
        worker.ops(),
        vec!["probe.admitted"],
        "the admitted lend wrote exactly one frame and the fenced one wrote none"
    );
}

/// An unadmitted call whose reply is held past its caller's deadline answers Deadline without
/// asking for the worker's replacement, and the same generation serves the next request.
#[tokio::test(start_paused = true)]
async fn an_unadmitted_call_past_its_deadline_keeps_the_generation_serving() {
    let mut rig = rig([
        Answer::Held(json!({"late": true})),
        Answer::Reply(json!({"next": true})),
    ]);
    let reply = rig
        .ops
        .invoke_unadmitted(ADMIT_OP, json!({}), Instant::now() + NEAR)
        .await;
    assert_eq!(reply, Err(OpError::Deadline));
    assert_eq!(rig.worker.ops(), vec![ADMIT_OP], "the call was written");
    assert!(
        rig.retires.try_recv().is_err(),
        "an unadmitted call's missed deadline retires nothing"
    );
    rig.worker.release();
    let next = rig
        .ops
        .invoke(PROBE_OP, json!({"n": 2}), Instant::now() + FAR)
        .await;
    assert_eq!(
        next,
        Ok(json!({"next": true})),
        "the same generation answers the next request"
    );
    assert_eq!(rig.worker.ops().len(), 2);
    assert!(rig.retires.try_recv().is_err());
}

/// Supervision stays: an unadmitted frame the worker never answers is cut at
/// [`UNADMITTED_BOUND`] from its write, and its generation retired then.
#[tokio::test(start_paused = true)]
async fn an_unanswered_unadmitted_frame_is_cut_and_retired_at_its_bound() {
    let mut rig = rig([Answer::Wedged]);
    let written = Instant::now();
    let reply = rig
        .ops
        .invoke_unadmitted(ADMIT_OP, json!({}), written + NEAR)
        .await;
    assert_eq!(reply, Err(OpError::Deadline));
    assert!(
        rig.retires.try_recv().is_err(),
        "nothing retires at the caller's deadline"
    );
    assert_eq!(
        rig.retires.recv().await,
        Some(Retire {
            generation: GENERATION
        }),
        "the exchange cuts the frame and retires the generation"
    );
    assert_eq!(written.elapsed(), UNADMITTED_BOUND);
}

/// Supervision stays: a malformed reply to an unadmitted frame retires its generation.
#[tokio::test(start_paused = true)]
async fn a_malformed_unadmitted_reply_retires_the_generation() {
    let mut rig = rig([Answer::Malformed]);
    let reply = rig
        .ops
        .invoke_unadmitted(ADMIT_OP, json!({}), Instant::now() + FAR)
        .await;
    assert!(reply.is_err(), "{reply:?}");
    settle().await;
    assert_eq!(
        rig.retires.try_recv(),
        Ok(Retire {
            generation: GENERATION
        })
    );
}

/// The op `invoke_unadmitted` may send: the one admission op whose caller is not yet proven.
const ADMIT_OP: &str = "admit_managed_activation";

/// A call with less than the minimum write budget left at dispatch writes no frame, answers
/// Unwritten and retires nothing; one with more left is written.
#[tokio::test(start_paused = true)]
async fn a_call_with_under_100_ms_left_at_dispatch_answers_unwritten_with_no_frame() {
    let mut rig = rig([
        Answer::Reply(json!("short")),
        Answer::Reply(json!("enough")),
    ]);
    let short = rig
        .ops
        .invoke(
            "probe.short",
            json!({}),
            Instant::now() + Duration::from_millis(99),
        )
        .await;
    assert_eq!(short, Err(OpError::Unwritten));
    assert!(rig.worker.ops().is_empty(), "no frame was written");
    let enough = rig
        .ops
        .invoke(
            "probe.enough",
            json!({}),
            Instant::now() + Duration::from_millis(150),
        )
        .await;
    assert_eq!(
        enough,
        Ok(json!("short")),
        "the first answer goes to the first written frame"
    );
    assert_eq!(rig.worker.ops(), vec!["probe.enough"]);
    assert!(rig.retires.try_recv().is_err(), "nothing retires");
}

/// `invoke_unadmitted` sends only its fixed op set: any other op is refused with no frame and
/// retires nothing, while the member op is written.
#[tokio::test(start_paused = true)]
async fn an_unadmitted_call_outside_its_fixed_op_set_is_refused_with_no_frame() {
    let mut rig = rig([
        Answer::Reply(json!("first")),
        Answer::Reply(json!("second")),
    ]);
    let refused = rig
        .ops
        .invoke_unadmitted(PROBE_OP, json!({}), Instant::now() + FAR)
        .await;
    assert_eq!(
        refused,
        Err(OpError::Inadmissible),
        "a non-member is refused"
    );
    assert!(rig.worker.ops().is_empty(), "a non-member writes no frame");
    let member = rig
        .ops
        .invoke_unadmitted(ADMIT_OP, json!({}), Instant::now() + FAR)
        .await;
    assert_eq!(member, Ok(json!("first")));
    assert_eq!(rig.worker.ops(), vec![ADMIT_OP]);
    assert!(rig.retires.try_recv().is_err(), "nothing retires");
}

/// An unanswered unadmitted frame is held 60 s: nothing retires at 59 s, and the exchange cuts
/// it and retires the generation at 60 s.
#[tokio::test(start_paused = true)]
async fn an_unanswered_unadmitted_frame_retires_nothing_before_60_s() {
    let mut rig = rig([Answer::Wedged]);
    let written = Instant::now();
    let reply = rig
        .ops
        .invoke_unadmitted(ADMIT_OP, json!({}), written + NEAR)
        .await;
    assert_eq!(reply, Err(OpError::Deadline));
    tokio::time::sleep_until(written + Duration::from_secs(59)).await;
    settle().await;
    assert!(
        rig.retires.try_recv().is_err(),
        "nothing retires before 60 s"
    );
    assert_eq!(
        rig.retires.recv().await,
        Some(Retire {
            generation: GENERATION
        })
    );
    assert_eq!(written.elapsed(), Duration::from_secs(60));
}

/// An unanswered composer op holds the link 60 s: nothing retires at 59 s, and the exchange
/// cuts it and retires the generation at 60 s.
#[tokio::test(start_paused = true)]
async fn an_unanswered_composer_op_retires_the_worker_at_60_s() {
    let mut rig = rig([Answer::Wedged]);
    let written = Instant::now();
    let reply = rig
        .ops
        .invoke_composer(ComposerOp::OpenWait, json!({}), written + NEAR)
        .await;
    assert_eq!(reply, Err((OpError::Deadline, "deadline_after_frame")));
    tokio::time::sleep_until(written + Duration::from_secs(59)).await;
    settle().await;
    assert!(
        rig.retires.try_recv().is_err(),
        "nothing retires before 60 s"
    );
    assert_eq!(
        rig.retires.recv().await,
        Some(Retire {
            generation: GENERATION
        })
    );
    assert_eq!(written.elapsed(), Duration::from_secs(60));
}

/// A composer op answered after its caller gave up but inside 60 s keeps its worker serving.
#[tokio::test(start_paused = true)]
async fn a_late_composer_reply_keeps_the_generation_serving() {
    let mut rig = rig([Answer::Held(json!(true)), Answer::Reply(json!("next"))]);
    let written = Instant::now();
    let reply = rig
        .ops
        .invoke_composer(ComposerOp::OpenWait, json!({}), written + NEAR)
        .await;
    assert_eq!(reply, Err((OpError::Deadline, "deadline_after_frame")));
    tokio::time::sleep_until(written + Duration::from_secs(59)).await;
    rig.worker.release();
    let next = rig
        .ops
        .invoke(PROBE_OP, json!({}), Instant::now() + FAR)
        .await;
    assert_eq!(next, Ok(json!("next")));
    tokio::time::sleep_until(written + Duration::from_secs(61)).await;
    settle().await;
    assert!(rig.retires.try_recv().is_err(), "the worker is kept");
}

const READ_ONLY_OP: &str = "probe.read_only";

fn read_only_rig(answers: impl IntoIterator<Item = Answer>) -> Rig {
    rig_with_read_only_ops(GENERATION, answers, &[READ_ONLY_OP])
}

#[tokio::test(start_paused = true)]
async fn read_only_deadline_keeps_the_link_until_the_reply() {
    let mut rig = read_only_rig([Answer::Held(json!("late")), Answer::Reply(json!("next"))]);
    let reply = rig
        .ops
        .invoke_read_only(READ_ONLY_OP, json!({"query": 1}), Instant::now() + NEAR)
        .await;
    assert_eq!(reply, Err(OpError::Deadline));
    let first = (READ_ONLY_OP.to_owned(), json!({"query": 1}));
    assert_eq!(rig.worker.frames(), vec![first.clone()]);
    assert_eq!(
        rig.retires.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    );

    let next = spawn_invoke(&rig.ops, PROBE_OP, FAR);
    settle().await;
    assert!(!next.is_finished());
    assert_eq!(
        rig.worker.frames(),
        vec![first],
        "reply still owns the link"
    );

    rig.worker.release();
    assert_eq!(next.await.unwrap(), Ok(json!("next")));
    assert_eq!(rig.worker.ops(), vec![READ_ONLY_OP, PROBE_OP]);
    assert_eq!(
        rig.retires.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    );
}

#[tokio::test(start_paused = true)]
async fn read_only_stall_retires_the_generation_at_60_s() {
    let mut rig = read_only_rig([Answer::Wedged]);
    let dispatch = Instant::now();
    let reply = rig
        .ops
        .invoke_read_only(READ_ONLY_OP, json!({}), dispatch + NEAR)
        .await;
    assert_eq!(reply, Err(OpError::Deadline));
    assert_eq!(rig.worker.ops(), vec![READ_ONLY_OP]);
    tokio::time::sleep_until(dispatch + Duration::from_secs(59)).await;
    settle().await;
    assert_eq!(
        rig.retires.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    );

    let retire = tokio::time::timeout_at(dispatch + Duration::from_secs(61), rig.retires.recv())
        .await
        .expect("the exchange retires the wedged generation");
    assert_eq!(
        retire,
        Some(Retire {
            generation: GENERATION
        })
    );
    assert_eq!(dispatch.elapsed(), Duration::from_secs(60));
    assert_eq!(
        rig.retires.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    );
}

#[tokio::test(start_paused = true)]
async fn read_only_nonmember_is_refused_without_writing_a_frame() {
    let mut rig = read_only_rig([Answer::Reply(json!("member"))]);
    let refused = rig
        .ops
        .invoke_read_only(PROBE_OP, json!({}), Instant::now() + FAR)
        .await;
    assert_eq!(refused, Err(OpError::Inadmissible));
    assert!(rig.worker.frames().is_empty());

    let member = rig
        .ops
        .invoke_read_only(READ_ONLY_OP, json!({}), Instant::now() + FAR)
        .await;
    assert_eq!(member, Ok(json!("member")));
    assert_eq!(rig.worker.ops(), vec![READ_ONLY_OP]);
    assert_eq!(
        rig.retires.try_recv(),
        Err(mpsc::error::TryRecvError::Empty)
    );
}

/// When one call's lease is lost.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Loss {
    BeforeCall,
    WhileQueued,
    /// The pool is also revoked before the call reaches the worker, as teardown does.
    WhileQueuedThenRevoked,
}

impl Loss {
    pub(crate) const ALL: [Self; 3] = [
        Self::BeforeCall,
        Self::WhileQueued,
        Self::WhileQueuedThenRevoked,
    ];
}

/// A pool that never connects, bound to a lease the test can lose.
pub(crate) fn leased_pool() -> (Arc<Pool>, WriteFence) {
    let fence = WriteFence::new("workeropsfixture", 1);
    let pool = Pool::build(
        "postgresql://unused@127.0.0.1/unused",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-test-worker-lease".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )
    .expect("build without connecting")
    .with_fence(fence.clone());
    (Arc::new(pool), fence)
}

/// Runs `call` against a worker that is busy with another frame, loses the lease at `loss`, then
/// frees the worker. Returns the call's answer and the ops the worker was sent for it. The rig's
/// first answer must be held.
pub(crate) async fn call_around_loss<T>(
    rig: &Rig,
    (pool, fence): (&Pool, &WriteFence),
    loss: Option<Loss>,
    call: impl Future<Output = T>,
) -> (T, Vec<String>) {
    let busy = spawn_invoke(&rig.ops, PROBE_OP, FAR);
    assert!(turns_until(|| rig.worker.ops().len() == 1).await);
    if matches!(loss, Some(Loss::BeforeCall)) {
        fence.mark_lost();
    }
    let mut call = std::pin::pin!(call);
    let early = futures_util::poll!(call.as_mut());
    settle().await;
    if matches!(loss, Some(Loss::WhileQueued | Loss::WhileQueuedThenRevoked)) {
        fence.mark_lost();
    }
    if matches!(loss, Some(Loss::WhileQueuedThenRevoked)) {
        pool.revoke_fence();
    }
    rig.worker.release();
    let answer = match early {
        std::task::Poll::Ready(answer) => answer,
        std::task::Poll::Pending => call.await,
    };
    assert_eq!(busy.await.expect("the busy call ends"), Ok(Value::Null));
    (answer, rig.worker.ops().split_off(1))
}

/// Takes every place in the queue behind one frame in flight. The rig's next answer must be held.
pub(crate) async fn fill_queue(rig: &Rig) {
    let sent = rig.worker.ops().len();
    drop(spawn_invoke(&rig.ops, PROBE_OP, FAR));
    assert!(turns_until(|| rig.worker.ops().len() == sent + 1).await);
    for _ in 0..QUEUE_DEPTH {
        queue_one(rig).await;
    }
    assert!(refuses_a_place(rig), "every place is taken");
}

/// Queues one more call and leaves it there.
pub(crate) async fn queue_one(rig: &Rig) {
    drop(spawn_invoke(&rig.ops, PROBE_OP, FAR));
    settle().await;
}

/// Whether the exchange refuses a call at once because no place is free.
pub(crate) fn refuses_a_place(rig: &Rig) -> bool {
    let call = rig.ops.invoke(PROBE_OP, json!({}), Instant::now() + FAR);
    futures_util::FutureExt::now_or_never(call) == Some(Err(OpError::Unwritten))
}

/// Answers for the calls [`fill_queue`] makes, then `rest` for the call under test.
pub(crate) fn behind_a_full_queue(rest: impl IntoIterator<Item = Answer>) -> Vec<Answer> {
    let mut answers = vec![Answer::Held(Value::Null)];
    answers.extend(vec![Answer::Reply(Value::Null); QUEUE_DEPTH]);
    answers.extend(rest);
    answers
}

/// The ops the worker was sent, without the calls that filled the queue.
pub(crate) fn call_ops(rig: &Rig) -> Vec<String> {
    let mut ops = rig.worker.ops();
    ops.retain(|op| op != PROBE_OP);
    ops
}

/// Runs `call` on a full queue, checks that it waits for a place, then runs `then` and frees the
/// worker. Returns the call's answer and the ops the worker was sent for it.
pub(crate) async fn call_behind_a_full_queue<T>(
    rig: &Rig,
    then: impl FnOnce(),
    call: impl Future<Output = T>,
) -> (T, Vec<String>) {
    fill_queue(rig).await;
    let mut call = std::pin::pin!(call);
    let early = tokio::time::timeout(Duration::from_millis(200), call.as_mut()).await;
    assert!(early.is_err(), "a full queue refused the call");
    then();
    rig.worker.release();
    let answer = call.await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    settle().await;
    (answer, call_ops(rig))
}

/// Runs `call` until it waits for `table`, then `lose`s the lease and lets it go on.
#[cfg(unix)]
pub(crate) async fn call_blocked_on<T>(
    pool: &Pool,
    table: &str,
    lose: impl FnOnce(),
    call: impl Future<Output = T>,
) -> anyhow::Result<T> {
    let holder = pool.get().await?;
    holder
        .batch_execute(&format!(
            "BEGIN; LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE"
        ))
        .await?;
    let waiting = format!(
        "SELECT EXISTS (SELECT 1 FROM pg_locks
          WHERE NOT granted AND relation = '{table}'::regclass
            AND database = (SELECT oid FROM pg_database WHERE datname = current_database()))"
    );
    let free = async {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !holder
                .query_one(&waiting, &[])
                .await?
                .try_get::<_, bool>(0)?
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            anyhow::Ok(())
        })
        .await??;
        lose();
        holder.batch_execute("COMMIT").await?;
        anyhow::Ok(())
    };
    let (answer, freed) = tokio::join!(call, free);
    freed?;
    Ok(answer)
}

#[tokio::test(start_paused = true)]
async fn a_handle_taken_under_a_lost_lease_stays_refused_after_the_lease_is_regained() {
    let rig = rig([Answer::Reply(json!("new lease"))]);
    let ops = WorkerOps::new(watch::channel(Some(rig.ops.clone())).1);
    let (pool, fence) = leased_pool();
    let old = ops.under_lease(&pool);

    fence.mark_lost();
    pool.rebind_fence(WriteFence::new("workeropsfixture", 2));

    let deadline = Instant::now() + FAR;
    assert_eq!(
        old.invoke(PROBE_OP, json!({}), deadline).await,
        Err(OpError::NotServing)
    );
    assert!(rig.worker.frames().is_empty());
    assert_eq!(
        ops.under_lease(&pool)
            .invoke(PROBE_OP, json!({}), deadline)
            .await,
        Ok(json!("new lease"))
    );
}
