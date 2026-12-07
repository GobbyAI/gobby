//! Regression cases for periodic native selection and schedule admission.

use std::io::Write;
use std::path::Path;
use std::sync::OnceLock;

use gobby_core::recovery_step::RecoverySlot;

use super::*;
use crate::cron_runtime::CronRuntime;
use crate::periodic::natives::{NativeContext, NativeEntry};
use crate::periodic::registry::BindRefused;

const CORPUS: &str =
    include_str!("../../../../../tests/contracts/periodic/cases/native_selection.json");
const CRON: [&str; 2] = ["cron-tick", "cron-cleanup"];

fn vector(name: &str) -> &'static Value {
    static RECORDING: OnceLock<Value> = OnceLock::new();
    &RECORDING.get_or_init(|| serde_json::from_str(CORPUS).expect("Python selection corpus"))["vectors"]
        [name]
}

fn recorded_string(value: &'static Value) -> &'static str {
    value.as_str().expect("recorded wire name")
}

fn worker_singleton(name: &str, step: &str) -> GroupSpec {
    let template =
        recorded_string(&vector("disabled_omitted_row")["schedule"]["request"]["bound_natives"][0]);
    let mut row = crate::periodic::steps::groups()
        .into_iter()
        .find(|row| row.group == template)
        .expect("worker singleton from the static step table");
    row.group = name.to_owned();
    row.segments = vec![native(step, false)];
    row
}

fn worker_with_reply(reply: Value) -> FakeWorker {
    let worker = FakeWorker::default();
    worker.with(|state| state.schedule = Some(reply));
    worker
}

// Regression: a sole unbound worker step falls back to Python.
#[tokio::test(start_paused = true)]
async fn sole_unbound_row_stays_python() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let case = vector("empty_bound");
    let reply = &case["schedule"]["reply"];
    let name = recorded_string(&reply["groups"][0]["group"]);
    let step = recorded_string(&case["rows"][name]["partition"][0]["steps"][0]);
    let registry = Arc::new(Registry::new(vec![worker_singleton(name, step)]));
    let worker = worker_with_reply(reply.clone());
    let handle = driver(&registry);
    attach(&handle, GENERATION, &worker);
    sleep(6 * SECOND).await;
    handle.drain().await;

    let starts = worker.starts(name);
    assert_eq!(starts.len(), 1, "an unbound singleton runs once in Python");
    assert_eq!(starts[0].segment, Some(0));
}

// Regression: a sole bound worker step waits for admission.
#[tokio::test(start_paused = true)]
async fn sole_native_row_never_starts_at_lease_entry() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let case = vector("sole_split");
    let step = recorded_string(&case["schedule"]["request"]["bound_natives"][0]);
    let reply = &case["schedule"]["reply"];
    let name = recorded_string(&reply["groups"][0]["group"]);
    let probe = ProbeNative::new(step, Duration::ZERO);
    let registry = Arc::new(Registry::new(vec![worker_singleton(name, step)]));
    registry
        .bind_native(step, Arc::new(probe.clone()))
        .expect("bind singleton fixture");
    let handle = driver(&registry);
    sleep(SECOND).await;
    let before_attach = probe.run_count();

    let worker = worker_with_reply(reply.clone());
    attach(&handle, GENERATION, &worker);
    sleep(6 * SECOND).await;
    handle.drain().await;

    assert_eq!(before_attach, 0, "the worker row must wait for attachment");
    assert_eq!(probe.run_count(), 1, "the admitted native runs once");
    assert!(worker.starts(name).is_empty());
}

// Regression: registry binding splits a Python segment at the registered step.
#[test]
fn static_entry_creates_a_native_split() {
    const STEP: &str = "a2";
    fn construct(_context: &NativeContext<'_>) -> std::io::Result<Arc<dyn NativeStep>> {
        Ok(Arc::new(ProbeNative::new(STEP, Duration::ZERO)))
    }

    let case = vector("mixed_split");
    let name = recorded_string(&case["schedule"]["reply"]["groups"][0]["group"]);
    let entry = NativeEntry::existing(name, STEP, None, false, construct);
    let partitions = case["rows"][name]["partition"]
        .as_array()
        .expect("recorded partition");
    let steps = partitions
        .iter()
        .map(|segment| {
            segment["steps"][0]
                .as_str()
                .expect("recorded step")
                .to_owned()
        })
        .collect();
    let registry = Registry::new(vec![group(
        entry.group,
        vec![SegmentSpec::Python { steps }],
    )]);
    let probe = (entry.construct)(&NativeContext {
        database_url: "",
        home: Path::new("."),
        fence: None,
    })
    .expect("construct probe");

    assert_eq!(
        registry.bind_native(entry.step, probe),
        Ok::<(), BindRefused>(()),
        "a registration can replace a declared Python step"
    );
    assert_eq!(
        registry.groups()[0].segments,
        [python("a1"), native(STEP, false), python("a3")],
        "projection preserves the step ordinal and both Python siblings"
    );
}

