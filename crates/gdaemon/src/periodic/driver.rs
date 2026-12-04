//! The lease's periodic command loop and the request surface it drives the worker through.
//!
//! The command loop owns the lease: it runs the native-only groups from start, attaches and
//! detaches generations, and spawns each generation's admission task and, once admitted, one
//! task per op group. It never awaits a worker reply itself. Each group task holds that
//! group's cursor: the attempt, the segment plan, the poll timer, and the next start.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::recovery_step::RecoverySlot;
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tokio::task::{Id, JoinError, JoinHandle, JoinSet};
use tokio::time::{Instant, sleep_until, timeout, timeout_at};

use crate::front_door::worker_admission::AdmissionHandle;
use crate::lifecycle::recovery::driver::RecoveryDriver;
use crate::periodic::AdmissionDeps;
use crate::periodic::admission::{Admission, AdmittedGroup, PlanSegment, admit_generation};
use crate::periodic::native_tasks::NativeTasks;
use crate::periodic::registry::{
    GroupSpec, LastResult, NativeFuture, NativeOutcome, NativeStop, Registry, SegmentSpec,
};

/// The first busy retry and the first poll wait after a start.
const BACKOFF_FIRST: Duration = Duration::from_millis(100);
/// The busy retry and poll wait double up to this.
const BACKOFF_MAX: Duration = Duration::from_secs(2);
/// At drain, the one in-flight exchange of a group may run this long.
const EXCHANGE_DRAIN_BOUND: Duration = Duration::from_secs(30);
/// A running native step gets this long to stop once it is asked to.
pub(crate) const NATIVE_STOP_BOUND: Duration = Duration::from_secs(5);
/// The whole drain.
const DRAIN_BOUND: Duration = Duration::from_secs(35);
/// The whole lease-loss teardown.
const LEASE_LOSS_BOUND: Duration = Duration::from_secs(5);
/// With no stop budget, the aborted tasks get this long past the stop bound to finish (T1).
const ABORT_JOIN_BOUND: Duration = Duration::from_millis(250);

/// One `periodic.*` request. The exchange that carries it writes the frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PeriodicRequest {
    /// `periodic.schedule`: each built group's first run and segment plan.
    Schedule {
        generation: u64,
        bound_natives: Vec<String>,
    },
    /// `periodic.start`. The exchange computes `deadline_ms` from `iteration_deadline` when it
    /// writes the frame, and sends no frame when that budget is not positive. `skip_scopes`
    /// names the error scopes a failed native segment of this attempt ended.
    Start {
        group: String,
        attempt: String,
        segment: u32,
        iteration_deadline: Option<Instant>,
        skip_scopes: Vec<String>,
    },
    /// `periodic.poll`.
    Poll {
        group: String,
        attempt: String,
        segment: u32,
    },
}

/// A reply and when its exchange happened on the driver's monotonic clock.
#[derive(Debug, Clone, PartialEq)]
pub struct Delivered {
    pub reply: Value,
    /// When the request frame was written.
    pub dispatched_at: Instant,
    /// When the reply was read.
    pub received_at: Instant,
}

/// Why a request produced no reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortError {
    /// The queue was full, or the generation's stop fence was up. Nothing was sent; the
    /// request is retried at the busy backoff.
    Busy,
    /// The exchange is draining or retired. Nothing was sent.
    Closed,
    /// The iteration budget was spent when the frame would have been written. Nothing was sent.
    Expired,
    /// The worker refused the request before any effect.
    Refused(String),
    /// The outcome is ambiguous; the exchange retires the worker.
    Unknown,
}

/// One request's outcome.
pub type PortFuture = Pin<Box<dyn Future<Output = Result<Delivered, PortError>> + Send>>;

/// The driver's view of one generation's worker exchange.
pub trait WorkerPort: Send + Sync {
    fn request(&self, request: PeriodicRequest) -> PortFuture;

    /// Lend this generation's exchange to the scoped recovery sequence.
    fn reclassify_fenced_runs(&self, _recovery: Arc<RecoveryDriver>) -> NativeFuture {
        Box::pin(async {
            NativeOutcome {
                ok: false,
                error: Some("worker port does not support scoped reclassification".to_owned()),
            }
        })
    }
}

