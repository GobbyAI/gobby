//! The worker exchange: the one steady-state owner of a generation's worker link.
//!
//! At the supervisor's `Ready` arm the generation's link and session move into an
//! [`ExchangeDriver`], one task per generation. Every later caller reaches the worker through a
//! cloneable [`ExchangeClient`] over a bounded queue, so exactly one exchange is ever in flight
//! on the link. An ambiguous outcome (a lost or late reply, or a periodic `op_failed`) retires
//! the generation: queued requests are answered [`ExchangeError::Closed`] with no frame, and one
//! [`Retire`] goes to the supervisor, which replaces the worker. Nothing is ever replayed on a
//! generation's link.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};

use super::recovery::driver::RecoveryDriver;
use super::worker_channel::WorkerLink;
use super::worker_handshake::{
    COMMAND_REPLY_DEADLINE, ErrorBody, WorkerCallError, WorkerChannel, WorkerSession,
    perform_recovery_invoke,
};
use super::worker_ops::{Dispatch, Unadmitted};
use crate::periodic::{
    Delivered, NativeFuture, NativeOutcome, PeriodicRequest, PortError, PortFuture, WorkerPort,
    agent_monitor,
};

/// Unbegun requests [`ExchangeDriver::spawn`] queues for tests; the daemon's own size is
/// [`QueueCapacity`](super::worker_queue::QueueCapacity). The one in-flight request is not counted.
pub const QUEUE_DEPTH: usize = 4;
/// The reply deadline of `periodic.schedule`, `periodic.start` and `periodic.poll`.
pub const PERIODIC_DEADLINE: Duration = Duration::from_secs(120);
/// The reply deadline of any other op invocation: the worker command deadline.
pub const INVOKE_DEADLINE: Duration = COMMAND_REPLY_DEADLINE;
/// The deadline of a whole lent sequence.
pub const LEND_DEADLINE: Duration = Duration::from_secs(300);
/// The bound on an unadmitted sequence, one sent before its caller's credential is proven. Its
/// caller's own deadline retires nothing, so the exchange cuts it here and retires the
/// generation. The worker answers its one unadmitted op within that op's own budget, so this
/// bound fires only on a stalled worker; 60 s keeps a stall under a minute from replacing it.
pub const UNADMITTED_BOUND: Duration = Duration::from_secs(60);
/// The exchange holds a written read-only frame for its reply up to this bound.
pub const READ_ONLY_BOUND: Duration = Duration::from_secs(60);
/// At drain, the in-flight request runs at most this long past the drain.
pub const DRAIN_BOUND: Duration = Duration::from_secs(30);
/// Lease loss aborts the in-flight request and joins the driver within this bound.
pub const LEASE_LOSS_BOUND: Duration = Duration::from_secs(5);

const SCHEDULE_OP: &str = "periodic.schedule";
const START_OP: &str = "periodic.start";
const POLL_OP: &str = "periodic.poll";
const READ_ONLY_OPS: &[&str] = &["workspace_spawns_in_flight", "terminal_spawns_in_doubt"];

/// The exchange's request to the supervisor to replace `generation`'s worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retire {
    pub generation: u64,
}

/// One exchange generation's stop fence. Once set, the driver writes no further frame for
/// that generation and every later call is refused; the next generation gets a fresh flag.
#[derive(Debug, Clone, Default)]
pub struct StopFlag(Arc<AtomicBool>);

