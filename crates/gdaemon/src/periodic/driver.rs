//! The lease's periodic command loop and the request surface it drives the worker through.
//!
//! The command loop holds the lease-native groups for the lease and attaches and detaches
//! generations. Each generation admits groups gated on recovery, runs the groups that
//! need worker segments and its ready generation-native groups; a replaced or detached
//! generation's native groups are stopped and joined before the next generation admits. The
//! command loop never awaits a worker reply itself.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::recovery_step::RecoverySlot;
use gobby_core::write_fence::WriteFence;
use serde_json::Value;
use tokio::sync::{mpsc, watch};
use tokio::task::{Id, JoinError, JoinHandle, JoinSet};
use tokio::time::{Instant, timeout_at};

use crate::front_door::worker_admission::AdmissionHandle;
use crate::lifecycle::no_worker::{NoWorkerAuthority, mapped_receipts};
use crate::lifecycle::recovery::driver::RecoveryDriver;
use crate::periodic::AdmissionDeps;
use crate::periodic::admission::{
    Admission, AdmittedGroup, PlanSegment, admit_generation, missing_slot, native_schedule,
};
use crate::periodic::native_tasks::NativeTasks;
use crate::periodic::registry::{
    GroupOrigin, GroupSpec, NativeFuture, NativeOutcome, Registry, SegmentSpec,
};

mod group_task;
mod native_attachment;

use group_task::{GroupTask, Worker};

/// The first busy retry and the first poll wait after a start.
const BACKOFF_FIRST: Duration = Duration::from_millis(100);
/// The busy retry and poll wait double up to this.
const BACKOFF_MAX: Duration = Duration::from_secs(2);
/// A running native step gets this long to stop once it is asked to.
pub(crate) const NATIVE_STOP_BOUND: Duration = Duration::from_secs(5);
/// The whole drain.
pub(crate) const DRAIN_BOUND: Duration = Duration::from_secs(35);
/// The whole lease-loss teardown.
pub(crate) const LEASE_LOSS_BOUND: Duration = Duration::from_secs(5);
/// Time to join cancelled tasks after the stop bound on replacement or unbudgeted shutdown.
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
                next_delay: None,
                count: None,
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
    pub(crate) owner_proof: Option<crate::lifecycle::ownership::OwnerProof>,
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
    AttachNative(Arc<NoWorkerAuthority>, BTreeSet<RecoverySlot>),
    Detach(u64),
    /// Drain, with the join bound cut at the deadline when one is given.
    Drain(Option<Instant>),
    LeaseLost,
}

/// The handle to a lease's periodic command loop.
pub struct DriverHandle {
    commands: mpsc::UnboundedSender<Command>,
    task: JoinHandle<()>,
    _report: Option<super::owners::PublishedReport>,
    /// Clones of the lease's senders, so `drain_by` fences the lease synchronously.
    mode: watch::Sender<Mode>,
    native_stop: watch::Sender<bool>,
    last_native_generation: AtomicU64,
    /// The lease's outgoing native groups whose join has not ended.
    #[cfg(test)]
    unsettled: watch::Receiver<BTreeSet<usize>>,
}

impl DriverHandle {
    /// Spawns the lease's command loop over `registry`.
    pub(crate) fn spawn(registry: Arc<Registry>, deps: AdmissionDeps) -> Self {
        Self::spawn_inner(registry, deps, None)
    }

    pub(crate) fn spawn_fenced(
        registry: Arc<Registry>,
        deps: AdmissionDeps,
        fence: WriteFence,
    ) -> Self {
        registry.close_bindings();
        Self::spawn_inner(registry, deps, Some(fence))
    }

    fn spawn_inner(
        registry: Arc<Registry>,
        deps: AdmissionDeps,
        native_fence: Option<WriteFence>,
    ) -> Self {
        let (commands, receiver) = mpsc::unbounded_channel();
        let mode = watch::channel(Mode::Run).0;
        let native_stop = watch::channel(false).0;
        let unsettled = watch::channel(BTreeSet::new()).0;
        #[cfg(test)]
        let observed = unsettled.subscribe();
        let task = tokio::spawn(command_loop(
            registry,
            deps,
            receiver,
            mode.clone(),
            native_stop.clone(),
            unsettled,
            native_fence,
        ));
        Self {
            commands,
            task,
            _report: None,
            mode,
            native_stop,
            last_native_generation: AtomicU64::new(0),
            #[cfg(test)]
            unsettled: observed,
        }
    }