/// One generation handed to the driver at the supervisor's `Ready` arm.
pub struct Attachment {
    pub generation: u64,
    pub port: Arc<dyn WorkerPort>,
    /// This spawn's succeeded recovery slots.
    pub succeeded: BTreeSet<RecoverySlot>,
    /// The runs this spawn's recovery slots held instead of settling, as status lines.
    pub held: BTreeMap<RecoverySlot, Vec<String>>,
}

/// The busy retry and poll wait: 100 ms, doubling to 2 s.
pub(crate) struct Backoff(Duration);

impl Backoff {
    pub(crate) fn new() -> Self {
        Self(BACKOFF_FIRST)
    }

    /// The wait to use now; the next one doubles, up to the cap.
    pub(crate) fn next_wait(&mut self) -> Duration {
        let wait = self.0;
        self.0 = (wait * 2).min(BACKOFF_MAX);
        wait
    }
}

/// Where the lease is: running, draining, or lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Run,
    Drain,
    LeaseLost,
}

enum Command {
    Attach(Attachment, Option<(AdmissionHandle, u64)>),
    Detach(u64),
    /// Drain, with the join bound cut at the deadline when one is given.
    Drain(Option<Instant>),
    LeaseLost,
}

/// The handle to a lease's periodic command loop.
pub struct DriverHandle {
    commands: mpsc::UnboundedSender<Command>,
    task: JoinHandle<()>,
    /// Clones of the lease's senders, so `drain_by` fences the lease synchronously.
    mode: watch::Sender<Mode>,
    native_stop: watch::Sender<bool>,
}

impl DriverHandle {
    /// Spawns the lease's command loop over `registry`.
    pub(crate) fn spawn(registry: Arc<Registry>, deps: AdmissionDeps) -> Self {
        let (commands, receiver) = mpsc::unbounded_channel();
        let mode = watch::channel(Mode::Run).0;
        let native_stop = watch::channel(false).0;
        let task = tokio::spawn(command_loop(
            registry,
            deps,
            receiver,
            mode.clone(),
            native_stop.clone(),
        ));
        Self {
            commands,
            task,
            mode,
            native_stop,
        }
    }

    /// Spawns `attachment`'s admission task.
    pub fn attach(&self, attachment: Attachment) {
        let _ = self.commands.send(Command::Attach(attachment, None));
    }

    pub(crate) fn attach_after_open(
        &self,
        attachment: Attachment,
        admission: AdmissionHandle,
        round: u64,
    ) {
        let _ = self
            .commands
            .send(Command::Attach(attachment, Some((admission, round))));
    }

    /// Aborts `generation`'s admission task and drops its cursors and queue.
    pub fn detach(&self, generation: u64) {
        let _ = self.commands.send(Command::Detach(generation));
    }

    /// Aborts the generation's admission task, then tells every op group to drain and every
    /// native step to stop at the same moment: an exchange already in flight may finish within
    /// 30 s and a running native step gets 5 s. It joins the native tasks, then the op groups,
    /// under one 35 s bound, and aborts whatever is left at that bound.
    pub async fn drain(self) {
        self.finish(Command::Drain(None)).await;
    }

    /// As [`DriverHandle::drain`], with the join bound cut at `deadline` when that comes first.
    /// A deadline already past cuts at once: the warn line and the aborts still happen. The
    /// call itself fences the lease before it returns, so nothing starts before the returned
    /// future is first polled. A later lease loss still wins: its stop replaces the mode.
    pub fn drain_by(self, deadline: Instant) -> impl Future<Output = ()> {
        self.mode.send_replace(Mode::Drain);
        self.native_stop.send_replace(true);
        self.finish(Command::Drain(Some(deadline)))
    }

    /// Starts nothing more, stops and aborts every task, and joins within 5 s.
    pub async fn lease_lost(self) {
        self.finish(Command::LeaseLost).await;
    }

    async fn finish(self, command: Command) {
        let _ = self.commands.send(command);
        let _ = self.task.await;
    }
}

/// The attached generation: its admission task and its op group tasks.
struct Generation {
    id: u64,
    port: Arc<dyn WorkerPort>,
    admission: JoinHandle<()>,
    groups: JoinSet<()>,
    /// Each group task's group name, by task id.
    names: HashMap<Id, String>,
}

impl Generation {
    fn abort(mut self) {
        self.admission.abort();
        self.groups.abort_all();
    }
}

struct Lease {
    registry: Arc<Registry>,
    deps: AdmissionDeps,
    mode: watch::Sender<Mode>,
    native_stop: watch::Sender<bool>,
    natives: NativeTasks,
    current: Option<Generation>,
    admitted: mpsc::UnboundedSender<Admission>,
}