impl StopFlag {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_set(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// Lifts the fence after a stop that never committed, so the live generation serves again.
    pub(crate) fn clear(&self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// The one log line of a [`Retire`]: its generation, the op that caused it when one did, and
/// why. Never the op's params.
pub(super) fn log_retire(generation: u64, op: Option<&str>, cause: &'static str) {
    tracing::warn!(
        target: "gobby.daemon",
        generation,
        op = op.unwrap_or("none"),
        cause,
        "worker generation retired"
    );
}

/// Whether `retire` names the attached generation. A Retire from a replaced generation is
/// stale and never touches its successor.
pub fn retire_applies(retire: Retire, attached: Option<u64>) -> bool {
    attached == Some(retire.generation)
}

/// Where a generation's exchange is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExchangeState {
    /// Requests queue, up to the capacity the driver was spawned with.
    Open,
    /// Admission is closed and the one in-flight request is finishing.
    Draining,
    /// Admission is closed because the worker is stopping. The in-flight request runs to its
    /// own deadline and the link stays open until a drain or lease loss ends the driver.
    Stopping,
    /// The driver ended after a drain with no ambiguous outcome.
    Closed,
    /// An ambiguous outcome or lease loss ended the generation; a [`Retire`] was sent.
    Retired,
}

/// Why a request produced no reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExchangeError {
    /// The queue was full. Nothing was sent.
    Busy,
    /// The exchange is draining, closed or retired, and the request had not begun. Nothing was
    /// sent.
    Closed,
    /// The generation's stop fence was up when the request would have dispatched. Nothing was
    /// sent. Unlike `Closed` it may pass: an unhanded release lifts the fence, while a
    /// committed stop goes on to close admission.
    Fenced,
    /// A `periodic.start`'s iteration budget, or an invoke's `not_after`, was spent when its
    /// frame would have been written. Nothing was sent.
    Expired,
    /// The request could not be written, for the reason given (it exceeded its size bound).
    /// Nothing was sent.
    Unsendable(String),
    /// The worker refused the request before any effect.
    Refused(ErrorBody),
    /// The op ran and raised; it may have had a partial effect. From a `periodic.*` op it is
    /// ambiguous: the generation is retired, and through [`WorkerPort`] it is
    /// [`PortError::Unknown`].
    OpFailed(ErrorBody),
    /// The outcome is ambiguous; the generation is retired.
    Unknown,
}

/// One lent sequence's future: it borrows the link and the session for its whole run.
pub type LendFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, WorkerCallError>> + Send + 'a>>;

/// A bounded sequence that runs with `&mut` access to the link and the session.
pub type Lend<C> =
    Box<dyn for<'a> FnOnce(&'a mut C, &'a mut WorkerSession) -> LendFuture<'a> + Send>;

/// Boxes `sequence` as a [`Lend`].
pub fn lend<C, F>(sequence: F) -> Lend<C>
where
    F: for<'a> FnOnce(&'a mut C, &'a mut WorkerSession) -> LendFuture<'a> + Send + 'static,
{
    Box::new(sequence)
}

/// One request to the worker.
pub enum Request<C = WorkerLink> {
    /// A `periodic.*` op, held to [`PERIODIC_DEADLINE`].
    Periodic(PeriodicRequest),
    /// Any other op, held to [`INVOKE_DEADLINE`]. With `not_after`, the frame is written only
    /// while that instant has not passed; otherwise nothing is sent and the request answers
    /// [`ExchangeError::Expired`].
    Invoke {
        op: String,
        params: Value,
        not_after: Option<Instant>,
    },
    /// A single allowlisted invocation, held to [`READ_ONLY_BOUND`].
    ReadOnly(ReadOnlyRequest),
    /// A lent sequence, held to [`LEND_DEADLINE`] as a whole.
    Lend(Lend<C>),
    /// A lent sequence for a caller whose credential is not yet proven, or for a composer op,
    /// held to [`UNADMITTED_BOUND`] as a whole.
    Unadmitted(Unadmitted<C>),
}

/// A request built only after the exchange checks the op against its read-only table.
pub struct ReadOnlyRequest {
    op: String,
    params: Value,
    dispatch: Dispatch,
}

/// One accepted request's outcome.
pub type ReplyFuture = Pin<Box<dyn Future<Output = Result<Delivered, ExchangeError>> + Send>>;

type Outcome = Result<Delivered, ExchangeError>;

/// Where one request's outcome goes.
///
/// Until the request begins, a dropped `Reply` answers [`ExchangeError::Closed`]: a request
/// still queued when its driver task dies or is aborted sent no frame. Once it begins, the
/// raw sender is held instead, and a sender dropped unanswered reads
/// [`ExchangeError::Unknown`] at the client.
struct Reply(Option<oneshot::Sender<Outcome>>);

impl Reply {
    /// The request begins: from here an unanswered drop is ambiguous.
    fn begin(mut self) -> Option<oneshot::Sender<Outcome>> {
        self.0.take()
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        if let Some(reply) = self.0.take() {
            let _ = reply.send(Err(ExchangeError::Closed));
        }
    }
}

/// One queued request and where its outcome goes.
struct Item<C> {
    request: Request<C>,
    reply: Reply,
}

type SharedState = Arc<Mutex<ExchangeState>>;

fn read(state: &SharedState) -> ExchangeState {
    *state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Sets the exchange to `next`. Retired is terminal: a task's poll can outlive the abort that
/// abandoned its generation, and its later writes must not undo the abandon.
fn write(state: &SharedState, next: ExchangeState) {
    let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
    if *state != ExchangeState::Retired {
        *state = next;
    }
}

/// Moves the exchange from `from` to `to` under one lock. Returns whether it moved.
fn advance(state: &SharedState, from: ExchangeState, to: ExchangeState) -> bool {
    let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
    let moved = *state == from;
    if moved {
        *state = to;
    }
    moved
}

/// Marks the exchange retired. Returns whether this call did it, so the generation's one
/// [`Retire`] is sent by whichever path retires it first.
fn mark_retired(state: &SharedState) -> bool {
    let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
    let first = *state != ExchangeState::Retired;
    *state = ExchangeState::Retired;
    first
}

/// Holds a frame's id as the one in flight until the driver is done with the frame or its task
/// ends. A caller that goes away does not end it.
struct OnLink(Arc<AtomicU64>);

impl Drop for OnLink {
    fn drop(&mut self) {
        self.0.store(0, Ordering::SeqCst);
    }
}

/// A cloneable handle to one generation's exchange.
pub struct ExchangeClient<C = WorkerLink> {
    generation: u64,
    queue: mpsc::Sender<Item<C>>,
    state: SharedState,
    in_flight: Arc<AtomicU64>,
    #[cfg(test)]
    read_only_ops: &'static [&'static str],
}

impl<C> Clone for ExchangeClient<C> {
    fn clone(&self) -> Self {
        Self {
            generation: self.generation,
            queue: self.queue.clone(),
            state: Arc::clone(&self.state),
            in_flight: Arc::clone(&self.in_flight),
            #[cfg(test)]
            read_only_ops: self.read_only_ops,
        }
    }
}

impl<C> ExchangeClient<C> {
    /// The generation this client's exchange serves.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Whether this client's exchange still admits requests.
    pub fn is_open(&self) -> bool {
        read(&self.state) == ExchangeState::Open
    }