    pub(crate) fn with_report(mut self, report: Option<super::owners::PublishedReport>) -> Self {
        self._report = report;
        self
    }

    /// Waits until no outgoing native's join is pending.
    #[cfg(test)]
    pub(crate) async fn settled(&self) {
        let mut unsettled = self.unsettled.clone();
        unsettled
            .wait_for(BTreeSet::is_empty)
            .await
            .expect("the lease's command loop is still running");
    }

    /// Spawns `attachment`'s admission task.
    pub fn attach(&self, attachment: Attachment) {
        let _ = self.commands.send(Command::Attach(attachment, None));
    }

    pub(crate) fn attach_native(
        &self,
        proof: NoWorkerAuthority,
        succeeded: BTreeSet<RecoverySlot>,
    ) -> bool {
        let generation = proof.generation();
        let previous = self
            .last_native_generation
            .fetch_max(generation, Ordering::Relaxed);
        generation > previous
            && self
                .commands
                .send(Command::AttachNative(Arc::new(proof), succeeded))
                .is_ok()
    }

    #[cfg(unix)]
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

enum GenerationOwner {
    Worker(Arc<dyn WorkerPort>),
    Native(Arc<NoWorkerAuthority>),
}

/// The attached generation: its admission task and its op group tasks.
struct Generation {
    id: u64,
    owner: GenerationOwner,
    succeeded: BTreeSet<RecoverySlot>,
    admission: JoinHandle<()>,
    groups: JoinSet<()>,
    /// Each group task's group name, by task id.
    names: HashMap<Id, String>,
    /// Stops this generation's native groups when it is replaced, detached or the lease ends.
    native_stop: watch::Sender<bool>,
    /// Groups with native work, keyed by row so each retirement can settle separately.
    natives: BTreeMap<usize, NativeTasks>,
    /// Rows still retiring at this generation's admission deadline.
    withheld: BTreeSet<usize>,
}

impl Generation {
    fn new(
        id: u64,
        owner: GenerationOwner,
        succeeded: BTreeSet<RecoverySlot>,
        admission: JoinHandle<()>,
    ) -> Self {
        Self {
            id,
            owner,
            succeeded,
            admission,
            groups: JoinSet::new(),
            names: HashMap::new(),
            native_stop: watch::channel(false).0,
            natives: BTreeMap::new(),
            withheld: BTreeSet::new(),
        }
    }

    /// Aborts admission and Python-only groups, then signals native-capable groups for joining.
    fn retire(mut self) -> BTreeMap<usize, NativeTasks> {
        self.admission.abort();
        self.groups.abort_all();
        self.native_stop.send_replace(true);
        self.natives
    }