/// The id of the task a join returned, whether it finished or failed.
fn joined_id(joined: &Result<(Id, ()), JoinError>) -> Id {
    match joined {
        Ok((id, ())) => *id,
        Err(error) => error.id(),
    }
}

async fn command_loop(
    registry: Arc<Registry>,
    deps: AdmissionDeps,
    mut commands: mpsc::UnboundedReceiver<Command>,
    mode: watch::Sender<Mode>,
    native_stop: watch::Sender<bool>,
) {
    let (admitted, mut admissions) = mpsc::unbounded_channel();
    let mut lease = Lease {
        registry,
        deps,
        mode,
        native_stop,
        natives: NativeTasks::new(),
        current: None,
        admitted,
    };
    lease.start_natives();
    let (end, deadline) = loop {
        tokio::select! {
            command = commands.recv() => match command {
                Some(Command::Attach(attachment, admission)) => lease.attach(attachment, admission),
                Some(Command::Detach(generation)) => lease.detach(generation),
                Some(Command::Drain(deadline)) => break (Mode::Drain, deadline),
                Some(Command::LeaseLost) | None => break (Mode::LeaseLost, None),
            },
            Some(admission) = admissions.recv() => lease.admit(admission),
        }
    };
    lease.stop(end, deadline).await;
}

impl Lease {
    fn group_task(&self, index: usize) -> Option<GroupTask> {
        let spec = self.registry.groups().get(index)?.clone();
        Some(GroupTask {
            registry: Arc::clone(&self.registry),
            index,
            spec,
            mode: self.mode.subscribe(),
            native_stop: self.native_stop.subscribe(),
        })
    }

    /// Starts every native-only group whose steps are bound, on its own cadence.
    fn start_natives(&mut self) {
        for index in 0..self.registry.groups().len() {
            let Some(task) = self.group_task(index) else {
                continue;
            };
            if !task.spec.is_native_only() || (task.spec.hub_only && !self.deps.hub) {
                continue;
            }
            let mut plan = Vec::new();
            for segment in &task.spec.segments {
                if let SegmentSpec::Native {
                    step,
                    skip_rest_on_error,
                    error_scope,
                } = segment
                {
                    plan.push(PlanSegment::Native {
                        step: step.clone(),
                        skip_rest_on_error: *skip_rest_on_error,
                        error_scope: error_scope.clone(),
                    });
                }
            }
            let bound = plan.iter().all(|segment| match segment {
                PlanSegment::Native { step, .. } => self.registry.native(step).is_some(),
                PlanSegment::Python => false,
            });
            if !bound {
                continue;
            }
            self.registry
                .update(index, None, |status| status.enabled = true);
            let first_run = task.spec.cadence.first_run;
            let name = task.spec.group.clone();
            self.natives.spawn(name, task.run(None, first_run, plan));
        }
    }

    /// Whether the lease still runs: an attach or admission that reaches the loop after
    /// `drain_by` fenced it starts nothing.
    fn running(&self) -> bool {
        *self.mode.borrow() == Mode::Run
    }

    fn attach(&mut self, attachment: Attachment, gate: Option<(AdmissionHandle, u64)>) {
        if !self.running() {
            return;
        }
        if let Some(previous) = self.current.take() {
            previous.abort();
        }
        let Attachment {
            generation,
            port,
            succeeded,
            held,
        } = attachment;
        self.registry.set_generation(Some(generation));
        self.registry.show_held(&held);
        let registry = Arc::clone(&self.registry);
        let deps = self.deps;
        let admitted = self.admitted.clone();
        let admission_port = Arc::clone(&port);
        let mut mode = self.mode.subscribe();
        let admission = tokio::spawn(async move {
            // Ends at its next poll once the lease is fenced, before any further frame.
            let admission = tokio::select! {
                biased;
                _ = stopping(&mut mode) => None,
                admission = admit_generation(
                    generation,
                    &*admission_port,
                    &succeeded,
                    &registry,
                    deps,
                    gate,
                ) => admission,
            };
            if let Some(admission) = admission {
                let _ = admitted.send(admission);
            }
        });
        self.current = Some(Generation {
            id: generation,
            port,
            admission,
            groups: JoinSet::new(),
            names: HashMap::new(),
        });
    }