// Regression: an omitted worker row cannot run before or after attachment.
#[tokio::test(start_paused = true)]
async fn omitted_row_starts_no_native_step() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let case = vector("disabled_omitted_row");
    let step = recorded_string(&case["schedule"]["request"]["bound_natives"][0]);
    let probe = ProbeNative::new(step, Duration::ZERO);
    let registry = Arc::new(Registry::new(vec![worker_singleton(step, step)]));
    registry
        .bind_native(step, Arc::new(probe.clone()))
        .expect("bind disabled-row fixture");
    let worker = worker_with_reply(case["schedule"]["reply"].clone());
    let handle = driver(&registry);
    attach(&handle, GENERATION, &worker);
    sleep(SECOND).await;
    handle.drain().await;

    assert_eq!(probe.run_count(), 0, "the omitted worker row cannot run");
    assert!(worker.starts(step).is_empty());
    let statuses = registry.statuses();
    assert_eq!(
        statuses
            .group(step)
            .and_then(|status| status.withheld.as_deref()),
        Some("withheld:not_built")
    );
}

#[derive(Clone, Default)]
struct TraceBuffer(Arc<Mutex<Vec<u8>>>);

impl Write for TraceBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

async fn schedule_outcome(reply: Value, bound: &[&'static str]) -> (usize, usize, usize) {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let first = reply["groups"][0]["group"].as_str().expect("first group");
    let other = reply["groups"][1]["group"]
        .as_str()
        .expect("runnable group");
    let last = if bound.contains(&"a3") {
        native("a3", false)
    } else {
        python("a3")
    };
    let registry = Arc::new(Registry::new(vec![
        group(first, vec![python("a1"), native("a2", false), last]),
        group(other, vec![python("b1")]),
    ]));
    let probes: Vec<_> = bound
        .iter()
        .map(|&step| {
            let probe = ProbeNative::new(step, Duration::ZERO);
            registry
                .bind_native(step, Arc::new(probe.clone()))
                .expect("bind disagreement fixture");
            probe
        })
        .collect();

    let trace = TraceBuffer::default();
    let writer = trace.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let worker = worker_with_reply(reply);
    let handle = driver(&registry);
    attach(&handle, GENERATION, &worker);
    sleep(6 * SECOND).await;
    handle.drain().await;

    let started = worker
        .frames()
        .iter()
        .filter(|frame| frame.op == "periodic.start")
        .count();
    let native_starts: usize = probes.iter().map(ProbeNative::run_count).sum();
    let bytes = trace.0.lock().unwrap();
    let diagnostics = String::from_utf8_lossy(&bytes)
        .matches("schedule_reply_disagrees")
        .count();
    (started, native_starts, diagnostics)
}

// Regression: incoherent replies fail closed for every worker row.
#[tokio::test(start_paused = true)]
async fn reply_naming_an_unbound_native_starts_nothing() {
    let outcome = schedule_outcome(vector("mixed_split")["schedule"]["reply"].clone(), &[]).await;
    assert_eq!(
        outcome,
        (0, 0, 1),
        "Python starts, native starts, diagnostics"
    );
}

#[tokio::test(start_paused = true)]
async fn reply_omitting_a_bound_native_starts_nothing() {
    let mut reply = vector("mixed_split")["schedule"]["reply"].clone();
    reply["groups"][0]["segments"] = json!([{"segment": 0, "kind": "python"}]);
    let outcome = schedule_outcome(reply, &["a2"]).await;
    assert_eq!(
        outcome,
        (0, 0, 1),
        "Python starts, native starts, diagnostics"
    );
}

#[tokio::test(start_paused = true)]
async fn reply_splitting_a_cohort_starts_nothing() {
    // Both stages bind, but the worker keeps the second stage in its Python suffix.
    let outcome = schedule_outcome(
        vector("mixed_split")["schedule"]["reply"].clone(),
        &["a2", "a3"],
    )
    .await;
    assert_eq!(
        outcome,
        (0, 0, 1),
        "Python starts, native starts, diagnostics"
    );
}

// Control: malformed replies already fail closed.
#[tokio::test(start_paused = true)]
async fn malformed_schedule_starts_no_worker_row() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let mut reply = vector("mixed_split")["schedule"]["reply"].clone();
    reply["groups"][0]["segments"][0]["segment"] = json!(9);
    let name = recorded_string(&vector("mixed_split")["schedule"]["reply"]["groups"][1]["group"]);
    let registry = Arc::new(Registry::new(vec![group(name, vec![python("b1")])]));
    let worker = worker_with_reply(reply);
    let handle = driver(&registry);
    attach(&handle, GENERATION, &worker);
    sleep(6 * SECOND).await;
    handle.drain().await;

    assert!(
        worker
            .frames()
            .iter()
            .any(|frame| frame.op == "periodic.schedule")
    );
    assert!(
        worker.starts(name).is_empty(),
        "malformed reply admits no group"
    );
}