    /// The frame now on the link, if any. Its id is never reused within this generation.
    pub(crate) fn frame_in_flight(&self) -> Option<u64> {
        Some(self.in_flight.load(Ordering::SeqCst)).filter(|id| *id != 0)
    }

    #[cfg(test)]
    pub(super) fn with_test_read_only_ops(self, ops: &'static [&'static str]) -> Self {
        Self {
            read_only_ops: ops,
            ..self
        }
    }

    pub(super) fn read_only_request(
        &self,
        op: &str,
        params: Value,
        dispatch: Dispatch,
    ) -> Option<Request<C>> {
        #[cfg(not(test))]
        let read_only_ops = READ_ONLY_OPS;
        #[cfg(test)]
        let read_only_ops = self.read_only_ops;
        read_only_ops.contains(&op).then(|| {
            Request::ReadOnly(ReadOnlyRequest {
                op: op.to_owned(),
                params,
                dispatch,
            })
        })
    }
}

impl<C: WorkerChannel + Send + 'static> ExchangeClient<C> {
    /// Queues `request`. Returns [`ExchangeError::Busy`] when the queue is full and
    /// [`ExchangeError::Closed`] once the exchange is draining, closed or retired.
    pub fn try_request(&self, request: Request<C>) -> Result<ReplyFuture, ExchangeError> {
        if read(&self.state) != ExchangeState::Open {
            return Err(ExchangeError::Closed);
        }
        let (reply, outcome) = oneshot::channel();
        let reply = Reply(Some(reply));
        match self.queue.try_send(Item { request, reply }) {
            // A reply sender dropped unanswered means the driver task died mid-request.
            Ok(()) => Ok(Box::pin(async move {
                outcome.await.unwrap_or(Err(ExchangeError::Unknown))
            })),
            Err(TrySendError::Full(_)) => Err(ExchangeError::Busy),
            Err(TrySendError::Closed(_)) => Err(ExchangeError::Closed),
        }
    }
}

