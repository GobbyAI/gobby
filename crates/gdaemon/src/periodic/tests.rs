//! Paused-clock tests for the lease's periodic driver.
//!
//! The worker is a simulated one behind [`WorkerPort`]: it records every frame it is sent, with
//! the driver's monotonic time, and runs each segment for its scripted time. Group and step
//! names are synthetic.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

use super::*;

mod native_schedule;

const GENERATION: u64 = 7;
const MS: Duration = Duration::from_millis(1);
const SECOND: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
struct Frame {
    op: &'static str,
    group: String,
    attempt: String,
    segment: Option<u32>,
    at: Instant,
    deadline_ms: Option<u64>,
    skip_scopes: Vec<String>,
    bound_natives: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
struct SegScript {
    start_wait: Duration,
    elapsed: Duration,
    next_delay: Duration,
    ok: bool,
    skip_rest: bool,
}

impl Default for SegScript {
    fn default() -> Self {
        Self {
            start_wait: Duration::ZERO,
            elapsed: Duration::ZERO,
            next_delay: 60 * SECOND,
            ok: true,
            skip_rest: false,
        }
    }
}

struct Running {
    attempt: String,
    segment: u32,
    ends_at: Instant,
    script: SegScript,
}

#[derive(Default)]
struct FakeState {
    /// The `periodic.schedule` reply; `None` means it never arrives.
    schedule: Option<Value>,
    scripts: HashMap<(String, u32), SegScript>,
    refuse_start: HashMap<String, String>,
    /// Keyed by `(op, group)`: the op is answered with a `refused` result carrying the reason,
    /// the shape the worker's runner returns.
    reply_refusals: HashMap<(&'static str, String), String>,
    frames: Vec<Frame>,
    /// `periodic.start` answers `Busy` before this time.
    busy_until: Option<Instant>,
    busy_attempts: Vec<Instant>,
    /// Every `periodic.start` waits behind a lend of the link until this time.
    hold_until: Option<Instant>,
    expired: Vec<(String, u32, Instant)>,
    start_reply_delay: Duration,
    poll_reply_delay: Duration,
    running: HashMap<String, Running>,
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

impl FakeState {
    fn frame(&mut self, op: &'static str, group: &str, attempt: &str, segment: Option<u32>) {
        self.frames.push(Frame {
            op,
            group: group.to_owned(),
            attempt: attempt.to_owned(),
            segment,
            at: Instant::now(),
            deadline_ms: None,
            skip_scopes: Vec::new(),
            bound_natives: Vec::new(),
        });
    }

    fn reply_refusal(&self, op: &'static str, group: &str) -> Option<Value> {
        let reason = self.reply_refusals.get(&(op, group.to_owned()))?;
        Some(json!({"status": "refused", "reason": reason}))
    }

    /// The reply the worker gives at `now`, and how long it takes to come back.
    fn answer(
        &mut self,
        request: &PeriodicRequest,
        now: Instant,
    ) -> Result<(Option<Value>, Duration), PortError> {
        match request {
            PeriodicRequest::Schedule { bound_natives, .. } => {
                self.frame("periodic.schedule", "", "", None);
                if let Some(frame) = self.frames.last_mut() {
                    frame.bound_natives = bound_natives.clone();
                }
                Ok((self.schedule.clone(), Duration::ZERO))
            }
            PeriodicRequest::Start {
                group,
                attempt,
                segment,
                iteration_deadline,
                skip_scopes,
            } => {
                let deadline_ms = match iteration_deadline {
                    Some(deadline) if *deadline <= now => {
                        self.expired.push((group.clone(), *segment, now));
                        return Err(PortError::Expired);
                    }
                    Some(deadline) => Some(millis(*deadline - now)),
                    None => None,
                };
                self.frame("periodic.start", group, attempt, Some(*segment));
                if let Some(frame) = self.frames.last_mut() {
                    frame.deadline_ms = deadline_ms;
                    frame.skip_scopes = skip_scopes.clone();
                }
                if let Some(reason) = self.refuse_start.get(group) {
                    return Err(PortError::Refused(reason.clone()));
                }
                if let Some(reply) = self.reply_refusal("periodic.start", group) {
                    return Ok((Some(reply), Duration::ZERO));
                }
                let script = self
                    .scripts
                    .get(&(group.clone(), *segment))
                    .copied()
                    .unwrap_or_default();
                self.running.insert(
                    group.clone(),
                    Running {
                        attempt: attempt.clone(),
                        segment: *segment,
                        ends_at: now + script.start_wait + script.elapsed,
                        script,
                    },
                );
                let reply =
                    json!({"status": "started", "start_wait_ms": millis(script.start_wait)});
                Ok((Some(reply), self.start_reply_delay))
            }
            PeriodicRequest::Poll {
                group,
                attempt,
                segment,
            } => {
                self.frame("periodic.poll", group, attempt, Some(*segment));
                if let Some(reply) = self.reply_refusal("periodic.poll", group) {
                    return Ok((Some(reply), Duration::ZERO));
                }
                let Some(running) = self.running.get(group) else {
                    return Err(PortError::Refused("stale_segment".to_owned()));
                };
                if running.attempt != *attempt || running.segment != *segment {
                    return Err(PortError::Refused("stale_segment".to_owned()));
                }
                let reply = if now >= running.ends_at {
                    let script = running.script;
                    json!({
                        "status": "finished",
                        "segment": segment,
                        "ok": script.ok,
                        "error": (!script.ok).then_some("segment failed"),
                        "elapsed_ms": millis(script.elapsed),
                        "next_delay_ms": millis(script.next_delay),
                        "skip_rest": script.skip_rest,
                        "timed_out": false,
                    })
                } else {
                    json!({"status": "running"})
                };
                Ok((Some(reply), self.poll_reply_delay))
            }
        }
    }
}

/// Sets its flag when dropped: the pending future that held it was abandoned.
struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[derive(Clone, Default)]
struct FakeWorker {
    state: Arc<Mutex<FakeState>>,
    schedule_dropped: Arc<AtomicBool>,
}

impl FakeWorker {
    fn scheduling(groups: &[(&str, u64, &[&str])]) -> Self {
        let worker = Self::default();
        worker.with(|state| state.schedule = Some(schedule_reply(groups)));
        worker
    }

    fn sealed() -> Self {
        Self::default()
    }

    fn with<T>(&self, edit: impl FnOnce(&mut FakeState) -> T) -> T {
        edit(&mut self.state.lock().unwrap())
    }

    fn script(&self, group: &str, segment: u32, script: SegScript) {
        self.with(|state| state.scripts.insert((group.to_owned(), segment), script));
    }

    fn frames(&self) -> Vec<Frame> {
        self.with(|state| state.frames.clone())
    }

    fn starts(&self, group: &str) -> Vec<Frame> {
        self.frames()
            .into_iter()
            .filter(|frame| frame.op == "periodic.start" && frame.group == group)
            .collect()
    }
}

impl WorkerPort for FakeWorker {
    fn request(&self, request: PeriodicRequest) -> PortFuture {
        let state = Arc::clone(&self.state);
        let dropped = Arc::clone(&self.schedule_dropped);
        Box::pin(async move {
            let busy = matches!(request, PeriodicRequest::Start { .. }) && {
                let mut state = state.lock().unwrap();
                let now = Instant::now();
                let busy = state.busy_until.is_some_and(|until| now < until);
                if busy {
                    state.busy_attempts.push(now);
                }
                busy
            };
            if busy {
                return Err(PortError::Busy);
            }
            let hold = state.lock().unwrap().hold_until;
            if let (Some(until), PeriodicRequest::Start { .. }) = (hold, &request) {
                tokio::time::sleep_until(until).await;
            }
            let dispatched_at = Instant::now();
            let answer = state.lock().unwrap().answer(&request, dispatched_at);
            let (reply, delay) = answer?;
            let Some(reply) = reply else {
                let _flag = DropFlag(dropped);
                std::future::pending::<()>().await;
                return Err(PortError::Unknown);
            };
            sleep(delay).await;
            Ok(Delivered {
                reply,
                dispatched_at,
                received_at: Instant::now(),
            })
        })
    }
}

/// A `periodic.schedule` reply: each group's first run in ms and its segment kinds, where a
/// native segment is written `native:<step>`.
fn schedule_reply(groups: &[(&str, u64, &[&str])]) -> Value {
    let groups: Vec<Value> = groups
        .iter()
        .map(|(group, first_run_ms, segments)| {
            let segments: Vec<Value> = segments
                .iter()
                .enumerate()
                .map(|(index, kind)| match kind.strip_prefix("native:") {
                    Some(step) => json!({"segment": index, "kind": "native", "step": step}),
                    None => json!({"segment": index, "kind": "python"}),
                })
                .collect();
            json!({"group": group, "first_run_ms": first_run_ms, "segments": segments})
        })
        .collect();
    json!({ "groups": groups })
}

/// One run of a native probe step: when it began, and whether it ended or was dropped.
struct NativeRun {
    began: Instant,
    ended: Option<Instant>,
    dropped: Option<Instant>,
}

/// A native step that runs for `duration`, ignores its stop signal, and reports `ok`.
#[derive(Clone)]
struct ProbeNative {
    step: &'static str,
    duration: Duration,
    ok: bool,
    runs: Arc<Mutex<Vec<NativeRun>>>,
    log: Option<Arc<Mutex<Vec<String>>>>,
}

impl ProbeNative {
    fn new(step: &'static str, duration: Duration) -> Self {
        Self {
            step,
            duration,
            ok: true,
            runs: Arc::default(),
            log: None,
        }
    }

    fn run_count(&self) -> usize {
        self.runs.lock().unwrap().len()
    }

    fn began(&self) -> Vec<Instant> {
        self.runs
            .lock()
            .unwrap()
            .iter()
            .map(|run| run.began)
            .collect()
    }

    fn ended(&self) -> Vec<Instant> {
        self.runs
            .lock()
            .unwrap()
            .iter()
            .filter_map(|run| run.ended)
            .collect()
    }

    fn dropped(&self) -> Vec<Instant> {
        self.runs
            .lock()
            .unwrap()
            .iter()
            .filter_map(|run| run.dropped)
            .collect()
    }
}

/// Marks its run dropped unless the run reached its end.
struct RunGuard {
    runs: Arc<Mutex<Vec<NativeRun>>>,
    index: usize,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        let mut runs = self.runs.lock().unwrap();
        if let Some(run) = runs.get_mut(self.index)
            && run.ended.is_none()
        {
            run.dropped = Some(Instant::now());
        }
    }
}

impl NativeStep for ProbeNative {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let probe = self.clone();
        Box::pin(async move {
            if let Some(log) = &probe.log {
                log.lock().unwrap().push(format!("native:{}", probe.step));
            }
            let index = {
                let mut runs = probe.runs.lock().unwrap();
                runs.push(NativeRun {
                    began: Instant::now(),
                    ended: None,
                    dropped: None,
                });
                runs.len() - 1
            };
            let _guard = RunGuard {
                runs: Arc::clone(&probe.runs),
                index,
            };
            sleep(probe.duration).await;
            if let Some(run) = probe.runs.lock().unwrap().get_mut(index) {
                run.ended = Some(Instant::now());
            }
            NativeOutcome {
                ok: probe.ok,
                error: (!probe.ok).then(|| format!("{} failed", probe.step)),
                next_delay: None,
                count: None,
            }
        })
    }
}

fn python(step: &str) -> SegmentSpec {
    SegmentSpec::Python {
        steps: vec![step.to_owned()],
    }
}

fn native(step: &str, skip_rest_on_error: bool) -> SegmentSpec {
    native_in(step, skip_rest_on_error, "pass")
}

fn native_in(step: &str, skip_rest_on_error: bool, error_scope: &str) -> SegmentSpec {
    SegmentSpec::Native {
        step: step.to_owned(),
        skip_rest_on_error,
        error_scope: error_scope.to_owned(),
    }
}

fn group(name: &str, segments: Vec<SegmentSpec>) -> GroupSpec {
    GroupSpec {
        group: name.to_owned(),
        origin: GroupOrigin::WorkerRow,
        segments,
        slots: Vec::new(),
        node_slots: None,
        hub_only: false,
        iteration_timeout: None,
        cadence: Cadence {
            first_run: Duration::ZERO,
            next: 60 * SECOND,
        },
    }
}

fn native_group(name: &str, step: &str, next: Duration) -> GroupSpec {
    GroupSpec {
        origin: GroupOrigin::GenerationNative,
        cadence: Cadence {
            first_run: Duration::ZERO,
            next,
        },
        ..group(name, vec![native(step, false)])
    }
}

/// A native group the lease owns: it starts at lease entry, with no generation attached.
fn lease_group(name: &str, step: &str, next: Duration) -> GroupSpec {
    GroupSpec {
        origin: GroupOrigin::LeaseNative,
        ..native_group(name, step, next)
    }
}

fn driver(registry: &Arc<Registry>) -> DriverHandle {
    start(
        RunnerMode::Rust,
        Arc::clone(registry),
        AdmissionDeps { hub: true },
    )
    .expect("Rust mode starts the periodic driver")
}

fn attach(handle: &DriverHandle, generation: u64, worker: &FakeWorker) {
    handle.attach(Attachment {
        generation,
        port: Arc::new(worker.clone()),
        succeeded: BTreeSet::new(),
        owner_proof: None,
        held: BTreeMap::new(),
    });
}

fn offsets(frames: &[Frame], origin: Instant) -> Vec<Duration> {
    frames.iter().map(|frame| frame.at - origin).collect()
}

fn last_result(registry: &Registry, group: &str) -> Option<LastResult> {
    registry
        .statuses()
        .group(group)
        .and_then(|status| status.last_result.clone())
}

#[tokio::test(start_paused = true)]
async fn first_run_rules_start_each_group_at_its_scheduled_offset() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let registry = Arc::new(Registry::new(vec![
        group("alpha", vec![python("a")]),
        group("beta", vec![python("b")]),
        group("gamma", vec![python("c")]),
    ]));
    let worker = FakeWorker::scheduling(&[
        ("alpha", 0, &["python"]),
        ("beta", 5_000, &["python"]),
        ("gamma", 120_000, &["python"]),
    ]);
    let handle = driver(&registry);
    let origin = Instant::now();
    attach(&handle, GENERATION, &worker);
    sleep(200 * SECOND).await;