// Control: lease-native cron timers retain their cadence across worker replacement.
#[tokio::test(start_paused = true)]
async fn lease_native_cron_rows_never_fail_schedule_agreement() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let runnable =
        recorded_string(&vector("empty_bound")["schedule"]["reply"]["groups"][0]["group"]);
    let mut groups = CronRuntime::group_specs(true);
    groups.retain(|group| CRON.contains(&group.group.as_str()));
    for group in &mut groups {
        group.cadence = Cadence {
            first_run: Duration::ZERO,
            next: 10 * SECOND,
        };
    }
    groups.push(group(runnable, vec![python("b1")]));
    let registry = Arc::new(Registry::new(groups));
    let probes = CRON.map(|name| {
        let probe = ProbeNative::new(name, Duration::ZERO);
        registry
            .bind_native(name, Arc::new(probe.clone()))
            .expect("bind lease-native cron fixture");
        probe
    });
    let counts = || probes.each_ref().map(ProbeNative::run_count);
    let handle = driver(&registry);
    let attach_cron = |generation, worker: &FakeWorker| {
        handle.attach(Attachment {
            generation,
            port: Arc::new(worker.clone()),
            succeeded: BTreeSet::from([RecoverySlot::CronScheduler]),
            held: BTreeMap::new(),
        })
    };
    let lost = FakeWorker::sealed();
    attach_cron(GENERATION, &lost);
    sleep(3 * SECOND).await;
    let before_replacement = counts();

    let successor = FakeWorker::scheduling(&[
        (CRON[0], 0, &["python"]),
        (CRON[1], 0, &["python"]),
        (runnable, 0, &["python"]),
    ]);
    attach_cron(GENERATION + 1, &successor);
    sleep(SECOND).await;
    let after_replacement = counts();
    sleep(7 * SECOND).await;
    let after_original_due = counts();
    handle.drain().await;

    assert!(lost.schedule_dropped.load(Ordering::SeqCst));
    assert_eq!(before_replacement, [1, 1]);
    assert_eq!(
        after_replacement,
        [1, 1],
        "replacement must not restart cron"
    );
    assert_eq!(
        after_original_due,
        [2, 2],
        "both original lease timers continue"
    );
    for worker in [&lost, &successor] {
        for name in CRON {
            assert!(worker.starts(name).is_empty(), "{name} remains native");
        }
    }
    assert_eq!(
        successor.starts(runnable).len(),
        1,
        "the successor admits the worker row"
    );
}

struct DelayedSchedule {
    worker: FakeWorker,
    release: Arc<tokio::sync::Notify>,
}

impl WorkerPort for DelayedSchedule {
    fn request(&self, request: PeriodicRequest) -> PortFuture {
        let is_schedule = matches!(request, PeriodicRequest::Schedule { .. });
        let reply = self.worker.request(request);
        let release = Arc::clone(&self.release);
        Box::pin(async move {
            let delivered = reply.await?;
            if is_schedule {
                release.notified().await;
            }
            Ok(delivered)
        })
    }
}

// Control: a delayed reply cannot replace the active worker generation.
#[tokio::test(start_paused = true)]
async fn stale_schedule_cannot_displace_the_active_generation() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let registry = Arc::new(Registry::new(vec![
        group("outgoing", vec![python("first")]),
        group("incoming", vec![python("second")]),
    ]));
    let release = Arc::new(tokio::sync::Notify::new());
    let stale = FakeWorker::scheduling(&[("outgoing", 0, &["python"])]);
    let handle = driver(&registry);
    handle.attach(Attachment {
        generation: GENERATION,
        port: Arc::new(DelayedSchedule {
            worker: stale.clone(),
            release: Arc::clone(&release),
        }),
        succeeded: BTreeSet::new(),
        held: BTreeMap::new(),
    });
    sleep(SECOND).await;

    let fresh = FakeWorker::scheduling(&[("incoming", 0, &["python"])]);
    attach(&handle, GENERATION + 1, &fresh);
    sleep(SECOND).await;
    release.notify_one();
    sleep(SECOND).await;
    let generation = registry.generation();
    handle.drain().await;

    assert!(
        stale
            .frames()
            .iter()
            .any(|frame| frame.op == "periodic.schedule")
    );
    assert!(stale.starts("outgoing").is_empty());
    assert_eq!(fresh.starts("incoming").len(), 1);
    assert_eq!(generation, Some(GENERATION + 1));
}

