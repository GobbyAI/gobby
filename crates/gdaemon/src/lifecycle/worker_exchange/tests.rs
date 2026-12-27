//! Paused-clock tests for the worker exchange driver and its client.
//!
//! The worker is a fake channel. It decodes each invoke frame, records it with the driver's
//! monotonic time and answers with a valid reply envelope. Its `periodic.*` ops run one
//! counting segment by the worker runner's start and poll rules (a repeated start or poll of a
//! finished segment returns the retained result and runs nothing), so a test can count how often
//! the segment's effect happened across generations. Group and op names are synthetic.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};

use super::*;

impl<C> ExchangeClient<C> {
    pub(crate) fn queued_for_test(&self) -> usize {
        self.queue.max_capacity() - self.queue.capacity()
    }

    pub(crate) fn queue_capacity_for_test(&self) -> usize {
        self.queue.max_capacity()
    }
}

use crate::lifecycle::worker_handshake::{
    ChannelError, RunnerMode, WORKER_PROTOCOL_VERSION, perform_recovery_invoke,
};
use crate::periodic::{
    self, AdmissionDeps, Attachment, Cadence, GroupOrigin, GroupSpec, Registry, SegmentSpec,
};

const GENERATION: u64 = 7;
const SECOND: Duration = Duration::from_secs(1);
const GROUP: &str = "alpha";
const PROBE_OP: &str = "probe.op";
const SCHEDULE: &str = "periodic.schedule";
const START: &str = "periodic.start";
const POLL: &str = "periodic.poll";
/// How long a test waits for a reply that should already have settled.
const SETTLE: Duration = Duration::from_secs(600);

/// How the fake answers one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    /// The op runs and its reply comes back after the op's delay.
    Reply,
    /// The op runs and its reply is lost.
    Lost,
    /// The frame is read and never answered.
    Wedged,
    /// The frame is read, the poll blocks its thread until the worker's gate opens, and then
    /// the frame is never answered: a task an abort cannot reach.
    Blocked,
    /// The op runs and raises: `op_failed`.
    OpFailed,
    /// The worker refuses before the op runs: `not_ready`.
    NotReady,
}

#[derive(Debug, Clone)]
struct Frame {
    at: Instant,
    operation_id: String,
    op: String,
    params: Value,
}

#[derive(Default)]
struct FakeState {
    generation: u64,
    first_run_ms: u64,
    frames: Vec<Frame>,
    answers: HashMap<String, VecDeque<Answer>>,
    delays: HashMap<String, Duration>,
    /// Answers every `periodic.start` with this result instead of running the segment.
    start_result: Option<Value>,
    /// The counting segment's current attempt and its retained `finished` result.
    attempt: Option<String>,
    retained: Option<Value>,
    in_flight: usize,
    max_in_flight: usize,
}

/// Leaves the in-flight count when the exchange ends or is dropped.
struct InFlight(Arc<Mutex<FakeState>>);

impl InFlight {
    fn enter(state: &Arc<Mutex<FakeState>>) -> Self {
        let mut guard = state.lock().unwrap();
        guard.in_flight += 1;
        guard.max_in_flight = guard.max_in_flight.max(guard.in_flight);
        drop(guard);
        Self(Arc::clone(state))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.lock().unwrap().in_flight -= 1;
    }
}

/// Sets its flag when dropped: the pending exchange that held it was abandoned.
struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[derive(Clone)]
struct FakeWorker {
    state: Arc<Mutex<FakeState>>,
    effects: Arc<AtomicU32>,
    dropped: Arc<AtomicBool>,
    /// A `Blocked` answer waits on a read of this lock; a test holds its write side.
    gate: Arc<std::sync::RwLock<()>>,
}

impl FakeWorker {
    fn new(generation: u64) -> Self {
        Self {
            state: Arc::new(Mutex::new(FakeState {
                generation,
                ..FakeState::default()
            })),
            effects: Arc::default(),
            dropped: Arc::default(),
            gate: Arc::default(),
        }
    }

    /// A worker of `generation` whose effects count into `effects`, so one counter spans
    /// generations.
    fn sharing(generation: u64, effects: &Arc<AtomicU32>, first_run_ms: u64) -> Self {
        let worker = Self {
            effects: Arc::clone(effects),
            ..Self::new(generation)
        };
        worker.with(|state| state.first_run_ms = first_run_ms);
        worker
    }

    fn with<T>(&self, edit: impl FnOnce(&mut FakeState) -> T) -> T {
        edit(&mut self.state.lock().unwrap())
    }

    fn generation(&self) -> u64 {
        self.with(|state| state.generation)
    }

    fn script(&self, op: &str, answers: &[Answer]) {
        self.with(|state| {
            state
                .answers
                .insert(op.to_owned(), answers.iter().copied().collect())
        });
    }

    fn delay(&self, op: &str, delay: Duration) {
        self.with(|state| state.delays.insert(op.to_owned(), delay));
    }

    fn frames(&self) -> Vec<Frame> {
        self.with(|state| state.frames.clone())
    }

    fn ops(&self) -> Vec<String> {
        self.frames().into_iter().map(|frame| frame.op).collect()
    }

    fn start_attempts(&self) -> Vec<String> {
        self.frames()
            .into_iter()
            .filter(|frame| frame.op == START)
            .map(|frame| frame.params["attempt"].as_str().unwrap_or("").to_owned())
            .collect()
    }

    fn effects(&self) -> u32 {
        self.effects.load(Ordering::SeqCst)
    }

    fn max_in_flight(&self) -> usize {
        self.with(|state| state.max_in_flight)
    }

    fn dropped(&self) -> bool {
        self.dropped.load(Ordering::SeqCst)
    }

    /// Runs `op` and returns its result: the counting segment for `periodic.*`, and one effect
    /// for any other op.
    fn run(&self, op: &str, params: &Value) -> Value {
        let mut state = self.state.lock().unwrap();
        match op {
            SCHEDULE => json!({"groups": [{
                "group": GROUP,
                "first_run_ms": state.first_run_ms,
                "segments": [{"segment": 0, "kind": "python"}],
            }]}),
            START => {
                if let Some(result) = &state.start_result {
                    return result.clone();
                }
                let attempt = params["attempt"].as_str().unwrap_or("").to_owned();
                let own = attempt
                    .split(':')
                    .next()
                    .and_then(|generation| generation.parse::<u64>().ok())
                    == Some(state.generation);
                if !own {
                    return json!({"status": "refused", "reason": "stale_attempt"});
                }
                if state.attempt.as_deref() == Some(attempt.as_str())
                    && let Some(retained) = &state.retained
                {
                    return retained.clone();
                }
                self.effects.fetch_add(1, Ordering::SeqCst);
                state.attempt = Some(attempt);
                state.retained = Some(json!({
                    "status": "finished",
                    "segment": 0,
                    "ok": true,
                    "error": null,
                    "elapsed_ms": 0,
                    "next_delay_ms": 60_000,
                    "skip_rest": false,
                    "timed_out": false,
                }));
                json!({"status": "started", "start_wait_ms": 0})
            }
            POLL => {
                let attempt = params["attempt"].as_str();
                match (&state.retained, state.attempt.as_deref() == attempt) {
                    (Some(retained), true) => retained.clone(),
                    _ => json!({"status": "refused", "reason": "stale_segment"}),
                }
            }
            other => {
                self.effects.fetch_add(1, Ordering::SeqCst);
                json!({"op": other})
            }
        }
    }
}

fn envelope(generation: u64, operation_id: &str, key: &str, payload: Value) -> Vec<u8> {
    let mut reply = json!({
        "protocol_version": WORKER_PROTOCOL_VERSION,
        "generation": generation,
        "operation_id": operation_id,
    });
    reply[key] = payload;
    reply.to_string().into_bytes()
}