/// The periodic driver's view of an exchange outcome. A raised periodic op is ambiguous. A
/// fenced request is retried as a full queue is: an unhanded release serves it again, and a
/// committed stop closes admission or detaches the generation, which ends the retry.
fn port_error(error: ExchangeError) -> PortError {
    match error {
        ExchangeError::Busy | ExchangeError::Fenced => PortError::Busy,
        ExchangeError::Closed => PortError::Closed,
        ExchangeError::Expired => PortError::Expired,
        ExchangeError::Unsendable(reason) => PortError::Refused(reason),
        ExchangeError::Refused(body) => PortError::Refused(body.code),
        ExchangeError::OpFailed(_) | ExchangeError::Unknown => PortError::Unknown,
    }
}

impl<C: WorkerChannel + Send + 'static> WorkerPort for ExchangeClient<C> {
    fn request(&self, request: PeriodicRequest) -> PortFuture {
        match self.try_request(Request::Periodic(request)) {
            Ok(reply) => Box::pin(async move { reply.await.map_err(port_error) }),
            Err(error) => {
                let error = port_error(error);
                Box::pin(async move { Err(error) })
            }
        }
    }

    fn reclassify_fenced_runs(&self, recovery: Arc<RecoveryDriver>) -> NativeFuture {
        let client = self.clone();
        Box::pin(async move {
            let error = agent_monitor::reclassify(&client, recovery)
                .await
                .err()
                .map(|error| format!("scoped reclassification failed: {:?}", port_error(error)));
            NativeOutcome {
                ok: error.is_none(),
                error,
                next_delay: None,
                count: None,
            }
        })
    }
}

/// The op and params of a periodic frame, built when it is written. A start whose iteration
/// budget is not positive at `now` is [`ExchangeError::Expired`].
fn periodic_frame(
    request: PeriodicRequest,
    now: Instant,
) -> Result<(&'static str, Value), ExchangeError> {
    match request {
        PeriodicRequest::Schedule {
            generation,
            bound_natives,
        } => Ok((
            SCHEDULE_OP,
            json!({"generation": generation, "bound_natives": bound_natives}),
        )),
        PeriodicRequest::Start {
            group,
            attempt,
            segment,
            iteration_deadline,
            skip_scopes,
        } => {
            let deadline_ms = match iteration_deadline {
                None => Value::Null,
                Some(deadline) => {
                    let budget = deadline.saturating_duration_since(now).as_millis();
                    if budget == 0 {
                        return Err(ExchangeError::Expired);
                    }
                    json!(u64::try_from(budget).unwrap_or(u64::MAX))
                }
            };
            Ok((
                START_OP,
                json!({
                    "group": group,
                    "attempt": attempt,
                    "segment": segment,
                    "deadline_ms": deadline_ms,
                    "skip_scopes": skip_scopes,
                }),
            ))
        }
        PeriodicRequest::Poll {
            group,
            attempt,
            segment,
        } => Ok((
            POLL_OP,
            json!({"group": group, "attempt": attempt, "segment": segment}),
        )),
    }
}