    fn detach(&mut self, generation: u64) {
        if self
            .current
            .as_ref()
            .is_some_and(|current| current.id == generation)
            && let Some(current) = self.current.take()
        {
            current.abort();
            self.registry.set_generation(None);
        }
    }

    fn admit(&mut self, admission: Admission) {
        if !self.running() {
            return;
        }
        let Some(current) = self.current.as_ref() else {
            return;
        };
        if current.id != admission.generation {
            return;
        }
        let mut tasks = Vec::new();
        for AdmittedGroup {
            index,
            first_run,
            plan,
        } in admission.groups
        {
            if let Some(task) = self.group_task(index) {
                tasks.push((task, first_run, plan));
            }
        }
        let Some(current) = self.current.as_mut() else {
            return;
        };
        for (task, first_run, plan) in tasks {
            let index = task.index;
            self.registry
                .update(index, Some(current.id), |status| status.enabled = true);
            let worker = Worker {
                generation: current.id,
                port: Arc::clone(&current.port),
            };
            let name = task.spec.group.clone();
            let spawned = current
                .groups
                .spawn(task.run(Some(worker), first_run, plan));
            current.names.insert(spawned.id(), name);
        }
    }

    /// Stops the lease: the admission task is aborted, every group and native task is told at
    /// once, the natives and then the groups are joined under one bound, and what is left at
    /// the bound, or at `deadline` when that comes first, is aborted. The warn line names each
    /// task still running then. Without a `deadline`, the aborted tasks are joined until 250 ms
    /// past the bound and then detached.
    async fn stop(mut self, mode: Mode, deadline: Option<Instant>) {
        let bound = match mode {
            Mode::Drain => DRAIN_BOUND,
            _ => LEASE_LOSS_BOUND,
        };
        let mut end = Instant::now() + bound;
        if let Some(deadline) = deadline {
            end = end.min(deadline);
        }
        let (mut groups, mut names) = match self.current.take() {
            Some(current) => {
                current.admission.abort();
                (current.groups, current.names)
            }
            None => (JoinSet::new(), HashMap::new()),
        };
        // Replaces an early Drain fence too, so a lease loss is never read as a drain.
        self.mode.send_replace(mode);
        self.native_stop.send_replace(true);
        let natives = &mut self.natives;
        let running = &mut names;
        let joined = timeout_at(end, async {
            natives.join().await;
            while let Some(joined) = groups.join_next_with_id().await {
                running.remove(&joined_id(&joined));
            }
        })
        .await;
        if joined.is_err() {
            // The native join may have kept groups that already ended from being joined.
            while let Some(joined) = groups.try_join_next_with_id() {
                names.remove(&joined_id(&joined));
            }
            let mut pending = self.natives.running();
            pending.extend(names.into_values());
            pending.sort_unstable();
            tracing::warn!(
                ?mode,
                ?pending,
                "periodic tasks outlived their stop bound; aborting them"
            );
        }
        // A native's thread drops its future there; the join below waits for that. A stop
        // budget's caller bounds it with its own T1. Without one it is bounded here, 250 ms
        // past the stop bound, and a drop that blocks is detached: dropping the set leaves its
        // blocking threads to finish alone.
        self.natives.cancel();
        groups.abort_all();
        let natives = &mut self.natives;
        let aborted = async {
            natives.join().await;
            while groups.join_next().await.is_some() {}
        };
        if deadline.is_some() {
            aborted.await;
        } else if timeout_at(end + ABORT_JOIN_BOUND, aborted).await.is_err() {
            let pending = self.natives.running();
            tracing::warn!(
                ?mode,
                ?pending,
                "aborted periodic tasks did not finish inside 250 ms; detaching them"
            );
        }
    }
}

/// The generation an op group runs against.
struct Worker {
    generation: u64,
    port: Arc<dyn WorkerPort>,
}

/// One attempt: its worker and id.
struct Attempt<'a> {
    worker: &'a Worker,
    id: String,
}

/// How one segment ended.
struct SegmentEnd {
    ok: bool,
    error: Option<String>,
    timed_out: bool,
    skip_rest: bool,
    end: Instant,
    next_delay: Option<Duration>,
}

impl SegmentEnd {
    fn timed_out(error: &str) -> Self {
        Self {
            ok: false,
            error: Some(error.to_owned()),
            timed_out: true,
            skip_rest: true,
            end: Instant::now(),
            next_delay: None,
        }
    }