impl WorkerChannel for FakeWorker {
    async fn exchange(
        &mut self,
        request: &[u8],
        _reply_limit: usize,
    ) -> Result<Vec<u8>, ChannelError> {
        let request: Value = serde_json::from_slice(request).expect("the request frame is JSON");
        assert_eq!(
            request["command"], "invoke",
            "every exchange frame is an invoke"
        );
        let generation = request["generation"].as_u64().unwrap_or(0);
        let operation_id = request["operation_id"].as_str().unwrap_or("").to_owned();
        let op = request["body"]["op"].as_str().unwrap_or("").to_owned();
        let params = request["body"]["params"].clone();
        let _flight = InFlight::enter(&self.state);
        let (answer, delay) = self.with(|state| {
            state.frames.push(Frame {
                at: Instant::now(),
                operation_id: operation_id.clone(),
                op: op.clone(),
                params: params.clone(),
            });
            let answer = state
                .answers
                .get_mut(&op)
                .and_then(VecDeque::pop_front)
                .unwrap_or(Answer::Reply);
            (answer, state.delays.get(&op).copied().unwrap_or_default())
        });
        if answer == Answer::Blocked {
            drop(self.gate.read());
        }
        if matches!(answer, Answer::Wedged | Answer::Blocked) {
            let _flag = DropFlag(Arc::clone(&self.dropped));
            return std::future::pending().await;
        }
        let result = match answer {
            Answer::NotReady => None,
            _ => Some(self.run(&op, &params)),
        };
        if !delay.is_zero() {
            sleep(delay).await;
        }
        match (answer, result) {
            (Answer::Lost, _) => Err(ChannelError),
            (Answer::OpFailed, _) => Ok(envelope(
                generation,
                &operation_id,
                "error",
                json!({"code": "op_failed", "message": "probe raised"}),
            )),
            (Answer::NotReady, _) => Ok(envelope(
                generation,
                &operation_id,
                "error",
                json!({"code": "not_ready", "message": "worker is not ready"}),
            )),
            (_, result) => Ok(envelope(
                generation,
                &operation_id,
                "result",
                result.unwrap_or(Value::Null),
            )),
        }
    }
}

struct Rig {
    driver: ExchangeDriver,
    client: ExchangeClient<FakeWorker>,
    retires: mpsc::UnboundedReceiver<Retire>,
}

fn rig(worker: &FakeWorker) -> Rig {
    let (retire, retires) = mpsc::unbounded_channel();
    let session = WorkerSession::new(worker.generation()).expect("the generation is nonzero");
    let (driver, client) = ExchangeDriver::spawn(worker.clone(), session, retire);
    Rig {
        driver,
        client,
        retires,
    }
}

fn invoke(op: &str) -> Request<FakeWorker> {
    Request::Invoke {
        op: op.to_owned(),
        params: json!({"probe": true}),
        not_after: None,
    }
}

/// An invoke of `op` whose frame may be written only until `not_after`.
fn invoke_until(op: &str, not_after: Instant) -> Request<FakeWorker> {
    Request::Invoke {
        op: op.to_owned(),
        params: json!({"probe": true}),
        not_after: Some(not_after),
    }
}

fn start(attempt: &str, iteration_deadline: Option<Instant>) -> Request<FakeWorker> {
    start_skipping(attempt, iteration_deadline, &[])
}

/// A start that tells the worker to skip the steps of `skip_scopes`.
fn start_skipping(
    attempt: &str,
    iteration_deadline: Option<Instant>,
    skip_scopes: &[&str],
) -> Request<FakeWorker> {
    Request::Periodic(PeriodicRequest::Start {
        group: GROUP.to_owned(),
        attempt: attempt.to_owned(),
        segment: 0,
        iteration_deadline,
        skip_scopes: skip_scopes
            .iter()
            .map(|scope| (*scope).to_owned())
            .collect(),
    })
}

fn poll(attempt: &str) -> Request<FakeWorker> {
    Request::Periodic(PeriodicRequest::Poll {
        group: GROUP.to_owned(),
        attempt: attempt.to_owned(),
        segment: 0,
    })
}

/// Queues `request`, which must be accepted.
fn accept(
    client: &ExchangeClient<FakeWorker>,
    request: Request<FakeWorker>,
    what: &str,
) -> ReplyFuture {
    match client.try_request(request) {
        Ok(reply) => reply,
        Err(error) => panic!("{what} is accepted, got {error:?}"),
    }
}

type Settled = (Result<Delivered, ExchangeError>, Instant);

/// Awaits `reply` on its own task and records when it settled.
fn spawn_reply(reply: ReplyFuture) -> JoinHandle<Settled> {
    tokio::spawn(async move {
        let outcome = reply.await;
        (outcome, Instant::now())
    })
}

async fn settled(reply: JoinHandle<Settled>) -> Settled {
    timeout(SETTLE, reply)
        .await
        .expect("the reply settles")
        .expect("the reply task joins")
}

/// Lets every ready task run, with no clock advance.
async fn run_ready() {
    for _ in 0..1_000 {
        tokio::task::yield_now().await;
    }
}

/// Whether the worker has read `count` frames once every ready task has run.
async fn began(worker: &FakeWorker, count: usize) -> bool {
    run_ready().await;
    worker.frames().len() >= count
}

fn retires(receiver: &mut mpsc::UnboundedReceiver<Retire>) -> Vec<Retire> {
    let mut sent = Vec::new();
    while let Ok(retire) = receiver.try_recv() {
        sent.push(retire);
    }
    sent
}

fn retire(generation: u64) -> Retire {
    Retire { generation }
}

fn offsets(frames: &[Frame], origin: Instant) -> Vec<Duration> {
    frames.iter().map(|frame| frame.at - origin).collect()
}

fn closed(client: &ExchangeClient<FakeWorker>) -> bool {
    matches!(
        client.try_request(invoke(PROBE_OP)),
        Err(ExchangeError::Closed)
    )
}

#[tokio::test(start_paused = true)]
async fn sole_owner_runs_one_exchange_at_a_time_in_session_order() {
    let worker = FakeWorker::new(GENERATION);
    worker.delay(PROBE_OP, SECOND);
    let rig = rig(&worker);
    let clone = rig.client.clone();
    let origin = Instant::now();
    let replies = [
        spawn_reply(accept(&rig.client, invoke(PROBE_OP), "the first invoke")),
        spawn_reply(accept(&clone, invoke(PROBE_OP), "a cloned client's invoke")),
        spawn_reply(accept(&rig.client, invoke(PROBE_OP), "the third invoke")),
    ];
    for reply in replies {
        let (outcome, _) = settled(reply).await;
        assert_eq!(
            outcome.map(|delivered| delivered.reply).ok(),
            Some(json!({"op": PROBE_OP})),
            "every invoke is answered with its own result"
        );
    }

    let frames = worker.frames();
    let ids: Vec<&str> = frames
        .iter()
        .map(|frame| frame.operation_id.as_str())
        .collect();
    assert_eq!(
        ids,
        ["7:1", "7:2", "7:3"],
        "the one session numbers every frame in queue order"
    );
    assert_eq!(
        offsets(&frames, origin),
        [Duration::ZERO, SECOND, 2 * SECOND],
        "each exchange begins when the previous reply arrives"
    );
    assert_eq!(
        worker.max_in_flight(),
        1,
        "the link never carries two exchanges"
    );
}