    let first = |name: &str| offsets(&worker.starts(name), origin).first().copied();
    assert_eq!(
        first("alpha"),
        Some(Duration::ZERO),
        "an immediate group starts at attach"
    );
    assert_eq!(
        first("beta"),
        Some(5 * SECOND),
        "a delayed group starts at its first-run delay"
    );
    assert_eq!(
        first("gamma"),
        Some(120 * SECOND),
        "a sleep-first group waits its interval"
    );
}

#[tokio::test(start_paused = true)]
async fn segment_plan_runs_python_native_python_in_order() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let log = Arc::new(Mutex::new(Vec::new()));
    let probe = ProbeNative {
        log: Some(Arc::clone(&log)),
        ..ProbeNative::new("probe-step", SECOND)
    };
    let registry = Arc::new(Registry::new(vec![group(
        "alpha",
        vec![python("a1"), native("probe-step", true), python("a3")],
    )]));
    let bound = registry.bind_native("probe-step", Arc::new(probe.clone()));
    assert_eq!(bound, Ok(()), "binding before start is accepted");
    let worker =
        FakeWorker::scheduling(&[("alpha", 0, &["python", "native:probe-step", "python"])]);
    worker.script(
        "alpha",
        0,
        SegScript {
            elapsed: 2 * SECOND,
            ..SegScript::default()
        },
    );
    let handle = driver(&registry);
    let origin = Instant::now();
    attach(&handle, GENERATION, &worker);
    sleep(30 * SECOND).await;

    let schedule = worker
        .frames()
        .into_iter()
        .find(|frame| frame.op == "periodic.schedule");
    assert_eq!(
        schedule.map(|frame| frame.bound_natives),
        Some(vec!["probe-step".to_owned()]),
        "periodic.schedule names the bound natives"
    );
    let mut events: Vec<String> = worker
        .starts("alpha")
        .iter()
        .map(|frame| format!("start:{}", frame.segment.unwrap_or(u32::MAX)))
        .collect();
    events.truncate(2);
    assert_eq!(
        events,
        ["start:0", "start:2"],
        "the two Python segments start in plan order"
    );
    // Segment 0 ends at 2 s, but the driver learns that only from the first poll that answers
    // `finished`; the native segment starts on that observation, with no grid wait.
    let observed = worker
        .frames()
        .into_iter()
        .find(|frame| {
            frame.op == "periodic.poll"
                && frame.segment == Some(0)
                && frame.at - origin >= 2 * SECOND
        })
        .map(|frame| frame.at - origin);
    let native_began = probe.began().first().map(|at| *at - origin);
    assert!(
        observed.is_some(),
        "segment 0's finish is observed by a poll: {:?}",
        worker.frames()
    );
    assert_eq!(
        native_began, observed,
        "the native segment starts when segment 0's finish is observed"
    );
    // The native segment ends at a time the driver measures itself; segment 2 starts after it,
    // within the 2 s observation bound.
    let native_ended = probe.ended().first().map(|at| *at - origin);
    let segment_two = worker.starts("alpha").get(1).map(|frame| frame.at - origin);
    assert!(
        native_ended
            .zip(segment_two)
            .is_some_and(|(ended, started)| { started >= ended && started <= ended + 2 * SECOND }),
        "segment 2 starts within 2 s after the native segment ends: ended {native_ended:?}, \
         segment 2 at {segment_two:?}"
    );
}