    fn failed(error: String, skip_rest: bool) -> Self {
        Self {
            ok: false,
            error: Some(error),
            timed_out: false,
            skip_rest,
            end: Instant::now(),
            next_delay: None,
        }
    }
}

/// Why a segment or iteration stopped short of a result.
enum Halt {
    /// The lease is stopping or the exchange closed: the task ends.
    Exit,
    /// The worker refused a request: the group is disabled for the generation.
    Refused(String),
}

/// A finished iteration.
struct Iteration {
    result: LastResult,
    finish: Instant,
    next_delay: Option<Duration>,
}

/// A worker reply to `periodic.start` or `periodic.poll`.
enum Reply {
    Started {
        start_wait: Duration,
    },
    Running,
    Finished(Finished),
    /// A refusal the worker's runner returns as a result, with its reason.
    Refused(String),
}

struct Finished {
    segment: Option<u64>,
    ok: bool,
    error: Option<String>,
    elapsed: Duration,
    next_delay: Option<Duration>,
    skip_rest: bool,
    timed_out: bool,
}

impl Finished {
    /// The segment's end: `anchor` (dispatch plus the reported start wait) plus elapsed.
    fn end(self, anchor: Instant) -> SegmentEnd {
        SegmentEnd {
            ok: self.ok,
            error: self.error,
            timed_out: self.timed_out,
            skip_rest: self.skip_rest,
            end: anchor + self.elapsed,
            next_delay: self.next_delay,
        }
    }
}

fn millis(reply: &Value, field: &str) -> Option<Duration> {
    reply.get(field)?.as_u64().map(Duration::from_millis)
}

fn parse_reply(reply: &Value) -> Option<Reply> {
    match reply.get("status")?.as_str()? {
        "started" => Some(Reply::Started {
            start_wait: millis(reply, "start_wait_ms").unwrap_or(Duration::ZERO),
        }),
        "running" => Some(Reply::Running),
        "finished" => Some(Reply::Finished(Finished {
            segment: reply.get("segment").and_then(Value::as_u64),
            ok: reply.get("ok")?.as_bool()?,
            error: reply
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_owned),
            elapsed: millis(reply, "elapsed_ms").unwrap_or(Duration::ZERO),
            next_delay: millis(reply, "next_delay_ms"),
            skip_rest: reply
                .get("skip_rest")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            timed_out: reply
                .get("timed_out")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        })),
        "refused" => Some(Reply::Refused(reply.get("reason")?.as_str()?.to_owned())),
        _ => None,
    }
}

/// Resolves once the lease stops, with the mode it stopped in.
async fn stopping(mode: &mut watch::Receiver<Mode>) -> Mode {
    match mode.wait_for(|mode| *mode != Mode::Run).await {
        Ok(mode) => *mode,
        Err(_) => Mode::LeaseLost,
    }
}

/// One group's task: its cursor across iterations.
struct GroupTask {
    registry: Arc<Registry>,
    index: usize,
    spec: GroupSpec,
    mode: watch::Receiver<Mode>,
    native_stop: watch::Receiver<bool>,
}

impl GroupTask {
    fn stopped(&self) -> bool {
        *self.mode.borrow() != Mode::Run
    }

    /// Sleeps until `due`. False when the lease stopped first.
    async fn sleep_until(&mut self, due: Instant) -> bool {
        tokio::select! {
            () = sleep_until(due) => true,
            _ = stopping(&mut self.mode) => false,
        }
    }

    /// Runs one exchange. At drain an exchange already in flight may finish within its
    /// bound; at lease loss it is dropped. `None` when the lease stopped.
    async fn exchange(
        &mut self,
        worker: &Worker,
        request: PeriodicRequest,
    ) -> Option<Result<Delivered, PortError>> {
        if self.stopped() {
            return None;
        }
        let mut pending = worker.port.request(request);
        let mode = tokio::select! {
            biased;
            outcome = &mut pending => return Some(outcome),
            mode = stopping(&mut self.mode) => mode,
        };
        match mode {
            Mode::Drain => {
                let _ = timeout(EXCHANGE_DRAIN_BOUND, pending).await;
                None
            }
            _ => None,
        }
    }