#[tokio::test(start_paused = true)]
async fn a_queue_of_a_set_size_fills_at_exactly_that_size_and_then_refuses() {
    for capacity in [1, 6] {
        let worker = FakeWorker::new(GENERATION);
        worker.delay(PROBE_OP, 10 * SECOND);
        let (retire, _retires) = mpsc::unbounded_channel();
        let session = WorkerSession::new(GENERATION).expect("the generation is nonzero");
        let (_driver, client) = ExchangeDriver::spawn_fenced(
            worker.clone(),
            session,
            retire,
            StopFlag::new(),
            capacity,
        );
        let _first = spawn_reply(accept(&client, invoke(PROBE_OP), "the first invoke"));
        assert!(began(&worker, 1).await, "the first invoke is in flight");
        let mut waiting = Vec::new();
        let refusal = loop {
            match client.try_request(invoke(PROBE_OP)) {
                Ok(reply) => waiting.push(reply),
                Err(error) => break error,
            }
        };
        assert_eq!((waiting.len(), refusal), (capacity, ExchangeError::Busy));
        assert_eq!(worker.frames().len(), 1, "a refused request sends no frame");
    }
}

#[tokio::test(start_paused = true)]
async fn queue_holds_four_unbegun_requests_then_answers_busy_with_no_frame() {
    let worker = FakeWorker::new(GENERATION);
    worker.delay(PROBE_OP, 10 * SECOND);
    let rig = rig(&worker);
    let mut replies = vec![spawn_reply(accept(
        &rig.client,
        invoke(PROBE_OP),
        "the first invoke",
    ))];
    assert!(began(&worker, 1).await, "the first invoke is in flight");
    for _ in 0..QUEUE_DEPTH {
        replies.push(spawn_reply(accept(
            &rig.client,
            invoke(PROBE_OP),
            "an invoke queued behind the in-flight one",
        )));
    }

    let overflow = rig.client.try_request(invoke(PROBE_OP));
    assert_eq!(
        overflow.err(),
        Some(ExchangeError::Busy),
        "a fifth unbegun request finds the queue full"
    );
    assert_eq!(worker.frames().len(), 1, "Busy sends no frame");
    for reply in replies {
        let (outcome, _) = settled(reply).await;
        assert!(outcome.is_ok(), "every accepted request is answered");
    }
    assert_eq!(
        worker.frames().len(),
        1 + QUEUE_DEPTH,
        "each accepted request is written once and the Busy one never"
    );
}

#[tokio::test(start_paused = true)]
async fn drain_answers_queued_requests_closed_with_no_frame_and_no_effect() {
    let worker = FakeWorker::new(GENERATION);
    worker.delay(PROBE_OP, 5 * SECOND);
    let mut rig = rig(&worker);
    let in_flight = spawn_reply(accept(
        &rig.client,
        invoke(PROBE_OP),
        "the in-flight invoke",
    ));
    assert!(began(&worker, 1).await, "the invoke is in flight");
    let queued = [
        spawn_reply(accept(
            &rig.client,
            start("7:alpha:1", None),
            "a queued start",
        )),
        spawn_reply(accept(
            &rig.client,
            invoke("probe.other"),
            "a queued invoke",
        )),
    ];

    let state = timeout(SETTLE, rig.driver.drain())
        .await
        .expect("drain ends");
    assert_eq!(
        state,
        ExchangeState::Closed,
        "a drain whose in-flight request is answered ends Closed"
    );
    let (outcome, _) = settled(in_flight).await;
    assert!(outcome.is_ok(), "the in-flight invoke runs to its reply");
    for reply in queued {
        let (outcome, _) = settled(reply).await;
        assert_eq!(
            outcome.err(),
            Some(ExchangeError::Closed),
            "an unbegun request racing drain is answered Closed"
        );
    }
    assert_eq!(
        worker.ops(),
        [PROBE_OP],
        "no queued request reaches the link"
    );
    assert_eq!(
        worker.effects(),
        1,
        "only the in-flight invoke had an effect"
    );
    assert!(
        retires(&mut rig.retires).is_empty(),
        "a clean drain sends no Retire"
    );
    assert!(closed(&rig.client), "after drain the client answers Closed");
}

/// A request whose send held its queue permit while the stop drained the queue lands in the
/// buffer afterwards. The task is built directly so that item is already buffered while the
/// state reads `Stopping`, which is exactly what the task sees once the late send completes.
#[tokio::test(start_paused = true)]
async fn an_item_that_lands_after_the_stop_is_answered_closed_and_never_written() {
    let worker = FakeWorker::new(GENERATION);
    let (retire, _retires) = mpsc::unbounded_channel();
    let (queue, requests) = mpsc::channel(QUEUE_DEPTH);
    let (control, controls) = watch::channel(Control::Run);
    let state: SharedState = Arc::new(Mutex::new(ExchangeState::Stopping));
    let (reply, outcome) = oneshot::channel();
    queue
        .try_send(Item {
            request: poll("7:alpha:1"),
            reply: Reply(Some(reply)),
        })
        .unwrap_or_else(|_| panic!("the late item is buffered"));
    let task = Task {
        channel: worker.clone(),
        session: WorkerSession::new(GENERATION).expect("the generation is nonzero"),
        core: Core {
            generation: GENERATION,
            queue: requests,
            control: controls,
            state: Arc::clone(&state),
            retire,
            fence: StopFlag::new(),
            frames: 0,
            in_flight: Arc::default(),
        },
    };
    let task = tokio::spawn(task.run());

    let answered = timeout(SETTLE, outcome)
        .await
        .expect("the late item is answered")
        .expect("the late item's reply is sent");
    assert_eq!(
        answered.err(),
        Some(ExchangeError::Closed),
        "an item received while the worker is stopping is answered Closed"
    );
    assert!(
        worker.ops().is_empty(),
        "no frame reaches the stopping worker: {:?}",
        worker.ops()
    );
    control.send_replace(Control::Drain(None));
    let end = timeout(SETTLE, task)
        .await
        .expect("the drain ends the task")
        .expect("the task joins");
    assert_eq!(end, ExchangeState::Closed, "the drain still ends it Closed");
    drop(queue);
}

#[tokio::test(start_paused = true)]
async fn a_stopping_worker_gets_no_new_frame_and_keeps_its_link_until_the_drain() {
    let worker = FakeWorker::new(GENERATION);
    worker.delay(PROBE_OP, 5 * SECOND);
    let mut rig = rig(&worker);
    let in_flight = spawn_reply(accept(
        &rig.client,
        invoke(PROBE_OP),
        "the in-flight invoke",
    ));
    assert!(began(&worker, 1).await, "the invoke is in flight");
    let queued = spawn_reply(accept(&rig.client, poll("7:alpha:1"), "a queued poll"));

    rig.driver.stop_admission();
    run_ready().await;
    assert_eq!(
        rig.driver.state(),
        ExchangeState::Stopping,
        "a stopping worker's exchange admits nothing more"
    );
    assert!(closed(&rig.client), "a new request answers Closed");
    let (outcome, _) = settled(queued).await;
    assert_eq!(
        outcome.err(),
        Some(ExchangeError::Closed),
        "the unbegun poll is answered Closed"
    );
    let (outcome, _) = settled(in_flight).await;
    assert!(outcome.is_ok(), "the in-flight invoke runs to its reply");
    run_ready().await;
    assert!(
        Arc::strong_count(&worker.state) > 1,
        "the driver still holds the link after the in-flight reply"
    );
    assert_eq!(
        worker.ops(),
        [PROBE_OP],
        "only the in-flight frame was written"
    );

    let state = timeout(SETTLE, rig.driver.drain())
        .await
        .expect("drain ends");
    assert_eq!(
        state,
        ExchangeState::Closed,
        "the drain still ends it Closed"
    );
    assert_eq!(
        Arc::strong_count(&worker.state),
        1,
        "the drain released the link"
    );
    assert!(
        retires(&mut rig.retires).is_empty(),
        "a stop and a clean drain send no Retire"
    );
}