/// Runs one Python group whose start is dispatched at 0 and whose `started` reply arrives at
/// 3 s, and returns its start offsets and its recorded start-skew bounds.
async fn delayed_started_reply(start_wait: Duration) -> (Vec<Duration>, Option<Vec<SegmentSkew>>) {
    let registry = Arc::new(Registry::new(vec![group("alpha", vec![python("a")])]));
    let worker = FakeWorker::scheduling(&[("alpha", 0, &["python"])]);
    worker.script(
        "alpha",
        0,
        SegScript {
            start_wait,
            elapsed: 5 * SECOND,
            next_delay: 60 * SECOND,
            ..SegScript::default()
        },
    );
    worker.with(|state| state.start_reply_delay = 3 * SECOND);
    let handle = driver(&registry);
    let origin = Instant::now();
    attach(&handle, GENERATION, &worker);
    sleep(100 * SECOND).await;

    let starts = offsets(&worker.starts("alpha"), origin);
    let skew = registry
        .statuses()
        .group("alpha")
        .map(|status| status.start_skew.clone());
    (starts, skew)
}

#[tokio::test(start_paused = true)]
async fn delayed_started_reply_still_ends_at_the_true_finish() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let (starts, skew) = delayed_started_reply(Duration::ZERO).await;
    assert_eq!(
        starts.first().copied(),
        Some(Duration::ZERO),
        "the start is dispatched at 0"
    );
    assert_eq!(
        starts.get(1).copied(),
        Some(65 * SECOND),
        "the segment ends at 0 + 5 s, not 3 s + 5 s, so the next start is 5 s + the 60 s delay"
    );
    assert_eq!(
        skew,
        Some(vec![SegmentSkew {
            segment: 0,
            bound: 3 * SECOND
        }]),
        "the status records the bound received 3 s - dispatched 0 - start wait 0"
    );
}