/// A failed call as the caller sees it, and whether it retires the generation.
fn classify(error: WorkerCallError, periodic: bool) -> (ExchangeError, bool) {
    match error {
        WorkerCallError::Unknown(_) | WorkerCallError::Protocol(_) => {
            (ExchangeError::Unknown, true)
        }
        WorkerCallError::OpFailed(body) => (ExchangeError::OpFailed(body), periodic),
        WorkerCallError::Fenced(_) => (ExchangeError::Closed, false),
        WorkerCallError::Refused(body) => (ExchangeError::Refused(body), false),
        WorkerCallError::RequestTooLarge { .. } => (
            ExchangeError::Unsendable("request_too_large".to_owned()),
            false,
        ),
        WorkerCallError::CredentialMissing => (
            ExchangeError::Unsendable("credential_missing".to_owned()),
            false,
        ),
    }
}

/// What the driver's owner asks of its task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Control {
    Run,
    /// The worker is stopping: admit nothing more, keep the link.
    Stop,
    /// Drain, with the in-flight request cut no later than the stop's cut when one is given.
    Drain(Option<Instant>),
    LeaseLost,
}

/// How long `drain_by` waits for the task past its cut before it aborts it.
const DRAIN_JOIN_SLACK: Duration = Duration::from_millis(250);

/// How the in-flight request ended.
enum Flight {
    Done(Result<Value, WorkerCallError>),
    /// Its deadline, or the drain bound, passed first.
    Cut,
    LeaseLost,
}

type CallFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, WorkerCallError>> + Send + 'a>>;

/// The driver task's state apart from the link and the session.
struct Core<C> {
    generation: u64,
    queue: mpsc::Receiver<Item<C>>,
    control: watch::Receiver<Control>,
    state: SharedState,
    retire: mpsc::UnboundedSender<Retire>,
    /// The generation's stop fence, checked at each dispatch.
    fence: StopFlag,
    /// Frames begun, and the id of the one in flight, or 0.
    frames: u64,
    in_flight: Arc<AtomicU64>,
}

impl<C> Core<C> {
    /// Closes admission at `next` and answers every unbegun request `Closed`.
    fn close_admission(&mut self, next: ExchangeState) {
        write(&self.state, next);
        self.close_queue();
    }

    /// Closes the queue and answers every unbegun request `Closed`.
    fn close_queue(&mut self) {
        self.queue.close();
        while let Ok(item) = self.queue.try_recv() {
            // An unbegun item's reply answers `Closed` as it drops.
            drop(item);
        }
    }

    /// Closes admission for a stopping worker. A later drain or lease loss still ends the driver.
    fn stop_admission(&mut self) {
        if read(&self.state) == ExchangeState::Open {
            self.close_admission(ExchangeState::Stopping);
        }
    }

    /// Ends the generation: admission closes and one [`Retire`] is sent, logged with `op`, the
    /// op last sent when an exchange's outcome caused it, and `cause`.
    fn retire_generation(&mut self, op: Option<&str>, cause: &'static str) -> ExchangeState {
        let first = mark_retired(&self.state);
        self.close_admission(ExchangeState::Retired);
        if first {
            log_retire(self.generation, op, cause);
            let _ = self.retire.send(Retire {
                generation: self.generation,
            });
        }
        ExchangeState::Retired
    }

    /// The newest control value, marked seen. A dropped owner counts as lease loss.
    fn observe(&mut self) -> Control {
        if self.control.has_changed().is_err() {
            return Control::LeaseLost;
        }
        *self.control.borrow_and_update()
    }