#[tokio::test(start_paused = true)]
async fn lost_reply_answers_queued_requests_closed_and_sends_one_retire() {
    let worker = FakeWorker::new(GENERATION);
    worker.script(PROBE_OP, &[Answer::Lost]);
    worker.delay(PROBE_OP, SECOND);
    let mut rig = rig(&worker);
    let in_flight = spawn_reply(accept(
        &rig.client,
        invoke(PROBE_OP),
        "the in-flight invoke",
    ));
    assert!(began(&worker, 1).await, "the invoke is in flight");
    let queued = [
        spawn_reply(accept(&rig.client, invoke(PROBE_OP), "a queued invoke")),
        spawn_reply(accept(&rig.client, poll("7:alpha:1"), "a queued poll")),
    ];

    let (outcome, _) = settled(in_flight).await;
    assert_eq!(
        outcome.err(),
        Some(ExchangeError::Unknown),
        "a lost reply is Unknown"
    );
    for reply in queued {
        let (outcome, _) = settled(reply).await;
        assert_eq!(
            outcome.err(),
            Some(ExchangeError::Closed),
            "an unbegun request is answered Closed at retirement"
        );
    }
    run_ready().await;
    assert_eq!(
        worker.ops(),
        [PROBE_OP],
        "nothing queued is written after the loss, and nothing is replayed"
    );
    assert_eq!(
        retires(&mut rig.retires),
        [retire(GENERATION)],
        "exactly one Retire names the generation"
    );
    assert_eq!(rig.driver.state(), ExchangeState::Retired);
    assert!(closed(&rig.client), "a retired client answers Closed");
}

#[tokio::test(start_paused = true)]
async fn drain_holds_a_wedged_invoke_thirty_seconds_then_retires() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let worker = FakeWorker::new(GENERATION);
    worker.script(PROBE_OP, &[Answer::Wedged]);
    let mut rig = rig(&worker);
    let origin = Instant::now();
    let in_flight = spawn_reply(accept(
        &rig.client,
        invoke(PROBE_OP),
        "the in-flight invoke",
    ));
    assert!(began(&worker, 1).await, "the invoke is in flight");
    sleep(10 * SECOND).await;

    let drain_at = Instant::now();
    let state = timeout(SETTLE, rig.driver.drain())
        .await
        .expect("drain ends");
    assert_eq!(
        state,
        ExchangeState::Retired,
        "a request cut at the drain bound retires the generation"
    );
    assert_eq!(
        Instant::now() - drain_at,
        DRAIN_BOUND,
        "the 300 s invoke is held 30 s past the drain, not to its own deadline"
    );
    assert!(
        Instant::now() - drain_at < Duration::from_secs(35),
        "the whole drain stays under 35 s"
    );
    let (outcome, at) = settled(in_flight).await;
    assert_eq!(
        outcome.err(),
        Some(ExchangeError::Unknown),
        "the cut request is Unknown"
    );
    assert_eq!(at - origin, 10 * SECOND + DRAIN_BOUND);
    assert!(
        worker.dropped(),
        "the cut exchange is dropped, not left on the link"
    );
    assert_eq!(retires(&mut rig.retires), [retire(GENERATION)]);
}

#[tokio::test(start_paused = true)]
async fn drain_holds_a_periodic_request_only_to_its_own_deadline() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let worker = FakeWorker::new(GENERATION);
    worker.script(POLL, &[Answer::Wedged]);
    let mut rig = rig(&worker);
    let origin = Instant::now();
    let in_flight = spawn_reply(accept(&rig.client, poll("7:alpha:1"), "the in-flight poll"));
    assert!(began(&worker, 1).await, "the poll is in flight");
    sleep(100 * SECOND).await;

    let state = timeout(SETTLE, rig.driver.drain())
        .await
        .expect("drain ends");
    assert_eq!(
        state,
        ExchangeState::Retired,
        "the cut poll retires the generation"
    );
    assert_eq!(
        Instant::now() - origin,
        PERIODIC_DEADLINE,
        "the poll is cut at its own 120 s deadline, 20 s after the drain began"
    );
    let (outcome, at) = settled(in_flight).await;
    assert_eq!(outcome.err(), Some(ExchangeError::Unknown));
    assert_eq!(at - origin, PERIODIC_DEADLINE);
    assert_eq!(retires(&mut rig.retires), [retire(GENERATION)]);
}

#[tokio::test(start_paused = true)]
async fn wedged_periodic_request_is_unknown_at_its_deadline_then_retires() {
    let worker = FakeWorker::new(GENERATION);
    worker.script(POLL, &[Answer::Wedged]);
    let mut rig = rig(&worker);
    let origin = Instant::now();
    let in_flight = spawn_reply(accept(&rig.client, poll("7:alpha:1"), "the poll"));
    assert!(began(&worker, 1).await, "the poll is in flight");

    let (outcome, at) = settled(in_flight).await;
    assert_eq!(
        outcome.err(),
        Some(ExchangeError::Unknown),
        "a wedged periodic request is Unknown"
    );
    assert_eq!(at - origin, PERIODIC_DEADLINE, "at the periodic deadline");
    run_ready().await;
    assert_eq!(retires(&mut rig.retires), [retire(GENERATION)]);
    assert_eq!(rig.driver.state(), ExchangeState::Retired);
    assert!(worker.dropped(), "the wedged exchange is dropped");
    assert!(closed(&rig.client), "a retired client answers Closed");
}

#[tokio::test(start_paused = true)]
async fn wedged_invoke_is_unknown_at_three_hundred_seconds_then_retires() {
    let worker = FakeWorker::new(GENERATION);
    worker.script(PROBE_OP, &[Answer::Wedged]);
    let mut rig = rig(&worker);
    let origin = Instant::now();
    let in_flight = spawn_reply(accept(&rig.client, invoke(PROBE_OP), "the invoke"));
    assert!(began(&worker, 1).await, "the invoke is in flight");

    let (outcome, at) = settled(in_flight).await;
    assert_eq!(
        outcome.err(),
        Some(ExchangeError::Unknown),
        "a wedged invoke is Unknown"
    );
    assert_eq!(
        at - origin,
        INVOKE_DEADLINE,
        "at the 300 s command deadline"
    );
    run_ready().await;
    assert_eq!(retires(&mut rig.retires), [retire(GENERATION)]);
    assert_eq!(rig.driver.state(), ExchangeState::Retired);
}

#[tokio::test(start_paused = true)]
async fn lend_runs_one_sequence_on_the_owned_link_and_session() {
    let worker = FakeWorker::new(GENERATION);
    let mut rig = rig(&worker);
    let (first, _) = settled(spawn_reply(accept(
        &rig.client,
        invoke(PROBE_OP),
        "the invoke before the lend",
    )))
    .await;
    assert!(first.is_ok(), "the invoke before the lend is answered");

    let sequence = lend(|channel: &mut FakeWorker, session: &mut WorkerSession| {
        Box::pin(async move {
            let one =
                perform_recovery_invoke(channel, session, "probe.lend_one", json!({})).await?;
            let two =
                perform_recovery_invoke(channel, session, "probe.lend_two", json!({})).await?;
            Ok(json!([one, two]))
        }) as LendFuture<'_>
    });
    let (outcome, _) = settled(spawn_reply(accept(
        &rig.client,
        Request::Lend(sequence),
        "the lend",
    )))
    .await;
    assert_eq!(
        outcome.map(|delivered| delivered.reply).ok(),
        Some(json!([{"op": "probe.lend_one"}, {"op": "probe.lend_two"}])),
        "the lend's sequence returns its own value"
    );
    let frames = worker.frames();
    let ids: Vec<&str> = frames
        .iter()
        .map(|frame| frame.operation_id.as_str())
        .collect();
    assert_eq!(
        ids,
        ["7:1", "7:2", "7:3"],
        "the lend runs on the owned session, numbered after the invoke before it"
    );
    assert_eq!(worker.ops(), [PROBE_OP, "probe.lend_one", "probe.lend_two"]);
    assert!(
        retires(&mut rig.retires).is_empty(),
        "a completed lend retires nothing"
    );
}