#[tokio::test(start_paused = true)]
async fn finish_adds_the_reported_start_wait() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let (starts, skew) = delayed_started_reply(SECOND).await;
    assert_eq!(
        starts.get(1).copied(),
        Some(66 * SECOND),
        "next start = dispatch 0 + start wait 1 s + elapsed 5 s + delay 60 s, not the 3 s reply"
    );
    assert_eq!(
        skew,
        Some(vec![SegmentSkew {
            segment: 0,
            bound: 2 * SECOND
        }]),
        "the status records received 3 s - dispatched 0 - start wait 1 s"
    );
}

#[tokio::test(start_paused = true)]
async fn start_queued_past_the_iteration_deadline_sends_no_frame_and_skips_the_rest() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let registry = Arc::new(Registry::new(vec![GroupSpec {
        iteration_timeout: Some(10 * SECOND),
        ..group("alpha", vec![python("a1"), native("a2", false)])
    }]));
    let later = ProbeNative::new("a2", SECOND);
    let _ = registry.bind_native("a2", Arc::new(later.clone()));
    // A Python segment and the bound native after it, as the worker partitions the row.
    let worker = FakeWorker::scheduling(&[("alpha", 0, &["python", "native:a2"])]);
    let origin = Instant::now();
    worker.with(|state| state.hold_until = Some(origin + 15 * SECOND));
    let handle = driver(&registry);
    attach(&handle, GENERATION, &worker);
    sleep(30 * SECOND).await;

    let expired: Vec<(String, u32)> = worker.with(|state| {
        state
            .expired
            .iter()
            .map(|(group, segment, _)| (group.clone(), *segment))
            .collect()
    });
    assert_eq!(
        expired,
        [("alpha".to_owned(), 0)],
        "the queued start reached dispatch after its deadline"
    );
    assert!(
        worker.starts("alpha").is_empty(),
        "no start frame was written"
    );
    assert_eq!(later.run_count(), 0, "the later segment never ran");
    let result = last_result(&registry, "alpha");
    assert_eq!(
        result.map(|result| (result.ok, result.timed_out, result.skipped_rest)),
        Some((false, true, true)),
        "the segment timed out and the rest of the iteration was skipped"
    );
}

#[tokio::test(start_paused = true)]
async fn next_start_is_finish_plus_delay_with_no_catch_up() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let registry = Arc::new(Registry::new(vec![group("alpha", vec![python("a")])]));
    let worker = FakeWorker::scheduling(&[("alpha", 0, &["python"])]);
    worker.script(
        "alpha",
        0,
        SegScript {
            elapsed: 5 * SECOND,
            next_delay: SECOND,
            ..SegScript::default()
        },
    );
    worker.with(|state| state.poll_reply_delay = 10 * SECOND);
    let handle = driver(&registry);
    let origin = Instant::now();
    attach(&handle, GENERATION, &worker);
    sleep(90 * SECOND).await;

    let starts = offsets(&worker.starts("alpha"), origin);
    assert!(
        starts.len() >= 2,
        "the group ran more than once: {starts:?}"
    );
    assert!(
        starts[1] > 16 * SECOND,
        "the next start waits for the late finish observation: {starts:?}"
    );
    let gaps: Vec<Duration> = starts.windows(2).map(|pair| pair[1] - pair[0]).collect();
    assert!(
        gaps.iter().all(|gap| *gap >= 6 * SECOND),
        "each start is at least finish + delay after the last, with no burst: {gaps:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn busy_queue_retries_the_start_without_a_burst() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let registry = Arc::new(Registry::new(vec![group("alpha", vec![python("a")])]));
    let worker = FakeWorker::scheduling(&[("alpha", 0, &["python"])]);
    let origin = Instant::now();
    worker.with(|state| state.busy_until = Some(origin + 1500 * MS));
    let handle = driver(&registry);
    attach(&handle, GENERATION, &worker);
    sleep(70 * SECOND).await;

    let busy: Vec<Duration> =
        worker.with(|state| state.busy_attempts.iter().map(|at| *at - origin).collect());
    assert_eq!(
        busy,
        [Duration::ZERO, 100 * MS, 300 * MS, 700 * MS],
        "retries at 100 ms doubling"
    );
    let starts = offsets(&worker.starts("alpha"), origin);
    assert_eq!(
        starts,
        [1500 * MS, 61_500 * MS],
        "one accepted start per due time, the next due from that finish"
    );
}

#[tokio::test(start_paused = true)]
async fn one_attempt_per_group_is_in_flight() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let registry = Arc::new(Registry::new(vec![group("alpha", vec![python("a")])]));
    let worker = FakeWorker::scheduling(&[("alpha", 0, &["python"])]);
    worker.script(
        "alpha",
        0,
        SegScript {
            elapsed: 100 * SECOND,
            next_delay: SECOND,
            ..SegScript::default()
        },
    );
    let handle = driver(&registry);
    let origin = Instant::now();
    attach(&handle, GENERATION, &worker);
    sleep(250 * SECOND).await;

    let starts = worker.starts("alpha");
    assert!(starts.len() >= 2, "the group ran twice: {}", starts.len());
    assert!(
        starts[1].at - origin >= 101 * SECOND,
        "no second start while the first attempt runs"
    );
    let first_polls: Vec<String> = worker
        .frames()
        .into_iter()
        .filter(|frame| frame.op == "periodic.poll" && frame.at < starts[1].at)
        .map(|frame| frame.attempt)
        .collect();
    assert!(
        !first_polls.is_empty()
            && first_polls
                .iter()
                .all(|attempt| *attempt == starts[0].attempt),
        "every poll before the second start is for the first attempt"
    );
    let seqs: Vec<Option<u64>> = starts
        .iter()
        .map(|frame| {
            frame
                .attempt
                .strip_prefix("7:alpha:")
                .and_then(|seq| seq.parse().ok())
        })
        .collect();
    assert!(
        seqs.iter().all(Option::is_some) && seqs.windows(2).all(|pair| pair[0] < pair[1]),
        "attempt ids are <generation>:<group>:<seq> with a rising seq: {seqs:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn native_failure_skips_the_later_natives_of_its_error_scope() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let probe = ProbeNative {
        ok: false,
        ..ProbeNative::new("probe-step", SECOND)
    };
    let later = ProbeNative::new("later-step", SECOND);
    let registry = Arc::new(Registry::new(vec![group(
        "alpha",
        vec![
            python("a1"),
            native_in("probe-step", true, "scope-a"),
            native_in("later-step", true, "scope-a"),
        ],
    )]));
    let _ = registry.bind_native("probe-step", Arc::new(probe.clone()));
    let _ = registry.bind_native("later-step", Arc::new(later.clone()));
    let worker = FakeWorker::scheduling(&[(
        "alpha",
        0,
        &["python", "native:probe-step", "native:later-step"],
    )]);
    worker.script(
        "alpha",
        0,
        SegScript {
            next_delay: 30 * SECOND,
            ..SegScript::default()
        },
    );
    let handle = driver(&registry);
    let origin = Instant::now();
    attach(&handle, GENERATION, &worker);
    sleep(20 * SECOND).await;

    assert_eq!(probe.run_count(), 1, "the native segment ran");
    assert_eq!(
        later.run_count(),
        0,
        "the later native of the failed scope is skipped"
    );
    let result = last_result(&registry, "alpha");
    assert_eq!(
        result.map(|result| (result.ok, result.skipped_rest, result.error)),
        Some((false, false, Some("probe-step failed".to_owned()))),
        "the iteration failed and ran to its end"
    );
    sleep(40 * SECOND).await;
    // The iteration finishes when the native segment, its last segment run, ends; the driver
    // measures that end itself, so the next start is exact at that end + the captured 30 s.
    let native_ended = probe.ended().first().map(|at| *at - origin);
    assert!(native_ended.is_some(), "the native segment ran to its end");
    let second = offsets(&worker.starts("alpha"), origin).get(1).copied();
    assert_eq!(
        second,
        native_ended.map(|ended| ended + 30 * SECOND),
        "the next iteration starts at the native segment's end + the captured delay"
    );
}

