//! Execution and cadence for one admitted periodic group.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::Utc;
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until, timeout};

use crate::lifecycle::no_worker::NoWorkerAuthority;
use crate::periodic::admission::PlanSegment;
use crate::periodic::registry::{
    AttemptContext, GroupSpec, LastResult, NativeStop, Registry, StepOutcome, StepResult,
};
use crate::periodic::steps;

use super::{
    Backoff, Delivered, Mode, NATIVE_STOP_BOUND, PeriodicRequest, PortError, WorkerPort, stopping,
};

/// At drain, the one in-flight exchange of a group may run this long.
const EXCHANGE_DRAIN_BOUND: Duration = Duration::from_secs(30);

/// The generation an op group runs against.
pub(super) struct Worker {
    pub(super) generation: u64,
    pub(super) port: Arc<dyn WorkerPort>,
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
    count: Option<u64>,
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
            count: None,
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
            count: None,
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
            count: None,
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

/// One group's task: its cursor across iterations.
pub(super) struct GroupTask {
    pub(super) registry: Arc<Registry>,
    pub(super) index: usize,
    pub(super) spec: GroupSpec,
    pub(super) mode: watch::Receiver<Mode>,
    /// Fires at lease stop, or when this group's generation is replaced or detached.
    pub(super) native_stop: watch::Receiver<bool>,
    pub(super) authority: Option<Arc<NoWorkerAuthority>>,
    /// Fences results to the attached generation. Lease-native tasks use their lease's registry.
    pub(super) generation: Option<u64>,
    /// The next lease-owned due time when the mapped effect must reattach to each generation.
    pub(super) due: Option<Arc<Mutex<Instant>>>,
}

impl GroupTask {
    fn stopped(&self) -> bool {
        *self.mode.borrow() != Mode::Run
            || *self.native_stop.borrow()
            || self
                .authority
                .as_ref()
                .is_some_and(|proof| !proof.is_current())
    }

    /// Sleeps until `due`. False when the lease or the group's generation stopped first.
    async fn sleep_until(&mut self, due: Instant) -> bool {
        tokio::select! {
            () = sleep_until(due) => true,
            _ = stopping(&mut self.mode) => false,
            _ = self.native_stop.wait_for(|stopped| *stopped) => false,
        }
    }