#[tokio::test(start_paused = true)]
async fn wedged_lend_is_unknown_at_three_hundred_seconds_then_retires() {
    let worker = FakeWorker::new(GENERATION);
    worker.script("probe.lend_one", &[Answer::Wedged]);
    let mut rig = rig(&worker);
    let origin = Instant::now();
    let sequence = lend(|channel: &mut FakeWorker, session: &mut WorkerSession| {
        Box::pin(async move {
            perform_recovery_invoke(channel, session, "probe.lend_one", json!({})).await
        }) as LendFuture<'_>
    });
    let in_flight = spawn_reply(accept(&rig.client, Request::Lend(sequence), "the lend"));
    assert!(began(&worker, 1).await, "the lend's invoke is in flight");

    let (outcome, at) = settled(in_flight).await;
    assert_eq!(
        outcome.err(),
        Some(ExchangeError::Unknown),
        "a wedged lend is Unknown"
    );
    assert_eq!(at - origin, LEND_DEADLINE, "at the 300 s lend deadline");
    run_ready().await;
    assert_eq!(retires(&mut rig.retires), [retire(GENERATION)]);
    assert!(worker.dropped(), "the wedged lend is dropped");
}

#[tokio::test(start_paused = true)]
async fn periodic_frames_carry_the_fixed_params_and_the_budget_at_dispatch() {
    let worker = FakeWorker::new(GENERATION);
    worker.delay(PROBE_OP, 3 * SECOND);
    for op in [SCHEDULE, START, POLL] {
        worker.delay(op, SECOND);
    }
    let rig = rig(&worker);
    let origin = Instant::now();
    let blocker = spawn_reply(accept(&rig.client, invoke(PROBE_OP), "the blocking invoke"));
    assert!(began(&worker, 1).await, "the blocking invoke is in flight");
    let schedule = Request::Periodic(PeriodicRequest::Schedule {
        generation: GENERATION,
        bound_natives: vec!["probe-native".to_owned()],
    });
    let replies = [
        blocker,
        spawn_reply(accept(&rig.client, schedule, "the schedule")),
        spawn_reply(accept(
            &rig.client,
            start("7:alpha:1", None),
            "an open start",
        )),
        spawn_reply(accept(
            &rig.client,
            start_skipping("7:alpha:2", Some(origin + 10 * SECOND), &["scope-a"]),
            "a budgeted start",
        )),
        spawn_reply(accept(&rig.client, poll("7:alpha:2"), "the poll")),
    ];
    let mut outcomes = Vec::new();
    for reply in replies {
        outcomes.push(settled(reply).await.0);
    }

    let frames = worker.frames();
    assert_eq!(worker.ops(), [PROBE_OP, SCHEDULE, START, START, POLL]);
    let params: Vec<&Value> = frames.iter().map(|frame| &frame.params).collect();
    assert_eq!(
        params[1],
        &json!({"generation": GENERATION, "bound_natives": ["probe-native"]}),
        "periodic.schedule carries the generation and the bound natives"
    );
    assert_eq!(
        params[2],
        &json!({
            "group": GROUP,
            "attempt": "7:alpha:1",
            "segment": 0,
            "deadline_ms": null,
            "skip_scopes": [],
        }),
        "a start with no iteration timeout carries deadline_ms null and no skipped scope"
    );
    assert_eq!(
        params[3],
        &json!({
            "group": GROUP,
            "attempt": "7:alpha:2",
            "segment": 0,
            "deadline_ms": 5_000,
            "skip_scopes": ["scope-a"],
        }),
        "the budget is computed when the frame is written at 5 s, not when it was queued, \
         and the skipped scopes are carried"
    );
    assert_eq!(
        params[4],
        &json!({"group": GROUP, "attempt": "7:alpha:2", "segment": 0}),
        "periodic.poll carries the group, attempt and segment"
    );
    let budgeted = outcomes[3].clone().expect("the budgeted start is answered");
    assert_eq!(
        budgeted.reply,
        json!({"status": "started", "start_wait_ms": 0})
    );
    assert_eq!(
        budgeted.dispatched_at - origin,
        5 * SECOND,
        "dispatched_at is when the frame was written"
    );
    assert_eq!(
        budgeted.received_at - origin,
        6 * SECOND,
        "received_at is when the reply was read"
    );
}

#[tokio::test(start_paused = true)]
async fn start_past_its_iteration_deadline_is_expired_with_no_frame() {
    let worker = FakeWorker::new(GENERATION);
    worker.delay(PROBE_OP, 3 * SECOND);
    let mut rig = rig(&worker);
    let origin = Instant::now();
    let blocker = spawn_reply(accept(&rig.client, invoke(PROBE_OP), "the blocking invoke"));
    assert!(began(&worker, 1).await, "the blocking invoke is in flight");
    let expired = spawn_reply(accept(
        &rig.client,
        start("7:alpha:1", Some(origin + 2 * SECOND)),
        "a start whose budget ends while it waits",
    ));
    let after = spawn_reply(accept(&rig.client, poll("7:alpha:1"), "a later poll"));

    assert!(
        settled(blocker).await.0.is_ok(),
        "the blocking invoke is answered"
    );
    let (outcome, _) = settled(expired).await;
    assert_eq!(
        outcome.err(),
        Some(ExchangeError::Expired),
        "a start whose budget is spent at dispatch is Expired"
    );
    let (later, _) = settled(after).await;
    assert!(
        later.is_ok(),
        "an Expired start does not retire the exchange"
    );
    assert_eq!(
        worker.ops(),
        [PROBE_OP, POLL],
        "the expired start writes no frame"
    );
    assert_eq!(worker.effects(), 1, "the expired segment never ran");
    assert!(retires(&mut rig.retires).is_empty());
    assert_eq!(rig.driver.state(), ExchangeState::Open);
}

#[tokio::test(start_paused = true)]
async fn refused_results_and_refusals_are_definite_and_keep_the_exchange_open() {
    let worker = FakeWorker::new(GENERATION);
    let refused = json!({"status": "refused", "reason": "out_of_order"});
    worker.with(|state| state.start_result = Some(refused.clone()));
    worker.script(PROBE_OP, &[Answer::NotReady]);
    let mut rig = rig(&worker);

    let (result, _) = settled(spawn_reply(accept(
        &rig.client,
        start("7:alpha:1", None),
        "the start",
    )))
    .await;
    assert_eq!(
        result.map(|delivered| delivered.reply).ok(),
        Some(refused),
        "a refused op result is delivered as a reply"
    );
    let (not_ready, _) = settled(spawn_reply(accept(
        &rig.client,
        invoke(PROBE_OP),
        "the refused invoke",
    )))
    .await;
    assert_eq!(
        not_ready.err(),
        Some(ExchangeError::Refused(ErrorBody {
            code: "not_ready".to_owned(),
            message: "worker is not ready".to_owned(),
        })),
        "an envelope refusal is Refused, before any effect"
    );
    let (next, _) = settled(spawn_reply(accept(
        &rig.client,
        invoke(PROBE_OP),
        "the next invoke",
    )))
    .await;
    assert!(
        next.is_ok(),
        "the exchange keeps serving after definite refusals"
    );
    assert!(
        retires(&mut rig.retires).is_empty(),
        "a definite refusal retires nothing"
    );
    assert_eq!(rig.driver.state(), ExchangeState::Open);
}