#[tokio::test(start_paused = true)]
async fn agent_monitor_reclassify_failure_still_runs_the_monitor_pass() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    // The legacy loop catches a reconciliation failure inside its own callback, so the monitor
    // pass after it still runs that iteration.
    const RECLASSIFY: &str = "reconciliation-pending-reclassify";
    let probe = ProbeNative {
        ok: false,
        ..ProbeNative::new(RECLASSIFY, SECOND)
    };
    let mut monitor = steps::groups()
        .into_iter()
        .find(|spec| spec.group == "agent-monitor")
        .expect("the table has the agent-monitor group");
    monitor.slots.clear();
    monitor.cadence.first_run = Duration::ZERO;
    let registry = Arc::new(Registry::new(vec![monitor]));
    let _ = registry.bind_native(RECLASSIFY, Arc::new(probe.clone()));
    let worker = FakeWorker::scheduling(&[(
        "agent-monitor",
        0,
        &[
            "python",
            "native:reconciliation-pending-reclassify",
            "python",
        ],
    )]);
    worker.script(
        "agent-monitor",
        0,
        SegScript {
            next_delay: 30 * SECOND,
            ..SegScript::default()
        },
    );
    let handle = driver(&registry);
    attach(&handle, GENERATION, &worker);
    sleep(20 * SECOND).await;

    assert_eq!(probe.run_count(), 1, "the reclassify segment ran");
    let starts: Vec<(Option<u32>, Vec<String>)> = worker
        .starts("agent-monitor")
        .into_iter()
        .map(|frame| (frame.segment, frame.skip_scopes))
        .collect();
    assert_eq!(
        starts,
        [
            (Some(0), Vec::new()),
            (Some(2), vec!["reconcile-callback".to_owned()])
        ],
        "the monitor pass starts after the failed reclassify, told to skip the rest of its scope"
    );
    let result = last_result(&registry, "agent-monitor");
    assert_eq!(
        result.map(|result| (result.ok, result.skipped_rest, result.error)),
        Some((
            false,
            false,
            Some("reconciliation-pending-reclassify failed".to_owned())
        )),
        "the iteration reports the failure without skipping the rest"
    );
}

/// The agent monitor's own table, due at once and gated on no recovery slot.
fn agent_monitor() -> GroupSpec {
    let mut monitor = steps::groups()
        .into_iter()
        .find(|spec| spec.group == "agent-monitor")
        .expect("the table has the agent-monitor group");
    monitor.slots.clear();
    monitor.cadence.first_run = Duration::ZERO;
    monitor
}

/// The agent monitor's Python segments as they started: each one's number and skipped scopes.
fn monitor_starts(worker: &FakeWorker) -> Vec<(Option<u32>, Vec<String>)> {
    worker
        .starts("agent-monitor")
        .into_iter()
        .map(|frame| (frame.segment, frame.skip_scopes))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn rotation_sweep_error_reports_ok_and_later_steps_run() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    // Python's callback logs a failed sweep and goes on (runner_lifecycle_reconcile.py:40-50).
    const RECLASSIFY: &str = "reconciliation-pending-reclassify";
    let home = tempfile::tempdir().expect("a temporary home");
    // No machine id and nothing listening: the sweep cannot complete.
    let rotation = runtime_rotation::step(&natives::NativeContext {
        database_url: "postgresql://rotation-test@127.0.0.1:1/rotation_test",
        home: home.path(),
        fence: None,
        family: None,
        native_families: None,
        clock: None,
    })
    .expect("the rotation step builds");
    let reclassify = ProbeNative::new(RECLASSIFY, SECOND);
    let registry = Arc::new(Registry::new(vec![agent_monitor()]));
    assert_eq!(
        registry.bind_native(runtime_rotation::ROTATION_STEP, rotation),
        Ok(()),
        "the table has a native rotation segment"
    );
    let _ = registry.bind_native(RECLASSIFY, Arc::new(reclassify.clone()));
    let worker = FakeWorker::scheduling(&[(
        "agent-monitor",
        0,
        &[
            "native:credential-rotation",
            "native:reconciliation-pending-reclassify",
            "python",
        ],
    )]);
    worker.script(
        "agent-monitor",
        2,
        SegScript {
            next_delay: 30 * SECOND,
            ..SegScript::default()
        },
    );
    let handle = driver(&registry);
    attach(&handle, GENERATION, &worker);
    sleep(20 * SECOND).await;

    assert_eq!(reclassify.run_count(), 1, "the next native step ran");
    assert_eq!(
        monitor_starts(&worker),
        [(Some(2), Vec::new())],
        "the monitor pass starts and skips no scope"
    );
    assert_eq!(
        last_result(&registry, "agent-monitor").map(|result| (result.ok, result.error)),
        Some((true, None)),
        "a failed sweep is not a failed iteration"
    );
}