#[tokio::test(start_paused = true)]
async fn native_delay_anchors_at_finish() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let probe = ProbeNative::new("anchored-step", SECOND);
    let registry = Arc::new(Registry::new(vec![native_group(
        "anchored",
        "anchored-step",
        10 * SECOND,
    )]));
    registry
        .bind_native("anchored-step", Arc::new(VariableCadence(probe.clone())))
        .expect("bind the native step");
    let origin = Instant::now();
    let handle = driver(&registry);
    sleep(17 * SECOND).await;
    handle.drain().await;

    let starts: Vec<_> = probe.began().iter().map(|at| *at - origin).collect();
    assert_eq!(
        starts,
        [Duration::ZERO, 4 * SECOND, 15 * SECOND],
        "the reported delay counts from the first run's finish; the cadence resumes after"
    );
}

#[tokio::test(start_paused = true)]
async fn mixed_native_explicit_delay_keeps_worker_order() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let probe = ProbeNative::new("a2", SECOND);
    let registry = Arc::new(Registry::new(vec![group(
        "alpha",
        vec![python("a1"), native("a2", false)],
    )]));
    registry
        .bind_native("a2", Arc::new(VariableCadence(probe.clone())))
        .expect("bind the native step");
    let worker = FakeWorker::scheduling(&[("alpha", 0, &["python", "native:a2"])]);
    worker.script(
        "alpha",
        0,
        SegScript {
            elapsed: 2 * SECOND,
            next_delay: 7 * SECOND,
            ..SegScript::default()
        },
    );
    let handle = driver(&registry);
    let origin = Instant::now();
    attach(&handle, GENERATION, &worker);
    sleep(30 * SECOND).await;
    handle.drain().await;

    let python_starts = offsets(&worker.starts("alpha"), origin);
    let native_began = probe.began().first().map(|at| *at - origin);
    let native_ended = probe.ended().first().map(|at| *at - origin);
    assert!(
        python_starts
            .first()
            .zip(native_began)
            .is_some_and(|(python, native)| native >= *python + 2 * SECOND),
        "the native segment runs after the worker segment ends: python {python_starts:?}, \
         native {native_began:?}"
    );
    assert_eq!(
        python_starts.get(1).copied(),
        native_ended.map(|ended| ended + 3 * SECOND),
        "the native segment's delay, the last explicit one, sets the next start: python \
         {python_starts:?}, native ended {native_ended:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn fully_native_worker_row_keeps_startup_offset() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let row = &vector("memory_offset")["schedule"]["reply"]["groups"][0];
    let first_run_ms = row["first_run_ms"].as_u64().expect("recorded first due");
    assert_eq!(first_run_ms, 221_000);
    let name = recorded_string(&row["group"]);
    let probe = ProbeNative::new(name, Duration::ZERO);
    let registry = Arc::new(Registry::new(vec![worker_singleton(name, name)]));
    registry.bind_native(name, Arc::new(probe.clone())).unwrap();
    let worker = worker_with_reply(json!({"groups": [{
        "group": name, "first_run_ms": first_run_ms,
        "segments": [{"segment": 0, "kind": "native", "step": name}]
    }]}));
    let handle = driver(&registry);
    let origin = Instant::now();
    attach(&handle, GENERATION, &worker);
    sleep(220 * SECOND).await;
    assert_eq!(probe.run_count(), 0);
    sleep(2 * SECOND).await;
    handle.drain().await;
    assert_eq!(probe.began(), [origin + 221 * SECOND]);
    assert!(worker.starts(name).is_empty());
}

use crate::periodic::registry::AttemptContext;
use gobby_core::family::ConfigEpoch;