#[tokio::test(start_paused = true)]
async fn periodic_op_failed_is_returned_and_retires() {
    let worker = FakeWorker::new(GENERATION);
    worker.script(POLL, &[Answer::OpFailed]);
    worker.delay(POLL, SECOND);
    let mut rig = rig(&worker);
    let in_flight = spawn_reply(accept(&rig.client, poll("7:alpha:1"), "the poll"));
    assert!(began(&worker, 1).await, "the poll is in flight");
    let queued = spawn_reply(accept(&rig.client, invoke(PROBE_OP), "a queued invoke"));

    let (outcome, _) = settled(in_flight).await;
    assert_eq!(
        outcome.err(),
        Some(ExchangeError::OpFailed(ErrorBody {
            code: "op_failed".to_owned(),
            message: "probe raised".to_owned(),
        })),
        "a periodic op that raised is returned as OpFailed, an ambiguous outcome"
    );
    let (queued, _) = settled(queued).await;
    assert_eq!(queued.err(), Some(ExchangeError::Closed));
    run_ready().await;
    assert_eq!(
        worker.ops(),
        [POLL],
        "nothing follows the raised periodic op"
    );
    assert_eq!(retires(&mut rig.retires), [retire(GENERATION)]);
    assert_eq!(rig.driver.state(), ExchangeState::Retired);
}

#[tokio::test(start_paused = true)]
async fn the_port_reports_a_periodic_op_failed_as_unknown_and_retires() {
    let worker = FakeWorker::new(GENERATION);
    worker.script(POLL, &[Answer::OpFailed]);
    let mut rig = rig(&worker);

    let outcome = timeout(
        SETTLE,
        rig.client.request(PeriodicRequest::Poll {
            group: GROUP.to_owned(),
            attempt: "7:alpha:1".to_owned(),
            segment: 0,
        }),
    )
    .await
    .ok();
    assert_eq!(
        outcome,
        Some(Err(PortError::Unknown)),
        "the periodic driver sees a raised periodic op as Unknown, never Refused"
    );
    run_ready().await;
    assert_eq!(worker.ops(), [POLL], "the poll reached the worker once");
    assert_eq!(retires(&mut rig.retires), [retire(GENERATION)]);
    assert_eq!(rig.driver.state(), ExchangeState::Retired);
}

#[tokio::test(start_paused = true)]
async fn invoke_op_failed_is_returned_and_keeps_the_exchange_open() {
    let worker = FakeWorker::new(GENERATION);
    worker.script(PROBE_OP, &[Answer::OpFailed]);
    let mut rig = rig(&worker);

    let (failed, _) = settled(spawn_reply(accept(
        &rig.client,
        invoke(PROBE_OP),
        "the failing invoke",
    )))
    .await;
    assert_eq!(
        failed.err(),
        Some(ExchangeError::OpFailed(ErrorBody {
            code: "op_failed".to_owned(),
            message: "probe raised".to_owned(),
        })),
        "a non-periodic op failure is the caller's to classify"
    );
    let (next, _) = settled(spawn_reply(accept(
        &rig.client,
        invoke(PROBE_OP),
        "the next invoke",
    )))
    .await;
    assert!(next.is_ok(), "the exchange keeps serving");
    assert!(retires(&mut rig.retires).is_empty());
    assert_eq!(rig.driver.state(), ExchangeState::Open);
}

fn counting_registry() -> Arc<Registry> {
    Arc::new(Registry::new(vec![GroupSpec {
        group: GROUP.to_owned(),
        origin: GroupOrigin::WorkerRow,
        segments: vec![SegmentSpec::Python {
            steps: vec!["count".to_owned()],
        }],
        slots: Vec::new(),
        node_slots: None,
        hub_only: false,
        iteration_timeout: None,
        cadence: Cadence {
            first_run: Duration::ZERO,
            next: 60 * SECOND,
        },
    }]))
}

fn periodic_driver() -> periodic::DriverHandle {
    periodic::start(
        RunnerMode::Rust,
        counting_registry(),
        AdmissionDeps { hub: true },
    )
    .expect("Rust mode starts the periodic driver")
}

fn attach(handle: &periodic::DriverHandle, rig: &Rig, generation: u64) {
    handle.attach(Attachment {
        generation,
        port: Arc::new(rig.client.clone()),
        succeeded: BTreeSet::new(),
        owner_proof: None,
        held: BTreeMap::new(),
    });
}

/// Both generations of a replacement, kept alive for the rest of the test.
struct Replacement {
    old: FakeWorker,
    new: FakeWorker,
    effects: Arc<AtomicU32>,
    _handle: periodic::DriverHandle,
    _exchanges: (Rig, Rig),
}

impl Replacement {
    fn effects(&self) -> u32 {
        self.effects.load(Ordering::SeqCst)
    }
}

/// Runs generation 1 until its exchange retires, then plays the supervisor's Retire arm:
/// detach it and attach generation 2, whose first run is 60 s out. Returns after 59 s of
/// generation 2.
async fn replace_after_a_lost_reply(lost_op: &str) -> Replacement {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let effects = Arc::new(AtomicU32::new(0));
    let old = FakeWorker::sharing(1, &effects, 0);
    old.script(lost_op, &[Answer::Lost]);
    let handle = periodic_driver();
    let mut first = rig(&old);
    attach(&handle, &first, 1);

    let retired = timeout(10 * SECOND, first.retires.recv())
        .await
        .ok()
        .flatten();
    assert_eq!(
        retired,
        Some(retire(1)),
        "the lost {lost_op} reply retires generation 1"
    );
    assert_eq!(
        effects.load(Ordering::SeqCst),
        1,
        "the start reached the worker and the segment ran once"
    );
    assert_eq!(first.driver.state(), ExchangeState::Retired);

    handle.detach(1);
    let new = FakeWorker::sharing(2, &effects, 60_000);
    let second = rig(&new);
    attach(&handle, &second, 2);
    sleep(59 * SECOND).await;
    Replacement {
        old,
        new,
        effects,
        _handle: handle,
        _exchanges: (first, second),
    }
}

#[tokio::test(start_paused = true)]
async fn lost_start_reply_retires_and_no_generation_replays_the_attempt() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let replaced = replace_after_a_lost_reply(START).await;
    assert_eq!(
        replaced.effects(),
        1,
        "the segment's effect happened at most once before the new first-run due"
    );
    assert_eq!(
        replaced.old.ops(),
        [SCHEDULE, START],
        "the retired link never carries the attempt again"
    );
    assert!(
        replaced.new.start_attempts().is_empty(),
        "the new generation sends no start for the old attempt"
    );

    sleep(2 * SECOND).await;
    let attempts = replaced.new.start_attempts();
    assert_eq!(
        attempts.len(),
        1,
        "the new generation starts at its own first-run due"
    );
    assert!(
        attempts[0].starts_with("2:alpha:"),
        "with an attempt of its own generation: {attempts:?}"
    );
    assert_eq!(replaced.effects(), 2);
}

#[tokio::test(start_paused = true)]
async fn lost_terminal_poll_reply_retires_with_the_effect_exactly_once() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let replaced = replace_after_a_lost_reply(POLL).await;
    assert_eq!(
        replaced.effects(),
        1,
        "the finished segment ran exactly once, with no re-run in either generation"
    );
    assert_eq!(
        replaced.old.ops(),
        [SCHEDULE, START, POLL],
        "the lost poll is the retired link's last frame"
    );
    assert!(
        replaced.new.start_attempts().is_empty(),
        "nothing starts before the first-run due"
    );

    sleep(2 * SECOND).await;
    assert_eq!(
        replaced.new.start_attempts().len(),
        1,
        "the new generation starts at its own first-run due"
    );
    assert_eq!(replaced.effects(), 2);
}