    async fn run(mut self, worker: Option<Worker>, first_run: Duration, plan: Vec<PlanSegment>) {
        let generation = worker.as_ref().map(|worker| worker.generation);
        let mut due = Instant::now() + first_run;
        let mut seq: u64 = 0;
        loop {
            if !self.sleep_until(due).await {
                return;
            }
            seq += 1;
            let deadline = self
                .spec
                .iteration_timeout
                .map(|budget| Instant::now() + budget);
            let attempt = worker.as_ref().map(|worker| Attempt {
                worker,
                id: format!("{}:{}:{seq}", worker.generation, self.spec.group),
            });
            match self.iteration(attempt.as_ref(), &plan, deadline).await {
                Ok(iteration) => {
                    let delay = iteration.next_delay.unwrap_or(self.spec.cadence.next);
                    if !iteration.result.ok {
                        tracing::warn!(
                            group = %self.spec.group,
                            error = iteration.result.error.as_deref().unwrap_or(""),
                            timed_out = iteration.result.timed_out,
                            "periodic iteration failed"
                        );
                    }
                    self.registry.update(self.index, generation, |status| {
                        status.last_result = Some(iteration.result);
                        status.interval = Some(delay);
                    });
                    due = iteration.finish + delay;
                }
                Err(Halt::Exit) => return,
                Err(Halt::Refused(reason)) => {
                    tracing::warn!(
                        group = %self.spec.group,
                        %reason,
                        "worker refused a periodic request; the group is disabled"
                    );
                    self.registry.update(self.index, generation, |status| {
                        status.enabled = false;
                        status.refused = Some(format!("refused:{reason}"));
                    });
                    return;
                }
            }
        }
    }

    async fn iteration(
        &mut self,
        attempt: Option<&Attempt<'_>>,
        plan: &[PlanSegment],
        deadline: Option<Instant>,
    ) -> Result<Iteration, Halt> {
        let mut result = LastResult {
            ok: true,
            error: None,
            timed_out: false,
            skipped_rest: false,
        };
        let mut finish = Instant::now();
        let mut next_delay = None;
        // The error scopes a failed native segment ended. A native segment of one is skipped;
        // a Python segment is told them, and the worker skips their steps.
        let mut skip_scopes: Vec<String> = Vec::new();
        for (position, segment) in plan.iter().enumerate() {
            let index = u32::try_from(position).unwrap_or(u32::MAX);
            let end = match (segment, attempt) {
                (PlanSegment::Python, Some(attempt)) => {
                    self.python_segment(attempt, index, deadline, &skip_scopes)
                        .await?
                }
                (PlanSegment::Python, None) => {
                    SegmentEnd::failed("no worker for a Python segment".to_owned(), true)
                }
                (PlanSegment::Native { error_scope, .. }, _)
                    if skip_scopes.contains(error_scope) =>
                {
                    continue;
                }
                (
                    PlanSegment::Native {
                        step,
                        skip_rest_on_error,
                        error_scope,
                    },
                    attempt,
                ) => {
                    let worker = attempt.map(|attempt| attempt.worker.port.as_ref());
                    let end = self.native_segment(step, deadline, worker).await?;
                    if !end.ok && !end.timed_out && *skip_rest_on_error {
                        skip_scopes.push(error_scope.clone());
                    }
                    end
                }
            };
            finish = end.end;
            if end.next_delay.is_some() {
                next_delay = end.next_delay;
            }
            result.timed_out |= end.timed_out;
            if !end.ok {
                result.ok = false;
                if result.error.is_none() {
                    result.error = end.error;
                }
                if end.skip_rest || end.timed_out {
                    result.skipped_rest = position + 1 < plan.len();
                    break;
                }
            }
        }
        Ok(Iteration {
            result,
            finish,
            next_delay,
        })
    }