#[tokio::test(start_paused = true)]
async fn unbound_native_segment_runs_python_step() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    const RECLASSIFY: &str = "reconciliation-pending-reclassify";
    let monitor = agent_monitor();
    assert!(
        monitor
            .native_error_rule(runtime_rotation::ROTATION_STEP)
            .is_some(),
        "the table has a native rotation segment"
    );
    let reclassify = ProbeNative::new(RECLASSIFY, SECOND);
    let registry = Arc::new(Registry::new(vec![monitor]));
    let _ = registry.bind_native(RECLASSIFY, Arc::new(reclassify.clone()));
    // The worker gives only bound natives their own segment (worker/periodic/schedule.py:77).
    let worker = FakeWorker::scheduling(&[(
        "agent-monitor",
        0,
        &[
            "python",
            "native:reconciliation-pending-reclassify",
            "python",
        ],
    )]);
    worker.script(
        "agent-monitor",
        2,
        SegScript {
            next_delay: 30 * SECOND,
            ..SegScript::default()
        },
    );
    let handle = driver(&registry);
    attach(&handle, GENERATION, &worker);
    sleep(20 * SECOND).await;

    let told: BTreeSet<String> = worker
        .frames()
        .into_iter()
        .flat_map(|frame| frame.bound_natives)
        .collect();
    assert_eq!(
        told,
        BTreeSet::from([RECLASSIFY.to_owned()]),
        "the worker is not told of a native rotation, so it keeps the step"
    );
    assert_eq!(
        monitor_starts(&worker),
        [(Some(0), Vec::new()), (Some(2), Vec::new())],
        "the rotation runs in the worker's first segment"
    );
    assert_eq!(reclassify.run_count(), 1, "the bound native still runs");
}

#[tokio::test(start_paused = true)]
async fn tpl_retention_failure_keeps_the_worker_suffix_and_configured_cadence() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    const GROUP: &str = "session-expire";
    const PURGE: &str = "soft-deleted-definition-purge";
    let mut spec = steps::groups()
        .into_iter()
        .find(|spec| spec.group == GROUP)
        .expect("the session expiration group is registered");
    spec.slots.clear();
    let registry = Arc::new(Registry::new(vec![spec]));
    let probe = ProbeNative {
        ok: false,
        ..ProbeNative::new(PURGE, SECOND)
    };
    assert_eq!(registry.bind_native(PURGE, Arc::new(probe.clone())), Ok(()));
    let worker = FakeWorker::scheduling(&[(
        GROUP,
        0,
        &["python", "native:soft-deleted-definition-purge", "python"],
    )]);
    let configured = 37 * SECOND;
    for segment in [0, 2] {
        worker.script(
            GROUP,
            segment,
            SegScript {
                next_delay: configured,
                ..SegScript::default()
            },
        );
    }
    let handle = driver(&registry);
    let origin = Instant::now();
    attach(&handle, GENERATION, &worker);
    sleep(20 * SECOND).await;

    assert_eq!(probe.run_count(), 1);
    let starts = worker.starts(GROUP);
    assert_eq!(
        starts.iter().map(|frame| frame.segment).collect::<Vec<_>>(),
        [Some(0), Some(2)]
    );
    assert!(starts[1].skip_scopes.is_empty());
    let result = last_result(&registry, GROUP).expect("the first iteration finished");
    assert!(!result.ok);
    assert!(!result.skipped_rest);

    sleep(configured).await;
    let starts = offsets(&worker.starts(GROUP), origin);
    assert_eq!(
        probe.run_count(),
        2,
        "the worker's configured delay drives the repeat"
    );
    assert!(starts[2] - starts[0] >= configured);
}

#[tokio::test(start_paused = true)]
async fn iteration_timeout_spans_a_native_segment_and_skips_the_rest() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let probe = ProbeNative::new("slow-step", 60 * SECOND);
    let registry = Arc::new(Registry::new(vec![GroupSpec {
        iteration_timeout: Some(10 * SECOND),
        ..group(
            "alpha",
            vec![python("a1"), native("slow-step", true), python("a3")],
        )
    }]));
    let _ = registry.bind_native("slow-step", Arc::new(probe.clone()));
    let worker = FakeWorker::scheduling(&[("alpha", 0, &["python", "native:slow-step", "python"])]);
    worker.script(
        "alpha",
        0,
        SegScript {
            elapsed: 4 * SECOND,
            ..SegScript::default()
        },
    );
    let handle = driver(&registry);
    let origin = Instant::now();
    attach(&handle, GENERATION, &worker);
    sleep(30 * SECOND).await;

    let starts = worker.starts("alpha");
    let deadlines: Vec<Option<u64>> = starts.iter().map(|frame| frame.deadline_ms).collect();
    assert_eq!(
        deadlines,
        [Some(10_000)],
        "segment 0 carries the whole budget; segment 2 never starts"
    );
    let dropped: Vec<Duration> = probe.dropped().iter().map(|at| *at - origin).collect();
    assert_eq!(
        dropped,
        [10 * SECOND],
        "the native segment is cut at the 10 s iteration deadline, whenever it began"
    );
    let result = last_result(&registry, "alpha");
    assert_eq!(
        result.map(|result| (result.ok, result.timed_out, result.skipped_rest)),
        Some((false, true, true)),
        "the iteration timed out with the rest skipped"
    );
}

#[tokio::test(start_paused = true)]
async fn refused_start_disables_the_group_for_the_generation() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let registry = Arc::new(Registry::new(vec![
        group("alpha", vec![python("a")]),
        group("beta", vec![python("b")]),
    ]));
    let worker = FakeWorker::scheduling(&[("alpha", 0, &["python"]), ("beta", 0, &["python"])]);
    worker.with(|state| {
        state
            .refuse_start
            .insert("alpha".to_owned(), "out_of_order".to_owned())
    });
    for name in ["alpha", "beta"] {
        worker.script(
            name,
            0,
            SegScript {
                next_delay: 10 * SECOND,
                ..SegScript::default()
            },
        );
    }
    let handle = driver(&registry);
    attach(&handle, GENERATION, &worker);
    sleep(60 * SECOND).await;

    assert_eq!(
        worker.starts("alpha").len(),
        1,
        "a refused group is never retried"
    );
    assert!(
        worker.starts("beta").len() >= 5,
        "the other group keeps its cadence"
    );
    let status = registry.statuses().group("alpha").cloned();
    assert_eq!(
        status.map(|status| (status.enabled, status.refused)),
        Some((false, Some("refused:out_of_order".to_owned()))),
        "the group is disabled with the refusal reason"
    );
}