    /// Holds `call` to `deadline`, or at drain to the earlier of that and [`DRAIN_BOUND`].
    async fn fly(&mut self, mut call: CallFuture<'_>, deadline: Instant) -> Flight {
        let mut cut = deadline;
        loop {
            tokio::select! {
                biased;
                outcome = &mut call => return Flight::Done(outcome),
                () = sleep_until(cut) => return Flight::Cut,
                changed = self.control.changed() => {
                    if changed.is_err() {
                        return Flight::LeaseLost;
                    }
                    let mode = *self.control.borrow_and_update();
                    match mode {
                        Control::LeaseLost => return Flight::LeaseLost,
                        Control::Drain(by) => {
                            if advance(&self.state, ExchangeState::Open, ExchangeState::Draining)
                            {
                                self.close_queue();
                            }
                            cut = cut.min(Instant::now() + DRAIN_BOUND);
                            if let Some(by) = by {
                                cut = cut.min(by);
                            }
                        }
                        Control::Stop => self.stop_admission(),
                        Control::Run => {}
                    }
                }
            }
        }
    }
}

/// The driver task: the link, the session and the rest of its state.
struct Task<C> {
    channel: C,
    session: WorkerSession,
    core: Core<C>,
}

impl<C: WorkerChannel + Send + 'static> Task<C> {
    async fn run(mut self) -> ExchangeState {
        let mut clients_gone = false;
        loop {
            match self.core.observe() {
                Control::Drain(_) => {
                    self.core.close_admission(ExchangeState::Closed);
                    return ExchangeState::Closed;
                }
                Control::LeaseLost => return self.core.retire_generation(None, "lease lost"),
                Control::Stop => self.core.stop_admission(),
                Control::Run => {}
            }
            let item = tokio::select! {
                biased;
                _ = self.core.control.changed() => continue,
                item = self.core.queue.recv(), if !clients_gone => match item {
                    // A send that held its permit through the stop's drain lands afterwards; it
                    // answers `Closed` as it drops and writes nothing.
                    Some(item) if read(&self.core.state) != ExchangeState::Open => {
                        drop(item);
                        continue;
                    }
                    Some(item) => item,
                    None => {
                        clients_gone = true;
                        continue;
                    }
                },
            };
            if let Some(end) = self.serve(item).await {
                return end;
            }
        }
    }

    /// Runs one request to its outcome. Returns the final state when the driver ends.
    async fn serve(&mut self, item: Item<C>) -> Option<ExchangeState> {
        let Self {
            channel,
            session,
            core,
        } = self;
        let Item { request, reply } = item;
        let reply = reply.begin()?;
        // A fenced generation writes no frame: each request dispatched after the stop's `begin`
        // is answered `Fenced`. Admission stays as it is, so an unhanded release serves again.
        if core.fence.is_set() {
            let _ = reply.send(Err(ExchangeError::Fenced));
            return None;
        }
        // The budget check and the frame's write share this instant, with no await between.
        let dispatched_at = Instant::now();
        let periodic = matches!(request, Request::Periodic(_));
        let (call, deadline): (CallFuture<'_>, Duration) = match request {
            Request::Periodic(request) => match periodic_frame(request, dispatched_at) {
                Ok((op, params)) => (
                    Box::pin(perform_recovery_invoke(channel, session, op, params)),
                    PERIODIC_DEADLINE,
                ),
                Err(error) => {
                    let _ = reply.send(Err(error));
                    return None;
                }
            },
            Request::Invoke {
                op,
                params,
                not_after,
            } => {
                // The last check before the write: a `not_after` already passed writes nothing.
                if not_after.is_some_and(|limit| dispatched_at >= limit) {
                    let _ = reply.send(Err(ExchangeError::Expired));
                    return None;
                }
                let session = &mut *session;
                (
                    Box::pin(async move {
                        perform_recovery_invoke(channel, session, &op, params).await
                    }),
                    INVOKE_DEADLINE,
                )
            }
            Request::ReadOnly(ReadOnlyRequest {
                op,
                params,
                dispatch,
            }) => {
                let session = &mut *session;
                (
                    Box::pin(async move {
                        dispatch.begin()?;
                        perform_recovery_invoke(channel, session, &op, params).await
                    }),
                    READ_ONLY_BOUND,
                )
            }
            Request::Lend(sequence) => (sequence(channel, session), LEND_DEADLINE),
            Request::Unadmitted(sequence) => {
                (sequence.into_lend()(channel, session), UNADMITTED_BOUND)
            }
        };
        core.frames += 1;
        core.in_flight.store(core.frames, Ordering::SeqCst);
        let on_link = OnLink(Arc::clone(&core.in_flight));
        let flight = core.fly(call, dispatched_at + deadline).await;
        // Before the reply, so its receiver never reads a finished frame as in flight.
        drop(on_link);
        let received_at = Instant::now();
        // The retire cause, when the outcome is ambiguous.
        let (outcome, retire) = match flight {
            Flight::Done(Ok(reply)) => (
                Ok(Delivered {
                    reply,
                    dispatched_at,
                    received_at,
                }),
                None,
            ),
            Flight::Done(Err(error)) => {
                let (error, ambiguous) = classify(error, periodic);
                (Err(error), ambiguous.then_some("ambiguous outcome"))
            }
            Flight::Cut => (Err(ExchangeError::Unknown), Some("deadline")),
            Flight::LeaseLost => (Err(ExchangeError::Unknown), Some("lease lost")),
        };
        let end = if let Some(cause) = retire {
            Some(core.retire_generation(session.last_op(), cause))
        } else if advance(&core.state, ExchangeState::Draining, ExchangeState::Closed) {
            Some(ExchangeState::Closed)
        } else {
            None
        };
        let _ = reply.send(outcome);
        end
    }
}