    fn spawn_native(
        &mut self,
        index: usize,
        name: String,
        task: impl Future<Output = ()> + Send + 'static,
    ) {
        self.natives
            .entry(index)
            .or_insert_with(NativeTasks::new)
            .spawn(name, task);
    }
}

/// Marks an outgoing row unsettled until its join ends or the lease ends.
struct Retirement {
    unsettled: watch::Sender<BTreeSet<usize>>,
    index: usize,
}

impl Retirement {
    fn begin(unsettled: &watch::Sender<BTreeSet<usize>>, index: usize) -> Self {
        unsettled.send_modify(|pending| {
            pending.insert(index);
        });
        Self {
            unsettled: unsettled.clone(),
            index,
        }
    }
}

impl Drop for Retirement {
    fn drop(&mut self) {
        self.unsettled.send_modify(|pending| {
            pending.remove(&self.index);
        });
    }
}

struct Lease {
    registry: Arc<Registry>,
    deps: AdmissionDeps,
    mode: watch::Sender<Mode>,
    native_stop: watch::Sender<bool>,
    native_fence: Option<WriteFence>,
    natives: NativeTasks,
    native_started: BTreeSet<usize>,
    mapped_due: BTreeMap<usize, Arc<Mutex<Instant>>>,
    current: Option<Generation>,
    admitted: mpsc::UnboundedSender<Admitted>,
    /// Joins of retiring rows. A row is cancelled at the stop deadline and stays unsettled
    /// until its join returns, even if admission has already used up the join allowance.
    retiring: JoinSet<()>,
    /// The native groups whose outgoing generation's join has not ended. A new generation
    /// admits nothing until the set is empty or `settle_by` passes, then withholds the rest.
    unsettled: watch::Sender<BTreeSet<usize>>,
    /// The latest retirement's stop deadline plus its abort-join allowance.
    settle_by: Instant,
}

enum Admitted {
    Native {
        generation: u64,
        succeeded: BTreeSet<RecoverySlot>,
        withheld: BTreeSet<usize>,
    },
    NoWorker(Arc<NoWorkerAuthority>, BTreeSet<usize>),
    Worker(Admission),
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
    unsettled: watch::Sender<BTreeSet<usize>>,
    native_fence: Option<WriteFence>,
) {
    let (admitted, mut admissions) = mpsc::unbounded_channel();
    let mut lease = Lease {
        registry,
        deps,
        mode,
        native_stop,
        native_fence,
        natives: NativeTasks::new(),
        native_started: BTreeSet::new(),
        mapped_due: BTreeMap::new(),
        current: None,
        admitted,
        retiring: JoinSet::new(),
        unsettled,
        settle_by: Instant::now(),
    };
    lease.start_natives(&BTreeSet::new(), None);
    let (end, deadline) = loop {
        tokio::select! {
            command = commands.recv() => match command {
                Some(Command::Attach(attachment, admission)) => lease.attach(attachment, admission),
                Some(Command::AttachNative(proof, succeeded)) => lease.attach_native(proof, succeeded),
                Some(Command::Detach(generation)) => lease.detach(generation),
                Some(Command::Drain(deadline)) => break (Mode::Drain, deadline),
                Some(Command::LeaseLost) | None => break (Mode::LeaseLost, None),
            },
            Some(admission) = admissions.recv() => match admission {
                Admitted::Native { generation, succeeded, withheld } => {
                    if lease.running()
                        && let Some(current) = lease.current.as_mut().filter(|current| current.id == generation)
                    {
                        current.withheld = withheld;
                        lease.start_natives(&succeeded, None);
                        lease.start_generation_natives(None);
                    }
                }
                Admitted::NoWorker(proof, withheld) => lease.start_no_worker(&proof, withheld),
                Admitted::Worker(admission) => lease.admit(admission),
            },
        }
    };
    lease.stop(end, deadline).await;
}

impl Lease {
    fn group_task(&self, index: usize, spec: GroupSpec) -> GroupTask {
        GroupTask {
            registry: Arc::clone(&self.registry),
            index,
            spec,
            mode: self.mode.subscribe(),
            native_stop: self.native_stop.subscribe(),
            authority: None,
            generation: None,
            due: None,
        }
    }

    /// Starts each lease-native or generation-native group once its recovery prerequisites
    /// have succeeded. A worker row, whatever its bound natives, starts only from admission.
    fn start_natives(
        &mut self,
        succeeded: &BTreeSet<RecoverySlot>,
        authority: Option<&Arc<NoWorkerAuthority>>,
    ) {
        for (index, spec) in self.registry.groups().into_iter().enumerate() {
            if authority.is_some_and(|proof| !proof.is_current()) {
                return;
            }
            if spec.origin != GroupOrigin::LeaseNative
                || self.native_started.contains(&index)
                || !self.registry.mapped_steps(&spec).is_empty()
            {
                continue;
            }
            let Some(plan) = self.native_plan(index, &spec, succeeded, None) else {
                continue;
            };
            self.native_started.insert(index);
            self.registry.update(index, None, |status| {
                status.enabled = true;
                status.withheld = None;
            });
            let task = GroupTask {
                authority: authority.cloned(),
                ..self.group_task(index, spec)
            };
            let first_run = task.spec.cadence.first_run;
            let name = task.spec.group.clone();
            self.natives.spawn(name, task.run(None, first_run, plan));
        }
    }