/// The worker's runner returns a refusal as a `refused` result, not as a port error: either
/// reply disables the group with the worker's own reason.
#[tokio::test(start_paused = true)]
async fn a_refused_result_disables_the_group_with_its_reason() {
    for (op, reason) in [
        ("periodic.start", "out_of_order"),
        ("periodic.poll", "stale_segment"),
    ] {
        let registry = Arc::new(Registry::new(vec![group("alpha", vec![python("a")])]));
        let worker = FakeWorker::scheduling(&[("alpha", 0, &["python"])]);
        worker.with(|state| {
            state
                .reply_refusals
                .insert((op, "alpha".to_owned()), reason.to_owned())
        });
        worker.script(
            "alpha",
            0,
            SegScript {
                next_delay: 10 * SECOND,
                ..SegScript::default()
            },
        );
        let handle = driver(&registry);
        attach(&handle, GENERATION, &worker);
        // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
        sleep(60 * SECOND).await;

        assert_eq!(
            worker.starts("alpha").len(),
            1,
            "a group refused at {op} is never retried"
        );
        let status = registry.statuses().group("alpha").cloned();
        assert_eq!(
            status.map(|status| (status.enabled, status.refused)),
            Some((false, Some(format!("refused:{reason}")))),
            "a refused result at {op} disables the group with the worker's reason"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn detach_aborts_a_sealed_admission() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let registry = Arc::new(Registry::new(vec![group("alpha", vec![python("a")])]));
    let worker = FakeWorker::sealed();
    let handle = driver(&registry);
    attach(&handle, GENERATION, &worker);
    sleep(SECOND).await;
    let scheduled = worker
        .frames()
        .iter()
        .filter(|frame| frame.op == "periodic.schedule")
        .count();
    assert_eq!(
        scheduled, 1,
        "admission sent periodic.schedule and waits on it"
    );

    handle.detach(GENERATION);
    sleep(SECOND).await;
    assert!(
        worker.schedule_dropped.load(Ordering::SeqCst),
        "detach aborted the admission task that was waiting"
    );
}

#[tokio::test(start_paused = true)]
async fn detach_drops_the_old_generation_and_its_late_completions() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let registry = Arc::new(Registry::new(vec![group("alpha", vec![python("a")])]));
    // The old generation's segment finishes at once and fails, with a 1 s next delay, but every
    // poll reply takes 30 s, so its finishing poll is still in flight at detach and its
    // `finished` lands after the new generation has started.
    let old = FakeWorker::scheduling(&[("alpha", 0, &["python"])]);
    old.script(
        "alpha",
        0,
        SegScript {
            next_delay: SECOND,
            ok: false,
            ..SegScript::default()
        },
    );
    old.with(|state| state.poll_reply_delay = 30 * SECOND);
    let handle = driver(&registry);
    attach(&handle, GENERATION, &old);
    sleep(10 * SECOND).await;
    assert_eq!(
        old.starts("alpha").len(),
        1,
        "the old generation started alpha"
    );
    let detached_at = Instant::now();
    let in_flight = old
        .frames()
        .iter()
        .filter(|frame| frame.op == "periodic.poll" && frame.at + 30 * SECOND > detached_at)
        .count();
    assert!(
        in_flight >= 1,
        "an old poll, which answers finished, is still in flight at detach"
    );

    handle.detach(GENERATION);
    let new = FakeWorker::scheduling(&[("alpha", 5_000, &["python"])]);
    attach(&handle, GENERATION + 1, &new);
    // The stale `finished` lands about 20 s after detach, after the new first iteration (at
    // 5 s) and before the new second one (at 65 s) could overwrite the result.
    sleep(30 * SECOND).await;
    let result = last_result(&registry, "alpha");
    assert_eq!(
        result.map(|result| (result.ok, result.error)),
        Some((true, None)),
        "the stale failed completion never becomes the group's result"
    );
    sleep(70 * SECOND).await;

    let late = old
        .frames()
        .iter()
        .filter(|frame| frame.at >= detached_at)
        .count();
    assert_eq!(late, 0, "nothing is sent to a detached generation");
    let starts = new.starts("alpha");
    assert!(
        starts
            .iter()
            .all(|frame| frame.attempt.starts_with("8:alpha:")),
        "every new start carries the new generation's attempt ids"
    );
    // Had the stale `finished` advanced the new cursor, alpha would start again about 1 s after
    // it lands instead of 60 s after the new finish.
    assert_eq!(
        offsets(&starts, detached_at),
        [5 * SECOND, 65 * SECOND],
        "the new generation keeps its own first run and cadence"
    );
}

#[tokio::test(start_paused = true)]
async fn command_loop_keeps_native_cadence_while_admission_waits() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let ticker = ProbeNative::new("tick-step", Duration::ZERO);
    let registry = Arc::new(Registry::new(vec![
        native_group("ticker", "tick-step", 10 * SECOND),
        group("alpha", vec![python("a")]),
    ]));
    let _ = registry.bind_native("tick-step", Arc::new(ticker.clone()));
    let worker = FakeWorker::sealed();
    let origin = Instant::now();
    let handle = driver(&registry);
    attach(&handle, GENERATION, &worker);
    sleep(35 * SECOND).await;

    let began: Vec<Duration> = ticker.began().iter().map(|at| *at - origin).collect();
    assert_eq!(
        began,
        [Duration::ZERO, 10 * SECOND, 20 * SECOND, 30 * SECOND],
        "the native group runs at startup and then after each finish"
    );
    assert!(
        worker.starts("alpha").is_empty(),
        "no op group starts while admission waits"
    );
}

/// A step that implements only `run` and reports a 3 s next delay from its first run.
struct VariableCadence(ProbeNative);

impl NativeStep for VariableCadence {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        let next_delay = (self.0.run_count() == 0).then_some(3 * SECOND);
        let run = self.0.run(stop);
        Box::pin(async move {
            NativeOutcome {
                next_delay,
                ..run.await
            }
        })
    }
}