fn capture(revision: i64, interval: u64, utc_seconds: i64) -> AttemptContext {
    AttemptContext {
        epoch: ConfigEpoch {
            revision,
            active_values: Arc::new(
                json!({"synthetic_interval": interval})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        },
        utc_anchor: chrono::DateTime::from_timestamp(utc_seconds, 0).unwrap(),
    }
}

fn retry_cadence(epoch: &ConfigEpoch) -> (Duration, Option<Duration>) {
    let interval = epoch.active_values["synthetic_interval"].as_u64().unwrap();
    (Duration::from_secs(interval), Some(300 * SECOND))
}

type CaptureSource = Arc<Mutex<AttemptContext>>;
type Captures = Arc<Mutex<Vec<(Instant, Option<AttemptContext>)>>>;

#[derive(Clone, Default)]
struct CaptureProbe {
    seen: Captures,
    publish_after_first: Option<(CaptureSource, AttemptContext)>,
    outcomes: Vec<NativeOutcome>,
}

impl NativeStep for CaptureProbe {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        self.run_attempt(stop, None, None)
    }

    fn run_attempt(
        &self,
        _stop: NativeStop,
        context: Option<&AttemptContext>,
        _worker: Option<&dyn WorkerPort>,
    ) -> NativeFuture {
        let mut seen = self.seen.lock().unwrap();
        let index = seen.len();
        seen.push((Instant::now(), context.cloned()));
        if index == 0
            && let Some((source, next)) = &self.publish_after_first
        {
            *source.lock().unwrap() = next.clone();
        }
        let outcome = self.outcomes.get(index).cloned().unwrap_or(NativeOutcome {
            ok: true,
            error: None,
            next_delay: None,
        });
        Box::pin(async move { outcome })
    }
}

fn failure(error: &str) -> NativeOutcome {
    NativeOutcome {
        ok: false,
        error: Some(error.to_owned()),
        next_delay: None,
    }
}

#[tokio::test(start_paused = true)]
async fn captured_native_interval_and_retry() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let first = capture(1, 120, 1_700_000_000);
    let second = capture(2, 600, 1_700_000_120);
    let source = Arc::new(Mutex::new(first));
    let probe = CaptureProbe {
        publish_after_first: Some((Arc::clone(&source), second)),
        outcomes: vec![failure("explicit failure"), failure("soft report failure")],
        ..CaptureProbe::default()
    };
    let fixed = CaptureProbe {
        outcomes: vec![failure("fixed-cadence failure")],
        ..CaptureProbe::default()
    };
    let registry = Arc::new(
        Registry::new(vec![
            native_group("dynamic", "dynamic-step", 60 * SECOND),
            native_group("fixed", "fixed-step", 600 * SECOND),
        ])
        .with_attempt_capture(move || source.lock().unwrap().clone())
        .with_captured_cadence("dynamic", retry_cadence),
    );
    registry
        .bind_native("dynamic-step", Arc::new(probe.clone()))
        .unwrap();
    registry
        .bind_native("fixed-step", Arc::new(fixed.clone()))
        .unwrap();
    let origin = Instant::now();
    let handle = driver(&registry);
    sleep(1021 * SECOND).await;
    handle.drain().await;
    let starts = |probe: &CaptureProbe| {
        probe
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|(at, _)| *at - origin)
            .collect::<Vec<_>>()
    };
    assert_eq!(starts(&fixed), [Duration::ZERO, 600 * SECOND]);
    assert_eq!(
        starts(&probe),
        [Duration::ZERO, 120 * SECOND, 420 * SECOND, 1020 * SECOND],
        "retry is capped at the captured interval, then the successful run resumes that interval"
    );
}

#[tokio::test(start_paused = true)]
async fn native_steps_of_one_attempt_share_one_capture() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let first = capture(1, 120, 1_700_000_000);
    let second = capture(2, 600, 1_700_000_120);
    let source = Arc::new(Mutex::new(first.clone()));
    let a = CaptureProbe {
        publish_after_first: Some((Arc::clone(&source), second.clone())),
        ..CaptureProbe::default()
    };
    let b = CaptureProbe::default();
    let registry = Arc::new(
        Registry::new(vec![group(
            "capture",
            vec![native("capture-a", false), native("capture-b", false)],
        )])
        .with_attempt_capture(move || source.lock().unwrap().clone()),
    );
    registry
        .bind_native("capture-a", Arc::new(a.clone()))
        .unwrap();
    registry
        .bind_native("capture-b", Arc::new(b.clone()))
        .unwrap();
    let worker =
        FakeWorker::scheduling(&[("capture", 0, &["native:capture-a", "native:capture-b"])]);
    let handle = driver(&registry);
    attach(&handle, GENERATION, &worker);
    sleep(61 * SECOND).await;
    handle.drain().await;
    let expected = vec![Some(first), Some(second)];
    for probe in [&a, &b] {
        let captures = probe
            .seen
            .lock()
            .unwrap()
            .iter()
            .map(|(_, context)| context.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            captures, expected,
            "all steps of an attempt share the original epoch and UTC anchor"
        );
    }
}