    /// Runs one exchange. At drain an exchange already in flight may finish within its
    /// bound. Lease loss and generation retirement drop it promptly.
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
            () = async { drop(self.native_stop.wait_for(|stopped| *stopped).await) } => return None,
        };
        match mode {
            Mode::Drain => {
                let _ = timeout(EXCHANGE_DRAIN_BOUND, pending).await;
                None
            }
            _ => None,
        }
    }

    pub(super) async fn run(
        mut self,
        worker: Option<Worker>,
        first_run: Duration,
        plan: Vec<PlanSegment>,
    ) {
        let generation = worker
            .as_ref()
            .map(|worker| worker.generation)
            .or(self.generation);
        self.generation = generation;
        let mut due = self.due.as_ref().map_or_else(
            || Instant::now() + first_run,
            |saved| *saved.lock().unwrap_or_else(PoisonError::into_inner),
        );
        let mut seq: u64 = 0;
        let mut previous_failure = None;
        loop {
            if !self.sleep_until(due).await || self.authority.is_some() && self.stopped() {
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
            let context = self.registry.capture_attempt();
            match self
                .iteration(attempt.as_ref(), &plan, deadline, context.as_ref())
                .await
            {
                Ok(iteration) => {
                    let delay = iteration.next_delay.unwrap_or_else(|| {
                        self.cadence_delay(context.as_ref(), &iteration.result, worker.is_none())
                    });
                    let failure = (!iteration.result.ok).then_some(iteration.result.timed_out);
                    if let Some(timed_out) = failure.filter(|_| failure != previous_failure) {
                        tracing::warn!(
                            group = %self.spec.group,
                            timed_out,
                            "periodic iteration failed"
                        );
                    }
                    previous_failure = failure;
                    self.registry.update(self.index, generation, |status| {
                        let now = Utc::now();
                        status.tick_count = status.tick_count.saturating_add(1);
                        status.last_tick_at = Some(now);
                        if iteration.result.ok {
                            status.last_success_at = Some(now);
                        }
                        status.last_result = Some(iteration.result);
                        status.interval = Some(delay);
                    });
                    due = iteration.finish + delay;
                    if let Some(saved) = &self.due {
                        *saved.lock().unwrap_or_else(PoisonError::into_inner) = due;
                    }
                }
                Err(Halt::Exit) => return,
                Err(Halt::Refused(reason)) => {
                    tracing::warn!(
                        group = %self.spec.group,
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

    /// The delay after an iteration that reported no explicit one. The owning step's cadence
    /// takes precedence, including its shorter failure retry. Workerless runs then use the
    /// group's interval rule, with the fixed cadence as the default.
    fn cadence_delay(
        &self,
        context: Option<&AttemptContext>,
        result: &LastResult,
        workerless: bool,
    ) -> Duration {
        let captured = self.registry.captured_cadence(&self.spec.group);
        let Some((interval, retry)) = captured
            .zip(context)
            .map(|(resolve, context)| resolve(&context.epoch))
        else {
            return context
                .filter(|_| workerless)
                .map_or(self.spec.cadence.next, |context| {
                    self.spec.native_interval(&context.epoch)
                });
        };
        match retry {
            Some(retry) if !result.ok => interval.min(retry),
            _ => interval,
        }
    }

    async fn iteration(
        &mut self,
        attempt: Option<&Attempt<'_>>,
        plan: &[PlanSegment],
        deadline: Option<Instant>,
        context: Option<&AttemptContext>,
    ) -> Result<Iteration, Halt> {
        let mut result = LastResult {
            ok: true,
            error: None,
            timed_out: false,
            skipped_rest: false,
            counts: BTreeMap::new(),
        };
        let mut finish = Instant::now();
        let mut next_delay = None;
        // The error scopes a failed native segment ended. A native segment of one is skipped;
        // a Python segment is told them, and the worker skips their steps.
        let mut skip_scopes: Vec<String> = Vec::new();
        // A Python segment ended with skip_rest (or had no worker): later Python segments are
        // dropped, and only a native whose scope no Python step of the group shares still runs.
        let mut python_skipped = false;
        for (position, segment) in plan.iter().enumerate() {
            let index = u32::try_from(position).unwrap_or(u32::MAX);
            let end = match (segment, attempt) {
                (PlanSegment::Python, _) if python_skipped => {
                    result.skipped_rest = true;
                    continue;
                }
                (
                    PlanSegment::Native {
                        step, error_scope, ..
                    },
                    _,
                ) if python_skipped
                    && !steps::outlasts_python_skip(&self.spec.group, step, error_scope) =>
                {
                    result.skipped_rest = true;
                    continue;
                }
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
                    let end = self.native_segment(step, deadline, worker, context).await?;
                    if !end.ok && !end.timed_out && *skip_rest_on_error {
                        skip_scopes.push(error_scope.clone());
                    }
                    if let Some(count) = end.count {
                        result.counts.insert(step.clone(), count);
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
                if end.timed_out {
                    result.skipped_rest |= position + 1 < plan.len();
                    break;
                }
                // Only a Python segment, or its no-worker arm, ends with skip_rest short of a
                // timeout: a native segment's failure skips its own scope instead.
                if end.skip_rest {
                    python_skipped = true;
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

    fn record_native_result(&self, step: &str, elapsed: Duration, outcome: StepOutcome) {
        self.registry.update(self.index, self.generation, |status| {
            status
                .native_results
                .insert(step.to_owned(), StepResult { elapsed, outcome });
        });
    }

    /// Runs one native segment. Its failure ends only the later steps of its error scope, which
    /// the iteration skips, so the end never skips the rest unless it timed out.
    async fn native_segment(
        &mut self,
        step: &str,
        deadline: Option<Instant>,
        worker: Option<&dyn WorkerPort>,
        context: Option<&AttemptContext>,
    ) -> Result<SegmentEnd, Halt> {
        if self.stopped() {
            return Err(Halt::Exit);
        }
        let Some(native) = self.registry.native(step) else {
            return Ok(SegmentEnd::failed(
                format!("native step {step} is not bound"),
                false,
            ));
        };
        let started = Instant::now();
        if deadline.is_some_and(|deadline| deadline <= started) {
            self.record_native_result(step, Duration::ZERO, StepOutcome::TimedOut);
            return Ok(SegmentEnd::timed_out(
                "the iteration deadline passed before the segment started",
            ));
        }
        // A step gets one signal whichever scope stops first. In particular drain_by can
        // fence the lease before the driver receives its command and stops the generation.
        let (stop, signal) = watch::channel(false);
        let mut run = native.run(NativeStop(signal), context, worker);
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
            _ = stopping(&mut self.mode) => None,
            () = async { drop(self.native_stop.wait_for(|stopped| *stopped).await) } => None,
            () = &mut expiry => {
                self.record_native_result(step, started.elapsed(), StepOutcome::TimedOut);
                return Ok(SegmentEnd::timed_out(
                    "the native step ran past the iteration deadline",
                ));
            }
        };
        let Some(outcome) = outcome else {
            // The step was told to stop with the lease or its generation; it gets a bounded
            // time to do so.
            stop.send_replace(true);
            let _ = timeout(NATIVE_STOP_BOUND, run).await;
            return Err(Halt::Exit);
        };
        let end = Instant::now();
        let step_outcome = if outcome.ok {
            StepOutcome::Succeeded
        } else {
            StepOutcome::Failed
        };
        self.record_native_result(step, end - started, step_outcome);
        Ok(SegmentEnd {
            skip_rest: false,
            ok: outcome.ok,
            error: outcome.error,
            timed_out: false,
            end,
            next_delay: outcome.next_delay,
            count: outcome.count,
        })
    }
}

#[cfg(test)]
#[path = "group_task/tests.rs"]
mod tests;