/// The owner of one generation's link and session.
pub struct ExchangeDriver {
    generation: u64,
    state: SharedState,
    control: watch::Sender<Control>,
    retire: mpsc::UnboundedSender<Retire>,
    task: Option<JoinHandle<ExchangeState>>,
}

impl ExchangeDriver {
    /// Moves `channel` and `session` into a new driver task and returns it with its client.
    /// An ambiguous outcome sends one [`Retire`] on `retire`. Tests use this; the daemon calls
    /// [`ExchangeDriver::spawn_fenced`].
    pub fn spawn<C: WorkerChannel + Send + 'static>(
        channel: C,
        session: WorkerSession,
        retire: mpsc::UnboundedSender<Retire>,
    ) -> (Self, ExchangeClient<C>) {
        Self::spawn_fenced(channel, session, retire, StopFlag::new(), QUEUE_DEPTH)
    }

    /// Starts the driver over `fence`, with a queue of `capacity` unbegun requests. Once `fence`
    /// is set, the task writes no further frame and answers each later request `Closed`.
    pub fn spawn_fenced<C: WorkerChannel + Send + 'static>(
        channel: C,
        session: WorkerSession,
        retire: mpsc::UnboundedSender<Retire>,
        fence: StopFlag,
        capacity: usize,
    ) -> (Self, ExchangeClient<C>) {
        let generation = session.generation();
        let state: SharedState = Arc::new(Mutex::new(ExchangeState::Open));
        let in_flight = Arc::new(AtomicU64::new(0));
        let (queue, requests) = mpsc::channel(capacity);
        let (control, controls) = watch::channel(Control::Run);
        let task = Task {
            channel,
            session,
            core: Core {
                generation,
                queue: requests,
                control: controls,
                state: Arc::clone(&state),
                retire: retire.clone(),
                fence,
                frames: 0,
                in_flight: Arc::clone(&in_flight),
            },
        };
        let task = tokio::spawn(task.run());
        let client = ExchangeClient {
            generation,
            queue,
            state: Arc::clone(&state),
            in_flight,
            #[cfg(test)]
            read_only_ops: READ_ONLY_OPS,
        };
        (
            Self {
                generation,
                state,
                control,
                retire,
                task: Some(task),
            },
            client,
        )
    }

    /// The generation this driver serves.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Where the exchange is now.
    pub fn state(&self) -> ExchangeState {
        read(&self.state)
    }

    /// Closes admission because the worker is stopping: every unbegun request answers `Closed`
    /// and no new request is taken, so no further frame is written. The in-flight request runs
    /// to its own deadline, and the driver keeps the link until [`Self::drain`] or
    /// [`Self::lease_lost`], because the worker reads a closed link as its end.
    pub fn stop_admission(&self) {
        self.control.send_if_modified(|mode| {
            let running = *mode == Control::Run;
            if running {
                *mode = Control::Stop;
            }
            running
        });
    }

    /// Closes admission, answers every unbegun request `Closed`, holds the in-flight request
    /// to the earlier of its deadline and [`DRAIN_BOUND`], and joins the driver task. Returns
    /// the final state: `Closed`, or `Retired` when the in-flight request was cut.
    pub async fn drain(mut self) -> ExchangeState {
        self.begin_drain(None);
        self.join_by(None).await
    }

    /// As [`ExchangeDriver::drain`], with the in-flight request cut at the earlier of its own
    /// deadline and `cut`. The task is awaited until `cut + 250 ms`, then aborted and abandoned
    /// (see [`ExchangeDriver::join_by`]).
    pub async fn drain_by(mut self, cut: Instant) -> ExchangeState {
        self.begin_drain(Some(cut));
        self.join_by(Some(cut + DRAIN_JOIN_SLACK)).await
    }

    /// Joins the driver task, until `by` when one is given. At `by` the task is aborted and the
    /// generation is abandoned in the same poll, with no further await. The handle stays in
    /// `self.task` while it is awaited, so a caller that drops the stop first aborts and
    /// abandons through `Drop` even when the task blocks inside a poll and cannot see the
    /// closed control sender.
    async fn join_by(&mut self, by: Option<Instant>) -> ExchangeState {
        let Some(task) = self.task.as_mut() else {
            return self.state();
        };
        let joined = match by {
            Some(by) => tokio::time::timeout_at(by, task).await.ok(),
            None => Some(task.await),
        };
        let task = self.task.take();
        match joined {
            Some(Ok(end)) => end,
            Some(Err(_)) => self.abandon(),
            None => {
                if let Some(task) = task {
                    task.abort();
                }
                self.abandon()
            }
        }
    }

    /// Moves a running driver to drain; a drain or lease loss already sent stays.
    fn begin_drain(&self, by: Option<Instant>) {
        self.control.send_if_modified(|mode| {
            let running = matches!(*mode, Control::Run | Control::Stop);
            if running {
                *mode = Control::Drain(by);
            }
            running
        });
    }

    /// Retires the generation: answers every unbegun request `Closed`, aborts the in-flight
    /// request, sends one [`Retire`] and joins the driver task within [`LEASE_LOSS_BOUND`].
    pub async fn lease_lost(mut self) -> ExchangeState {
        self.control.send_replace(Control::LeaseLost);
        self.join_by(Some(Instant::now() + LEASE_LOSS_BOUND)).await
    }

    /// Marks a driver task that died or was aborted retired, and sends its one [`Retire`]
    /// unless the task already did. Requests still queued in it answer `Closed` as they drop.
    fn abandon(&self) -> ExchangeState {
        if mark_retired(&self.state) {
            log_retire(self.generation, None, "driver ended");
            let _ = self.retire.send(Retire {
                generation: self.generation,
            });
        }
        ExchangeState::Retired
    }
}

impl Drop for ExchangeDriver {
    /// A driver dropped without `drain` or `lease_lost` aborts its task and retires the
    /// generation: queued requests answer `Closed`, the in-flight one `Unknown`, and one
    /// [`Retire`] goes to the supervisor best effort, so the worker is still replaced. A driver
    /// that already ended through `drain` or `lease_lost` has no task left and sends nothing.
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            self.abandon();
        }
    }
}

#[cfg(test)]
#[path = "worker_exchange/tests.rs"]
mod tests;