#[tokio::test(start_paused = true)]
async fn stale_retire_is_ignored_and_the_successor_keeps_serving() {
    assert!(
        retire_applies(retire(2), Some(2)),
        "a Retire for the attached generation applies"
    );
    assert!(
        !retire_applies(retire(1), Some(2)),
        "a late Retire from a replaced generation is ignored"
    );
    assert!(
        !retire_applies(retire(2), None),
        "with nothing attached nothing is retired"
    );

    let old = FakeWorker::new(1);
    old.script(PROBE_OP, &[Answer::Lost]);
    old.delay(PROBE_OP, 5 * SECOND);
    let new = FakeWorker::new(2);
    let mut first = rig(&old);
    let mut second = rig(&new);
    let late = spawn_reply(accept(
        &first.client,
        invoke(PROBE_OP),
        "generation 1's invoke",
    ));
    let (outcome, _) = settled(late).await;
    assert_eq!(outcome.err(), Some(ExchangeError::Unknown));
    run_ready().await;
    let late_retires = retires(&mut first.retires);
    assert_eq!(
        late_retires,
        [retire(1)],
        "generation 1 retires itself late"
    );
    assert!(
        late_retires
            .iter()
            .all(|late| !retire_applies(*late, Some(2))),
        "with generation 2 attached its Retire is stale"
    );

    let (served, _) = settled(spawn_reply(accept(
        &second.client,
        invoke(PROBE_OP),
        "generation 2's invoke",
    )))
    .await;
    assert!(served.is_ok(), "the successor keeps serving");
    assert_eq!(second.driver.state(), ExchangeState::Open);
    assert!(retires(&mut second.retires).is_empty());
}

#[tokio::test(start_paused = true)]
async fn lease_loss_retires_aborts_the_in_flight_request_and_joins_within_five_seconds() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let worker = FakeWorker::new(GENERATION);
    worker.script(PROBE_OP, &[Answer::Wedged]);
    let mut rig = rig(&worker);
    let in_flight = spawn_reply(accept(
        &rig.client,
        invoke(PROBE_OP),
        "the in-flight invoke",
    ));
    assert!(began(&worker, 1).await, "the invoke is in flight");
    let queued = [
        spawn_reply(accept(
            &rig.client,
            start("7:alpha:1", None),
            "a queued start",
        )),
        spawn_reply(accept(&rig.client, invoke(PROBE_OP), "a queued invoke")),
    ];
    sleep(SECOND).await;

    let lost_at = Instant::now();
    let state = timeout(SETTLE, rig.driver.lease_lost())
        .await
        .expect("lease loss ends");
    assert_eq!(
        state,
        ExchangeState::Retired,
        "lease loss retires the generation"
    );
    assert!(
        Instant::now() - lost_at <= LEASE_LOSS_BOUND,
        "the driver is joined within 5 s"
    );
    let (outcome, _) = settled(in_flight).await;
    assert_eq!(
        outcome.err(),
        Some(ExchangeError::Unknown),
        "the aborted in-flight request is Unknown"
    );
    for reply in queued {
        let (outcome, _) = settled(reply).await;
        assert_eq!(outcome.err(), Some(ExchangeError::Closed));
    }
    assert!(worker.dropped(), "the in-flight exchange is aborted");
    assert_eq!(worker.ops(), [PROBE_OP], "nothing queued is written");
    assert_eq!(worker.effects(), 0, "neither queued request had an effect");
    assert_eq!(retires(&mut rig.retires), [retire(GENERATION)]);
    assert!(
        closed(&rig.client),
        "after lease loss the client answers Closed"
    );
}

/// How far one starving poll moves the paused clock.
const STARVE_STEP: Duration = Duration::from_millis(100);
/// The starving polls after which a lent sequence gives up and finishes, so a backstop that
/// never fires fails an assertion instead of hanging the test.
const STARVE_POLL_LIMIT: u32 = 10_000;

/// A lent sequence that, once `armed`, keeps its driver task from ever seeing a control
/// change. Each poll spends the task's whole cooperative budget, so the driver's select
/// answers `Pending` on every other arm, and moves the paused clock on by [`STARVE_STEP`],
/// since a task that never idles leaves the paused clock still. Before it is armed it waits
/// for the control change that wakes the driver. It never finishes before
/// [`STARVE_POLL_LIMIT`] polls.
fn starve_the_driver(
    armed: Arc<AtomicBool>,
    polls: Arc<AtomicU32>,
) -> impl std::future::Future<Output = Result<Value, WorkerCallError>> + Send {
    std::future::poll_fn(move |cx| {
        if !armed.load(Ordering::SeqCst) {
            return std::task::Poll::Pending;
        }
        if polls.fetch_add(1, Ordering::SeqCst) >= STARVE_POLL_LIMIT {
            return std::task::Poll::Ready(Ok(Value::Null));
        }
        for _ in 0..1_000 {
            let mut spend = std::pin::pin!(tokio::task::consume_budget());
            if spend.as_mut().poll(cx).is_pending() {
                break;
            }
        }
        let mut advance = std::pin::pin!(tokio::time::advance(STARVE_STEP));
        let _ = advance.as_mut().poll(cx);
        std::task::Poll::Pending
    })
}

#[tokio::test(start_paused = true)]
async fn lease_loss_aborts_an_unresponsive_task_and_answers_queued_requests_closed() {
    let worker = FakeWorker::new(GENERATION);
    let mut rig = rig(&worker);
    let armed = Arc::new(AtomicBool::new(false));
    let polls = Arc::new(AtomicU32::new(0));
    let starving = (Arc::clone(&armed), Arc::clone(&polls));
    let sequence = lend(move |_: &mut FakeWorker, _: &mut WorkerSession| {
        Box::pin(starve_the_driver(starving.0, starving.1)) as LendFuture<'_>
    });
    let in_flight = spawn_reply(accept(&rig.client, Request::Lend(sequence), "the lend"));
    run_ready().await;
    let queued = [
        spawn_reply(accept(
            &rig.client,
            start("7:alpha:1", None),
            "a queued start",
        )),
        spawn_reply(accept(&rig.client, invoke(PROBE_OP), "a queued invoke")),
    ];
    run_ready().await;
    armed.store(true, Ordering::SeqCst);

    let lost_at = Instant::now();
    let state = timeout(SETTLE, rig.driver.lease_lost())
        .await
        .expect("lease loss ends");
    let waited = Instant::now() - lost_at;
    assert!(
        polls.load(Ordering::SeqCst) < STARVE_POLL_LIMIT,
        "the lent sequence was cut before it gave up"
    );
    assert!(
        waited >= LEASE_LOSS_BOUND,
        "the unresponsive task is aborted only once the lease-loss bound passes: {waited:?}"
    );
    assert_eq!(state, ExchangeState::Retired, "an aborted task is retired");
    let (outcome, _) = settled(in_flight).await;
    assert_eq!(
        outcome.err(),
        Some(ExchangeError::Unknown),
        "the request aborted in flight is Unknown"
    );
    for reply in queued {
        let (outcome, _) = settled(reply).await;
        assert_eq!(
            outcome.err(),
            Some(ExchangeError::Closed),
            "a request queued in an aborted task never began, so it is Closed"
        );
    }
    assert!(worker.frames().is_empty(), "nothing queued is written");
    assert_eq!(worker.effects(), 0, "neither queued request had an effect");
    assert_eq!(retires(&mut rig.retires), [retire(GENERATION)]);
    assert!(closed(&rig.client), "the aborted exchange answers Closed");
}

/// A lent sequence that waits for `fired`, then panics and takes its driver task with it.
async fn die_when_fired(
    fired: tokio::sync::oneshot::Receiver<()>,
) -> Result<Value, WorkerCallError> {
    let _ = fired.await;
    panic!("the lent sequence dies");
}