    /// Starts the current generation's native groups whose slots succeeded, whose previous
    /// owner settled and whose owner holds its ready receipt for the generation. Their results
    /// are fenced to it.
    fn start_generation_natives(&mut self, mapped: Option<&BTreeSet<usize>>) {
        let Some(current) = self.current.as_ref() else {
            return;
        };
        let generation = current.id;
        let mut scheduled = match &current.owner {
            GenerationOwner::Native(proof) => {
                let captured = self.registry.capture_attempt();
                native_schedule(
                    &self.registry,
                    &current.succeeded,
                    captured.as_ref().map(|attempt| &attempt.epoch),
                    proof,
                    self.deps,
                    &current.withheld,
                )
            }
            GenerationOwner::Worker(_) => BTreeMap::new(),
        };
        let specs = self.registry.groups();
        let scheduled_names: BTreeSet<_> = scheduled
            .keys()
            .map(|&index| specs[index].group.clone())
            .collect();
        for (index, spec) in specs.into_iter().enumerate() {
            let Some(current) = self.current.as_ref() else {
                return;
            };
            let selected = !self.registry.mapped_steps(&spec).is_empty();
            let authority = match &current.owner {
                GenerationOwner::Native(proof) => Some(proof),
                GenerationOwner::Worker(_) => None,
            };
            let admitted = match (mapped, authority) {
                (Some(mapped), None) => mapped.contains(&index),
                (_, Some(_)) => {
                    spec.origin == GroupOrigin::GenerationNative
                        || selected && spec.origin == GroupOrigin::LeaseNative
                }
                (None, None) => !selected && spec.origin == GroupOrigin::GenerationNative,
            };
            if authority.is_some_and(|proof| !proof.is_current())
                || current.natives.contains_key(&index)
                || current.withheld.contains(&index)
            {
                continue;
            }
            let (first_run, plan) = if let Some(row) = scheduled.remove(&index) {
                (row.first_run, row.plan)
            } else {
                if !admitted {
                    continue;
                }
                let Some(plan) =
                    self.native_plan(index, &spec, &current.succeeded, Some(generation))
                else {
                    continue;
                };
                if let Some(ready) = self.registry.ready(&spec.group)
                    && !ready(generation)
                {
                    self.registry.update(index, Some(generation), |status| {
                        status.withheld = Some("withheld:not_ready".to_owned());
                    });
                    continue;
                }
                if authority.is_some()
                    && selected
                    && !mapped_receipts(
                        &self.registry,
                        &spec,
                        &current.succeeded,
                        generation,
                        |member| {
                            (member.origin != GroupOrigin::WorkerRow
                                || scheduled_names.contains(&member.group))
                                && missing_slot(member, &current.succeeded, self.deps).is_none()
                        },
                    )
                {
                    self.registry.update(index, Some(generation), |status| {
                        status.withheld = Some("withheld:owner_binding_unproven".to_owned());
                    });
                    continue;
                }
                (spec.cadence.first_run, plan)
            };
            let authority = authority.cloned();
            let due = (spec.origin == GroupOrigin::LeaseNative).then(|| {
                Arc::clone(self.mapped_due.entry(index).or_insert_with(|| {
                    Arc::new(Mutex::new(Instant::now() + spec.cadence.first_run))
                }))
            });
            let task = self.group_task(index, spec);
            let Some(current) = self.current.as_mut() else {
                return;
            };
            self.registry.update(index, Some(generation), |status| {
                status.enabled = true;
                status.withheld = None;
            });
            let task = GroupTask {
                native_stop: current.native_stop.subscribe(),
                authority,
                generation: Some(generation),
                due,
                ..task
            };
            let name = task.spec.group.clone();
            current.spawn_native(index, name, task.run(None, first_run, plan));
        }
    }