    async fn python_segment(
        &mut self,
        attempt: &Attempt<'_>,
        segment: u32,
        deadline: Option<Instant>,
        skip_scopes: &[String],
    ) -> Result<SegmentEnd, Halt> {
        let mut backoff = Backoff::new();
        let delivered = loop {
            let request = PeriodicRequest::Start {
                group: self.spec.group.clone(),
                attempt: attempt.id.clone(),
                segment,
                iteration_deadline: deadline,
                skip_scopes: skip_scopes.to_vec(),
            };
            match self.exchange(attempt.worker, request).await {
                None => return Err(Halt::Exit),
                Some(Ok(delivered)) => break delivered,
                Some(Err(PortError::Busy)) => {
                    if !self.sleep_until(Instant::now() + backoff.next_wait()).await {
                        return Err(Halt::Exit);
                    }
                }
                Some(Err(PortError::Expired)) => {
                    return Ok(SegmentEnd::timed_out(
                        "the iteration deadline passed before the segment started",
                    ));
                }
                Some(Err(PortError::Refused(reason))) => return Err(Halt::Refused(reason)),
                Some(Err(PortError::Closed | PortError::Unknown)) => return Err(Halt::Exit),
            }
        };
        let anchor = match parse_reply(&delivered.reply) {
            Some(Reply::Started { start_wait }) => {
                let bound = delivered
                    .received_at
                    .saturating_duration_since(delivered.dispatched_at)
                    .saturating_sub(start_wait);
                self.registry
                    .update(self.index, Some(attempt.worker.generation), |status| {
                        status.record_skew(segment, bound);
                    });
                delivered.dispatched_at + start_wait
            }
            Some(Reply::Running) => delivered.dispatched_at,
            Some(Reply::Finished(finished)) => {
                return self.finished(finished, segment, delivered.dispatched_at);
            }
            Some(Reply::Refused(reason)) => return Err(Halt::Refused(reason)),
            None => return Err(Halt::Refused("malformed_reply".to_owned())),
        };

        let mut poll = Backoff::new();
        loop {
            if !self.sleep_until(Instant::now() + poll.next_wait()).await {
                return Err(Halt::Exit);
            }
            let request = PeriodicRequest::Poll {
                group: self.spec.group.clone(),
                attempt: attempt.id.clone(),
                segment,
            };
            match self.exchange(attempt.worker, request).await {
                None => return Err(Halt::Exit),
                Some(Ok(delivered)) => match parse_reply(&delivered.reply) {
                    Some(Reply::Finished(finished)) => {
                        return self.finished(finished, segment, anchor);
                    }
                    Some(Reply::Running | Reply::Started { .. }) => {}
                    Some(Reply::Refused(reason)) => return Err(Halt::Refused(reason)),
                    None => return Err(Halt::Refused("malformed_reply".to_owned())),
                },
                Some(Err(PortError::Busy)) => {}
                Some(Err(PortError::Refused(reason))) => return Err(Halt::Refused(reason)),
                Some(Err(_)) => return Err(Halt::Exit),
            }
        }
    }

    /// The cursor advances only on a `finished` for its own segment.
    fn finished(
        &self,
        finished: Finished,
        segment: u32,
        anchor: Instant,
    ) -> Result<SegmentEnd, Halt> {
        if finished
            .segment
            .is_some_and(|reported| reported != u64::from(segment))
        {
            return Err(Halt::Refused("segment_mismatch".to_owned()));
        }
        Ok(finished.end(anchor))
    }

    /// Runs one native segment. Its failure ends only the later steps of its error scope, which
    /// the iteration skips, so the end never skips the rest unless it timed out.
    async fn native_segment(
        &mut self,
        step: &str,
        deadline: Option<Instant>,
        worker: Option<&dyn WorkerPort>,
    ) -> Result<SegmentEnd, Halt> {
        let Some(native) = self.registry.native(step) else {
            return Ok(SegmentEnd::failed(
                format!("native step {step} is not bound"),
                false,
            ));
        };
        if deadline.is_some_and(|deadline| deadline <= Instant::now()) {
            return Ok(SegmentEnd::timed_out(
                "the iteration deadline passed before the segment started",
            ));
        }
        if self.stopped() {
            return Err(Halt::Exit);
        }
        let stop = NativeStop(self.native_stop.clone());
        let mut run = match worker {
            Some(worker) => native.run_for_worker(stop, worker),
            None => native.run(stop),
        };
        let expiry = async move {
            match deadline {
                Some(deadline) => sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(expiry);
        let outcome = tokio::select! {
            biased;
            outcome = &mut run => Some(outcome),
            () = &mut expiry => {
                return Ok(SegmentEnd::timed_out(
                    "the native step ran past the iteration deadline",
                ));
            }
            _ = stopping(&mut self.mode) => None,
        };
        let Some(outcome) = outcome else {
            // The step was told to stop with the lease; it gets a bounded time to do so.
            let _ = timeout(NATIVE_STOP_BOUND, run).await;
            return Err(Halt::Exit);
        };
        Ok(SegmentEnd {
            skip_rest: false,
            ok: outcome.ok,
            error: outcome.error,
            timed_out: false,
            end: Instant::now(),
            next_delay: None,
        })
    }
}