#[tokio::test(start_paused = true)]
async fn a_driver_task_that_dies_answers_queued_requests_closed_and_retires_once() {
    let worker = FakeWorker::new(GENERATION);
    let mut rig = rig(&worker);
    let (fire, fired) = tokio::sync::oneshot::channel::<()>();
    let sequence = lend(move |_: &mut FakeWorker, _: &mut WorkerSession| {
        Box::pin(die_when_fired(fired)) as LendFuture<'_>
    });
    let in_flight = spawn_reply(accept(&rig.client, Request::Lend(sequence), "the lend"));
    run_ready().await;
    let queued = [
        spawn_reply(accept(
            &rig.client,
            start("7:alpha:1", None),
            "a queued start",
        )),
        spawn_reply(accept(&rig.client, invoke(PROBE_OP), "a queued invoke")),
    ];
    let _ = fire.send(());
    run_ready().await;

    let state = timeout(SETTLE, rig.driver.lease_lost())
        .await
        .expect("lease loss ends");
    assert_eq!(state, ExchangeState::Retired, "a dead task is retired");
    let (outcome, _) = settled(in_flight).await;
    assert_eq!(
        outcome.err(),
        Some(ExchangeError::Unknown),
        "the request that died in flight is Unknown"
    );
    for reply in queued {
        let (outcome, _) = settled(reply).await;
        assert_eq!(
            outcome.err(),
            Some(ExchangeError::Closed),
            "a request queued in a dead task never began, so it is Closed"
        );
    }
    assert!(worker.frames().is_empty(), "nothing queued is written");
    assert_eq!(worker.effects(), 0, "neither queued request had an effect");
    assert_eq!(retires(&mut rig.retires), [retire(GENERATION)]);
    assert!(closed(&rig.client), "the dead exchange answers Closed");
}

#[tokio::test(start_paused = true)]
async fn dropping_a_live_driver_retires_the_generation_once() {
    let worker = FakeWorker::new(GENERATION);
    worker.script(PROBE_OP, &[Answer::Wedged]);
    let Rig {
        driver,
        client,
        retires: mut retire_requests,
    } = rig(&worker);
    let in_flight = spawn_reply(accept(&client, invoke(PROBE_OP), "the in-flight invoke"));
    assert!(began(&worker, 1).await, "the invoke is in flight");
    let queued = [
        spawn_reply(accept(&client, start("7:alpha:1", None), "a queued start")),
        spawn_reply(accept(&client, invoke(PROBE_OP), "a queued invoke")),
    ];

    drop(driver);
    assert!(closed(&client), "a dropped driver admits nothing more");
    let (outcome, _) = settled(in_flight).await;
    assert_eq!(
        outcome.err(),
        Some(ExchangeError::Unknown),
        "the aborted in-flight request is Unknown"
    );
    for reply in queued {
        let (outcome, _) = settled(reply).await;
        assert_eq!(outcome.err(), Some(ExchangeError::Closed));
    }
    assert!(worker.dropped(), "the in-flight exchange is aborted");
    assert_eq!(worker.ops(), [PROBE_OP], "nothing queued is written");
    assert_eq!(
        retires(&mut retire_requests),
        [retire(GENERATION)],
        "the supervisor is asked to replace the worker exactly once"
    );
}

#[tokio::test(start_paused = true)]
async fn dropping_a_drained_driver_sends_no_retire() {
    let worker = FakeWorker::new(GENERATION);
    let mut rig = rig(&worker);
    let state = timeout(SETTLE, rig.driver.drain())
        .await
        .expect("the drain ends");
    assert_eq!(state, ExchangeState::Closed);
    run_ready().await;
    assert!(
        retires(&mut rig.retires).is_empty(),
        "a drained driver's drop retires nothing"
    );
}

#[tokio::test(start_paused = true)]
async fn invoke_past_its_not_after_sends_no_frame_and_answers_expired() {
    let worker = FakeWorker::new(GENERATION);
    let mut rig = rig(&worker);
    let passed = Instant::now();
    tokio::time::advance(SECOND).await;
    let expired = spawn_reply(accept(
        &rig.client,
        invoke_until(PROBE_OP, passed),
        "an invoke whose not_after has passed",
    ));
    let after = spawn_reply(accept(&rig.client, invoke(PROBE_OP), "a later invoke"));

    let (outcome, _) = settled(expired).await;
    assert_eq!(
        outcome.err(),
        Some(ExchangeError::Expired),
        "an invoke whose not_after has passed is Expired"
    );
    let (later, _) = settled(after).await;
    assert!(later.is_ok(), "an Expired invoke keeps the exchange open");
    assert_eq!(
        worker.ops(),
        [PROBE_OP],
        "the expired invoke writes no frame, so only the later invoke reached the worker"
    );
    assert_eq!(worker.effects(), 1, "only the later invoke ran");
    assert!(retires(&mut rig.retires).is_empty());
    assert_eq!(rig.driver.state(), ExchangeState::Open);
}

#[tokio::test(start_paused = true)]
async fn queued_invoke_whose_not_after_passes_while_waiting_is_never_written() {
    let worker = FakeWorker::new(GENERATION);
    worker.delay(PROBE_OP, 3 * SECOND);
    let mut rig = rig(&worker);
    let origin = Instant::now();
    let blocker = spawn_reply(accept(&rig.client, invoke(PROBE_OP), "the blocking invoke"));
    assert!(began(&worker, 1).await, "the blocking invoke is in flight");
    let waiting = spawn_reply(accept(
        &rig.client,
        invoke_until("probe.late", origin + 2 * SECOND),
        "an invoke whose not_after passes while it waits",
    ));

    assert!(
        settled(blocker).await.0.is_ok(),
        "the blocking invoke is answered"
    );
    let (outcome, _) = settled(waiting).await;
    assert_eq!(
        outcome.err(),
        Some(ExchangeError::Expired),
        "the queued invoke's not_after passed before its frame could be written"
    );
    assert_eq!(
        worker.ops(),
        [PROBE_OP],
        "the queued invoke is never written"
    );
    assert_eq!(worker.effects(), 1, "the queued op never ran");
    assert!(retires(&mut rig.retires).is_empty());
}

#[tokio::test(start_paused = true)]
async fn client_reports_the_generation_its_exchange_serves() {
    let worker = FakeWorker::new(GENERATION);
    let rig = rig(&worker);
    assert_eq!(rig.driver.generation(), GENERATION);
    assert_eq!(
        rig.client.generation(),
        GENERATION,
        "the client names the generation it is bound to"
    );
    assert_eq!(
        rig.client.clone().generation(),
        GENERATION,
        "a cloned client is bound to the same generation"
    );
}

#[path = "tests/fence.rs"]
mod fence;

/// A written periodic op whose worker stalls 35 s is still in flight, retires nothing and keeps
/// the generation open; only a stall past 120 s cuts it and retires the generation.
#[tokio::test(start_paused = true)]
async fn a_written_periodic_op_stalled_35_s_retires_nothing_and_is_cut_at_120_s() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let worker = FakeWorker::new(GENERATION);
    worker.script(POLL, &[Answer::Wedged]);
    let mut rig = rig(&worker);
    let origin = Instant::now();
    let in_flight = spawn_reply(accept(&rig.client, poll("7:alpha:1"), "the poll"));
    assert!(began(&worker, 1).await, "the poll is in flight");

    sleep(35 * SECOND).await;
    run_ready().await;
    assert!(
        retires(&mut rig.retires).is_empty(),
        "a 35 s stall retires nothing"
    );
    assert_eq!(rig.driver.state(), ExchangeState::Open);
    assert!(
        !in_flight.is_finished(),
        "the poll is still in flight at 35 s"
    );

    let (outcome, at) = settled(in_flight).await;
    assert_eq!(outcome.err(), Some(ExchangeError::Unknown));
    assert_eq!(at - origin, 120 * SECOND, "the poll is cut at 120 s");
    run_ready().await;
    assert_eq!(retires(&mut rig.retires), [retire(GENERATION)]);
}