#[tokio::test(start_paused = true)]
async fn native_delay_from_one_iteration_expires_at_the_next_finish() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let ticker = ProbeNative::new("variable-step", SECOND);
    let registry = Arc::new(Registry::new(vec![lease_group(
        "variable",
        "variable-step",
        10 * SECOND,
    )]));
    registry
        .bind_native("variable-step", Arc::new(VariableCadence(ticker.clone())))
        .expect("bind the native step");
    let origin = Instant::now();
    let handle = driver(&registry);
    sleep(17 * SECOND).await;

    let starts: Vec<_> = ticker.began().iter().map(|at| *at - origin).collect();
    assert_eq!(starts, [Duration::ZERO, 4 * SECOND, 15 * SECOND]);
    handle.drain().await;
}

#[tokio::test(start_paused = true)]
async fn recovery_gates_both_native_groups_and_the_lease_retains_their_timers() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    use gobby_core::recovery_step::RecoverySlot;

    let tick = ProbeNative::new("gated-tick", Duration::ZERO);
    let cleanup = ProbeNative::new("gated-cleanup", Duration::ZERO);
    let mut groups = vec![
        lease_group("tick", "gated-tick", 10 * SECOND),
        lease_group("cleanup", "gated-cleanup", 10 * SECOND),
    ];
    for spec in &mut groups {
        spec.slots = vec![RecoverySlot::CronScheduler];
    }
    let registry = Arc::new(Registry::new(groups));
    registry
        .bind_native("gated-tick", Arc::new(tick.clone()))
        .expect("bind tick");
    registry
        .bind_native("gated-cleanup", Arc::new(cleanup.clone()))
        .expect("bind cleanup");
    let handle = driver(&registry);
    let worker = FakeWorker::sealed();
    attach(&handle, GENERATION, &worker);
    sleep(SECOND).await;
    assert_eq!((tick.run_count(), cleanup.run_count()), (0, 0));

    let attach_after_recovery = |generation, held| {
        handle.attach(Attachment {
            generation,
            port: Arc::new(worker.clone()),
            succeeded: BTreeSet::from([RecoverySlot::CronScheduler]),
            owner_proof: None,
            held,
        })
    };
    let held_run = "held cron run".to_owned();
    attach_after_recovery(
        GENERATION + 1,
        BTreeMap::from([(RecoverySlot::CronScheduler, vec![held_run.clone()])]),
    );
    sleep(SECOND).await;
    assert_eq!((tick.run_count(), cleanup.run_count()), (1, 1));

    handle.detach(GENERATION + 1);
    attach_after_recovery(GENERATION + 2, BTreeMap::new());
    sleep(SECOND).await;
    assert_eq!((tick.run_count(), cleanup.run_count()), (1, 1));
    let statuses = registry.statuses();
    for group in ["tick", "cleanup"] {
        let status = statuses.group(group).expect("native group status");
        assert!(status.enabled);
        assert_eq!(status.held, [held_run.as_str()]);
    }
    sleep(9 * SECOND).await;
    assert_eq!((tick.run_count(), cleanup.run_count()), (2, 2));
    handle.drain().await;
}

#[tokio::test(start_paused = true)]
async fn native_binding_is_refused_after_start() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let early = ProbeNative::new("early-step", Duration::ZERO);
    let late = ProbeNative::new("late-step", Duration::ZERO);
    let registry = Arc::new(Registry::new(vec![
        lease_group("first", "early-step", 10 * SECOND),
        lease_group("second", "late-step", 10 * SECOND),
    ]));
    assert_eq!(
        registry.bind_native("early-step", Arc::new(early.clone())),
        Ok(())
    );
    let _handle = driver(&registry);
    let refused = registry.bind_native("late-step", Arc::new(late.clone()));
    assert_eq!(
        refused,
        Err(BindRefused::Started),
        "bindings close at start"
    );
    assert_eq!(
        registry.statuses().refused_bindings,
        ["late-step".to_owned()],
        "the refusal is recorded"
    );
    sleep(30 * SECOND).await;
    assert!(early.run_count() >= 1, "the step bound before start runs");
    assert_eq!(late.run_count(), 0, "the refused step never runs");
}

/// A lease with a native step that never ends and an op group whose segment runs on.
async fn busy_lease() -> (Arc<Registry>, ProbeNative, FakeWorker, DriverHandle) {
    let native = ProbeNative::new("stuck-step", Duration::from_secs(86_400));
    let registry = Arc::new(Registry::new(vec![
        native_group("ticker", "stuck-step", 10 * SECOND),
        group("alpha", vec![python("a")]),
    ]));
    let _ = registry.bind_native("stuck-step", Arc::new(native.clone()));
    let worker = FakeWorker::scheduling(&[("alpha", 0, &["python"])]);
    worker.script(
        "alpha",
        0,
        SegScript {
            elapsed: 1_000 * SECOND,
            ..SegScript::default()
        },
    );
    let handle = driver(&registry);
    attach(&handle, GENERATION, &worker);
    sleep(5 * SECOND).await;
    (registry, native, worker, handle)
}

#[tokio::test(start_paused = true)]
async fn drain_joins_within_its_bound() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let (_registry, native, worker, handle) = busy_lease().await;
    assert_eq!(native.run_count(), 1, "the native step is running");
    assert_eq!(worker.starts("alpha").len(), 1, "the op group is running");

    let began = Instant::now();
    handle.drain().await;
    assert!(
        began.elapsed() <= 35 * SECOND,
        "drain joined in {:?}",
        began.elapsed()
    );
    assert_eq!(
        native.dropped().len(),
        1,
        "the running native step was stopped"
    );
    let sent = worker.frames().len();
    sleep(100 * SECOND).await;
    assert_eq!(worker.frames().len(), sent, "no frame after drain");
    assert_eq!(native.run_count(), 1, "no native run after drain");
}

#[tokio::test(start_paused = true)]
async fn lease_loss_starts_nothing_sends_nothing_and_joins_within_five_seconds() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let (_registry, native, worker, handle) = busy_lease().await;
    assert_eq!(native.run_count(), 1, "the native step is running");
    assert_eq!(worker.starts("alpha").len(), 1, "the op group is running");

    let began = Instant::now();
    handle.lease_lost().await;
    assert!(
        began.elapsed() <= 5 * SECOND,
        "lease loss joined in {:?}",
        began.elapsed()
    );
    assert_eq!(
        native.dropped().len(),
        1,
        "the running native step was aborted"
    );
    let sent = worker.frames().len();
    sleep(100 * SECOND).await;
    assert_eq!(
        worker.frames().len(),
        sent,
        "no periodic frame after lease loss"
    );
    assert_eq!(native.run_count(), 1, "no step starts after lease loss");
}

mod ai_families;
mod drain_by;
mod inbox;
mod native_selection;
mod run_recovery;
mod skip_rest;
mod status;