    /// The native plan of group `index` when its slots succeeded and every step is bound. A
    /// missing slot is shown as the group's withheld reason, fenced to `generation`.
    fn native_plan(
        &self,
        index: usize,
        spec: &GroupSpec,
        succeeded: &BTreeSet<RecoverySlot>,
        generation: Option<u64>,
    ) -> Option<Vec<PlanSegment>> {
        match missing_slot(spec, succeeded, self.deps) {
            None => {}
            Some(Some(slot)) => {
                self.registry.update(index, generation, |status| {
                    status.withheld = Some(format!("withheld:{slot:?}"));
                });
                return None;
            }
            Some(None) => return None,
        }
        if self.native_fence.is_some()
            && (spec.segments.is_empty()
                || spec
                    .segments
                    .iter()
                    .any(|segment| matches!(segment, SegmentSpec::Python { .. })))
        {
            return None;
        }
        let mut plan = Vec::new();
        for segment in &spec.segments {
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
        plan.iter()
            .all(|segment| match segment {
                PlanSegment::Native { step, .. } => self.registry.native(step).is_some(),
                PlanSegment::Python => false,
            })
            .then_some(plan)
    }

    /// Tells `generation`'s native groups to stop and joins them in the background within
    /// `NATIVE_STOP_BOUND`, cancelling any still running then, or at once when the lease
    /// stops; either way the join waits for each cancelled future's drop, which the lease's
    /// stop bounds. Its groups stay unsettled until the join ends: the next generation admits
    /// nothing until they settle or the stop deadline passes, and withholds those still
    /// unsettled then.
    fn retire(&mut self, generation: Generation) {
        while self.retiring.try_join_next().is_some() {}
        let natives = generation.retire();
        if natives.is_empty() {
            return;
        }
        let stop_by = Instant::now() + NATIVE_STOP_BOUND;
        self.settle_by = stop_by + ABORT_JOIN_BOUND;
        for (index, mut native) in natives {
            let pending = Retirement::begin(&self.unsettled, index);
            let mut lease_stop = self.native_stop.subscribe();
            self.retiring.spawn(async move {
                let _pending = pending;
                let joined = tokio::select! {
                    joined = timeout_at(stop_by, native.join()) => joined.is_ok(),
                    _ = lease_stop.wait_for(|stopped| *stopped) => false,
                };
                if !joined {
                    native.cancel();
                    native.join().await;
                }
            });
        }
    }

    /// Whether the lease still runs: an attach or admission that reaches the loop after
    /// `drain_by` fenced it starts nothing.
    fn running(&self) -> bool {
        *self.mode.borrow() == Mode::Run
    }

    fn attach(&mut self, attachment: Attachment, gate: Option<(AdmissionHandle, u64)>) {
        if !self.running() || self.native_fence.is_some() {
            return;
        }
        let Attachment {
            generation,
            port,
            succeeded,
            held,
            owner_proof,
        } = attachment;
        self.replace_generation(generation);
        self.registry.show_held(&held);
        let registry = Arc::clone(&self.registry);
        let deps = self.deps;
        let admitted_slots = succeeded.clone();
        let admitted = self.admitted.clone();
        let admission_port = Arc::clone(&port);
        let mut mode = self.mode.subscribe();
        let mut unsettled = self.unsettled.subscribe();
        let settle_by = self.settle_by;
        let admission = tokio::spawn(async move {
            // Ends at its next poll once the lease is fenced, before any further frame.
            let admission = tokio::select! {
                biased;
                _ = stopping(&mut mode) => None,
                admission = async {
                    // Wait out the stop and join allowance, then let the recovery gate open.
                    // A row whose join finishes while the gate is closed is ready to admit.
                    let _ = timeout_at(settle_by, unsettled.wait_for(BTreeSet::is_empty)).await;
                    if let Some((admission, round)) = gate {
                        admission.wait_open(round).await.ok()?;
                    }
                    let withheld = registry.with_unsettled_owner_cohorts(unsettled.borrow().clone());
                    let show_withheld = || {
                        for &index in &withheld {
                            registry.update(index, Some(generation), |status| {
                                status.withheld = Some("withheld:previous_owner_unsettled".to_owned());
                            });
                        }
                    };
                    show_withheld();
                    // The local plan needs recovery, even if the worker stalls at periodic.schedule.
                    admitted.send(Admitted::Native {
                        generation,
                        succeeded: succeeded.clone(),
                        withheld: withheld.clone(),
                    }).ok()?;
                    let admission = admit_generation(generation, &*admission_port, &succeeded, &registry, deps, owner_proof.as_ref()).await;
                    // Schedule validation can set a secondary withholding reason.
                    show_withheld();
                    admission
                } => admission,
            };
            if let Some(admission) = admission {
                let _ = admitted.send(Admitted::Worker(admission));
            }
        });
        self.current = Some(Generation::new(
            generation,
            GenerationOwner::Worker(port),
            admitted_slots,
            admission,
        ));
    }

    fn replace_generation(&mut self, generation: u64) {
        // Fence the outgoing generation's late results before telling its groups to stop.
        self.registry.set_generation(Some(generation));
        if let Some(previous) = self.current.take() {
            self.retire(previous);
        }
    }

    fn detach(&mut self, generation: u64) {
        if self
            .current
            .as_ref()
            .is_some_and(|current| current.id == generation)
            && let Some(current) = self.current.take()
        {
            self.registry.set_generation(None);
            self.retire(current);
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
        let GenerationOwner::Worker(port) = &current.owner else {
            return;
        };
        let port = Arc::clone(port);
        self.start_generation_natives(Some(&admission.mapped_local));
        let Some(current) = self.current.as_ref() else {
            return;
        };
        let specs = self.registry.groups();
        let mut tasks = Vec::new();
        for AdmittedGroup {
            index,
            first_run,
            plan,
        } in admission.groups
        {
            if !current.withheld.contains(&index)
                && let Some(spec) = specs.get(index)
            {
                tasks.push((self.group_task(index, spec.clone()), first_run, plan));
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
                port: Arc::clone(&port),
            };
            let name = task.spec.group.clone();
            if plan
                .iter()
                .any(|part| matches!(part, PlanSegment::Native { .. }))
            {
                let task = GroupTask {
                    native_stop: current.native_stop.subscribe(),
                    ..task
                };
                current.spawn_native(index, name, task.run(Some(worker), first_run, plan));
            } else {
                let spawned = current
                    .groups
                    .spawn(task.run(Some(worker), first_run, plan));
                current.names.insert(spawned.id(), name);
            }
        }
        self.registry.warn_periodic_health(admission.generation);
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
        // Publish the lease mode before stopping groups so an exchange in flight can honor
        // Drain. Lease loss also replaces a Drain fence set by an earlier drain_by call.
        self.mode.send_replace(mode);
        self.native_stop.send_replace(true);
        let (mut groups, mut names, mut generation_natives) = match self.current.take() {
            Some(current) => {
                current.admission.abort();
                current.native_stop.send_replace(true);
                (current.groups, current.names, current.natives)
            }
            None => (JoinSet::new(), HashMap::new(), BTreeMap::new()),
        };
        let natives = &mut self.natives;
        let retiring = &mut self.retiring;
        let running = &mut names;
        let joined = timeout_at(end, async {
            natives.join().await;
            for group in generation_natives.values_mut() {
                group.join().await;
            }
            while retiring.join_next().await.is_some() {}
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
            pending.extend(
                generation_natives
                    .values_mut()
                    .flat_map(NativeTasks::running),
            );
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
        // blocking threads to finish alone. An outgoing generation's join has already cancelled
        // its native groups at the lease's stop and is waiting for their drops the same way.
        self.natives.cancel();
        for group in generation_natives.values() {
            group.cancel();
        }
        groups.abort_all();
        let natives = &mut self.natives;
        let retiring = &mut self.retiring;
        let aborted = async {
            natives.join().await;
            for group in generation_natives.values_mut() {
                group.join().await;
            }
            while retiring.join_next().await.is_some() {}
            while groups.join_next().await.is_some() {}
        };
        if deadline.is_some() {
            aborted.await;
        } else if timeout_at(end + ABORT_JOIN_BOUND, aborted).await.is_err() {
            let mut pending = self.natives.running();
            pending.extend(
                generation_natives
                    .values_mut()
                    .flat_map(NativeTasks::running),
            );
            tracing::warn!(
                ?mode,
                ?pending,
                "aborted periodic tasks did not finish inside 250 ms; detaching them"
            );
        }
    }
}

/// Resolves once the lease stops, with the mode it stopped in.
async fn stopping(mode: &mut watch::Receiver<Mode>) -> Mode {
    match mode.wait_for(|mode| *mode != Mode::Run).await {
        Ok(mode) => *mode,
        Err(_) => Mode::LeaseLost,
    }
}
