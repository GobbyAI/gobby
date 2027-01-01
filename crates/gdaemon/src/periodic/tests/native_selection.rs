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

#[test]
fn model_metadata_has_one_native_owner_for_the_complete_daily_worker_row() {
    use crate::periodic::natives::{CohortPolicy, NATIVE_STEPS};

    let group = "model-metadata-refresh";
    let rows = crate::periodic::steps::groups();
    let row = rows.iter().find(|row| row.group == group).unwrap();
    assert_eq!(row.origin, GroupOrigin::WorkerRow);
    assert!(row.hub_only);
    assert_eq!(row.cadence.first_run, Duration::ZERO);
    assert_eq!(row.cadence.next, Duration::from_secs(24 * 60 * 60));
    let [SegmentSpec::Python { steps }] = row.segments.as_slice() else {
        panic!("expected one incumbent Python segment");
    };

    let entries: Vec<_> = NATIVE_STEPS
        .iter()
        .filter(|entry| entry.group == group)
        .collect();
    assert_eq!(
        entries.iter().map(|entry| entry.step).collect::<Vec<_>>(),
        *steps,
        "every step in the metadata refresh must transfer together"
    );
    assert!(entries.iter().all(|entry| {
        entry.family == Some("ai")
            && entry.hub_only
            && matches!(entry.cohort, Some(CohortPolicy::AtomicRow))
            && entry
                .cut
                .as_ref()
                .is_some_and(|cut| cut.id == "CP-WAVE1-CUT")
    }));
}

#[tokio::test(start_paused = true)]
async fn model_metadata_runs_daily_and_skips_completion_after_a_failed_refresh() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let group = "model-metadata-refresh";
    let row = crate::periodic::steps::groups()
        .into_iter()
        .find(|row| row.group == group)
        .unwrap();
    let day = row.cadence.next;
    for ok in [true, false] {
        let registry = Arc::new(Registry::new(vec![row.clone()]));
        let fetch = ProbeNative {
            ok,
            ..ProbeNative::new("fetch-models", SECOND)
        };
        let replace = ProbeNative::new("replace-model-metadata", SECOND);
        let audit = ProbeNative::new("coverage-audit", SECOND);
        assert!(registry.bind_cohort(
            group,
            vec![
                (fetch.step, Arc::new(fetch.clone())),
                (replace.step, Arc::new(replace.clone())),
                (audit.step, Arc::new(audit.clone())),
            ],
        ));
        let worker = FakeWorker::scheduling(&[(
            group,
            0,
            &[
                "native:fetch-models",
                "native:replace-model-metadata",
                "native:coverage-audit",
            ],
        )]);
        let handle = driver(&registry);
        let admitted_at = Instant::now();
        attach(&handle, GENERATION, &worker);
        sleep(4 * SECOND).await;

        assert_eq!(fetch.began(), [admitted_at]);
        assert_eq!(replace.run_count(), usize::from(ok));
        assert_eq!(audit.run_count(), usize::from(ok));
        let first_finished = if ok {
            audit.ended()[0]
        } else {
            fetch.ended()[0]
        };
        sleep(day).await;
        handle.drain().await;

        assert_eq!(fetch.began(), [admitted_at, first_finished + day]);
        assert!(
            worker.starts(group).is_empty(),
            "Python ran none of the owned slots"
        );
    }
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
        family: None,
        native_families: None,
        clock: None,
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

const PROOF_CONTROL: &str = "unmapped-control";
const CRON_PROOF_SLOT: crate::lifecycle::ownership::OwnerKey =
    crate::lifecycle::ownership::OwnerKey::Recovery(RecoverySlot::CronScheduler);

fn cron_proof_registry(cadence: Duration) -> Arc<Registry> {
    use gobby_core::bootstrap::RouteBackend;
    use gobby_core::family::FamilyContext;
    use gobby_core::family::lifecycle::ActivationEntry;
    use gobby_core::route_family::RouteFamily;

    use crate::lifecycle::ownership::{OwnerKey, OwnerRow, OwnerSnapshot};

    struct ProbeFamily;
    impl RouteFamily<()> for ProbeFamily {
        fn name(&self) -> &'static str {
            "periodic-proof-probe"
        }
        fn prefixes(&self) -> &'static [&'static str] {
            &[]
        }
        fn router(&self) -> axum::Router<()> {
            axum::Router::new()
        }
    }

    let mut groups = CronRuntime::group_specs(true);
    groups.retain(|group| CRON.contains(&group.group.as_str()));
    for group in &mut groups {
        group.cadence = Cadence {
            first_run: Duration::ZERO,
            next: cadence,
        };
    }
    groups.push(group(PROOF_CONTROL, vec![python("control-step")]));
    let registry = Arc::new(Registry::new(groups));
    registry.install_owners(Arc::new(
        OwnerSnapshot::resolve(
            &[OwnerRow {
                keys: &[
                    OwnerKey::PeriodicStep("check-due-jobs"),
                    OwnerKey::PeriodicStep("run-history-cleanup"),
                    CRON_PROOF_SLOT,
                ],
                family: "periodic-proof-probe",
                cut: |_| true,
            }],
            &[ActivationEntry {
                family: &ProbeFamily,
                backend: RouteBackend::Native,
            }],
            &FamilyContext::unconfigured(),
        )
        .unwrap(),
    ));
    registry
}

fn cron_proof_fixture(cadence: Duration) -> (Arc<Registry>, [ProbeNative; 2]) {
    let registry = cron_proof_registry(cadence);
    let probes = CRON.map(|step| {
        let probe = ProbeNative::new(step, Duration::ZERO);
        registry.bind_native(step, Arc::new(probe.clone())).unwrap();
        probe
    });
    (registry, probes)
}

fn cron_proof_worker() -> FakeWorker {
    FakeWorker::scheduling(&[
        (PROOF_CONTROL, 0, &["python"]),
        (CRON[0], 0, &["native:check-due-jobs"]),
        (CRON[1], 0, &["native:run-history-cleanup"]),
    ])
}

fn attach_cron_proof(
    handle: &DriverHandle,
    generation: u64,
    port: impl WorkerPort + 'static,
    proof_generation: Option<u64>,
) {
    handle.attach(Attachment {
        generation,
        port: Arc::new(port),
        succeeded: BTreeSet::from([RecoverySlot::CronScheduler]),
        held: BTreeMap::new(),
        owner_proof: proof_generation.map(|generation| crate::lifecycle::ownership::OwnerProof {
            generation,
            keys: [CRON_PROOF_SLOT].into_iter().collect(),
        }),
    });
}

#[tokio::test(start_paused = true)]
async fn stale_cron_proof_withholds_the_mapped_periodic_owner() {
    let (registry, probes) = cron_proof_fixture(3600 * SECOND);
    let handle = driver(&registry);
    let mut counts = Vec::new();
    let mut python_starts = Vec::new();
    for (generation, proof_generation) in [
        (GENERATION, GENERATION - 1),
        (GENERATION + 1, GENERATION + 1),
    ] {
        let worker = cron_proof_worker();
        attach_cron_proof(&handle, generation, worker.clone(), Some(proof_generation));
        sleep(SECOND).await;
        counts.push(probes.each_ref().map(ProbeNative::run_count));
        python_starts.push([
            worker.starts(PROOF_CONTROL).len(),
            worker.starts(CRON[0]).len(),
            worker.starts(CRON[1]).len(),
        ]);
    }
    handle.drain().await;

    assert_eq!(python_starts, [[1, 0, 0], [1, 0, 0]]);
    assert_eq!(
        counts,
        [[0, 0], [1, 1]],
        "the stale attachment must withhold both mapped owners while the untransferred row runs"
    );
}

#[tokio::test(start_paused = true)]
async fn lost_reply_withholds_native_owner() {
    struct LostSchedule;
    impl WorkerPort for LostSchedule {
        fn request(&self, request: PeriodicRequest) -> PortFuture {
            assert!(matches!(request, PeriodicRequest::Schedule { .. }));
            Box::pin(async { Err(PortError::Unknown) })
        }
    }

    let (registry, probes) = cron_proof_fixture(10 * SECOND);
    let counts = || probes.each_ref().map(ProbeNative::run_count);
    let handle = driver(&registry);
    let first = cron_proof_worker();
    attach_cron_proof(&handle, GENERATION, first.clone(), Some(GENERATION));
    sleep(SECOND).await;
    let before = counts();
    attach_cron_proof(&handle, GENERATION + 1, LostSchedule, Some(GENERATION + 1));
    sleep(12 * SECOND).await;
    let after_lost_reply = counts();
    let replacement = cron_proof_worker();
    attach_cron_proof(
        &handle,
        GENERATION + 2,
        replacement.clone(),
        Some(GENERATION + 2),
    );
    sleep(SECOND).await;
    let after_proof = counts();
    handle.drain().await;

    for worker in [&first, &replacement] {
        assert_eq!(worker.starts(PROOF_CONTROL).len(), 1);
        assert!(CRON.iter().all(|group| worker.starts(group).is_empty()));
    }
    assert_eq!(
        [before, after_lost_reply, after_proof],
        [[1, 1], [1, 1], [2, 2]]
    );
}

#[tokio::test(start_paused = true)]
async fn lease_takeover_rejects_prior_proof_with_same_generation() {
    let mut observed = Vec::new();
    for proof in [Some(GENERATION), None, Some(GENERATION)] {
        let (registry, probes) = cron_proof_fixture(3600 * SECOND);
        let handle = driver(&registry);
        let worker = cron_proof_worker();
        attach_cron_proof(&handle, GENERATION, worker.clone(), proof);
        sleep(SECOND).await;
        handle.lease_lost().await;
        assert_eq!(worker.starts(PROOF_CONTROL).len(), 1);
        assert!(CRON.iter().all(|group| worker.starts(group).is_empty()));
        observed.push(probes.each_ref().map(ProbeNative::run_count));
    }
    assert_eq!(observed, [[1, 1], [0, 0], [1, 1]]);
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
            owner_proof: None,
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
        owner_proof: None,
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
    let registry = Arc::new(Registry::new(vec![lease_group(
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

fn capture(revision: i64, interval: u64, utc_seconds: u64) -> AttemptContext {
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
        utc_anchor: std::time::UNIX_EPOCH + Duration::from_secs(utc_seconds),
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
        self.run_attempt(stop, None)
    }

    fn run_attempt(&self, _stop: NativeStop, context: Option<&AttemptContext>) -> NativeFuture {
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
            count: None,
        });
        Box::pin(async move { outcome })
    }
}

fn failure(error: &str) -> NativeOutcome {
    NativeOutcome {
        ok: false,
        error: Some(error.to_owned()),
        next_delay: None,
        count: None,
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
            lease_group("dynamic", "dynamic-step", 60 * SECOND),
            lease_group("fixed", "fixed-step", 600 * SECOND),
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

fn configured(key: &str, interval: u64) -> AttemptContext {
    let mut context = capture(1, interval, 1_700_000_000);
    context.epoch.active_values =
        Arc::new([(key.to_owned(), json!(interval))].into_iter().collect());
    context
}

#[tokio::test(start_paused = true)]
async fn a_native_group_beside_a_worker_waits_its_configured_interval() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let probe = CaptureProbe::default();
    let worker = FakeWorker::scheduling(&[("session-kg", 0, &["native:queue-step"])]);
    let mut spec = group("session-kg", vec![native("queue-step", false)]);
    spec.cadence.next = 1_800 * SECOND;
    let registry = Arc::new(
        Registry::new(vec![spec])
            .with_attempt_capture(|| configured("knowledge_graph_queue.interval_minutes", 1)),
    );
    registry
        .bind_native("queue-step", Arc::new(probe.clone()))
        .unwrap();
    let origin = Instant::now();
    let handle = driver(&registry);
    attach(&handle, GENERATION, &worker);
    sleep(121 * SECOND).await;
    handle.drain().await;
    let starts = probe
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|(at, _)| *at - origin)
        .collect::<Vec<_>>();
    assert_eq!(starts, [Duration::ZERO, 60 * SECOND, 120 * SECOND]);
}

#[tokio::test(start_paused = true)]
async fn a_mixed_group_keeps_the_delay_its_worker_reports() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let worker =
        FakeWorker::scheduling(&[("system-automation", 0, &["python", "native:sweep-step"])]);
    worker.script(
        "system-automation",
        0,
        SegScript {
            next_delay: 40 * SECOND,
            ..SegScript::default()
        },
    );
    let registry = Arc::new(
        Registry::new(vec![group(
            "system-automation",
            vec![python("maintenance"), native("sweep-step", false)],
        )])
        .with_attempt_capture(|| configured("system_loops.automation.interval_seconds", 10)),
    );
    registry
        .bind_native("sweep-step", Arc::new(CaptureProbe::default()))
        .unwrap();
    let origin = Instant::now();
    let handle = driver(&registry);
    attach(&handle, GENERATION, &worker);
    sleep(81 * SECOND).await;
    handle.drain().await;
    // The first poll, after 100 ms, sees the Python segment's finish; the delay counts from there.
    assert_eq!(
        offsets(&worker.starts("system-automation"), origin),
        [Duration::ZERO, 40_100 * MS, 80_200 * MS]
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

#[derive(Clone, Debug, PartialEq, Eq)]
enum GenerationEvent {
    Started(Option<u64>),
    Stopped(Option<u64>),
    Finished(Option<u64>),
}

type GenerationTrace = Arc<Mutex<Vec<(Instant, GenerationEvent)>>>;

#[derive(Clone)]
struct GenerationProbe {
    registry: std::sync::Weak<Registry>,
    trace: GenerationTrace,
    first_duration: Duration,
    stop_delay: Option<Duration>,
}

impl GenerationProbe {
    fn new(registry: &Arc<Registry>, first_duration: Duration) -> Self {
        Self {
            registry: Arc::downgrade(registry),
            trace: Arc::default(),
            first_duration,
            stop_delay: None,
        }
    }

    fn events(&self) -> Vec<GenerationEvent> {
        self.trace
            .lock()
            .unwrap()
            .iter()
            .map(|(_, event)| event.clone())
            .collect()
    }
}

impl NativeStep for GenerationProbe {
    fn run(&self, mut stop: NativeStop) -> NativeFuture {
        let probe = self.clone();
        Box::pin(async move {
            let generation = probe
                .registry
                .upgrade()
                .and_then(|registry| registry.generation());
            let first = {
                let mut trace = probe.trace.lock().unwrap();
                let first = trace.is_empty();
                trace.push((Instant::now(), GenerationEvent::Started(generation)));
                first
            };
            if first {
                tokio::select! {
                    _ = stop.stopped() => {
                        probe.trace.lock().unwrap().push((Instant::now(), GenerationEvent::Stopped(generation)));
                        if let Some(delay) = probe.stop_delay {
                            sleep(delay).await;
                        }
                    }
                    _ = sleep(probe.first_duration) => {}
                }
            } else {
                sleep(2 * SECOND).await;
            }
            probe
                .trace
                .lock()
                .unwrap()
                .push((Instant::now(), GenerationEvent::Finished(generation)));
            NativeOutcome {
                ok: !first,
                error: first.then(|| "outgoing synthetic result".to_owned()),
                next_delay: None,
                count: None,
            }
        })
    }
}

fn attach_with_slots(
    handle: &DriverHandle,
    generation: u64,
    worker: &FakeWorker,
    slots: &[RecoverySlot],
) {
    handle.attach(Attachment {
        generation,
        port: Arc::new(worker.clone()),
        succeeded: slots.iter().copied().collect(),
        owner_proof: None,
        held: BTreeMap::new(),
    });
}

fn ready_spec() -> GroupSpec {
    native_group("ready-generation", "ready-step", 60 * SECOND)
}

fn ready_constructor(_context: &NativeContext<'_>) -> std::io::Result<Arc<dyn NativeStep>> {
    Ok(Arc::new(ProbeNative::new("ready-step", Duration::ZERO)))
}

#[tokio::test(start_paused = true)]
async fn native_group_requires_matching_slots_and_ready() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let entry = NativeEntry::generation(
        "ready-generation",
        "ready-step",
        None,
        false,
        ready_spec,
        ready_constructor,
    )
    .ready(|generation| generation > GENERATION);
    // CONTROL: the fixture supplies a false receipt followed by true receipts.
    let ready = entry.ready.expect("fixture readiness predicate");
    assert_eq!((ready(GENERATION), ready(GENERATION + 1)), (false, true));
    let mut lease_row = native_group("lease-timer", "lease-timer-step", 10 * SECOND);
    lease_row.origin = GroupOrigin::LeaseNative;
    lease_row.slots = vec![RecoverySlot::CronScheduler];
    let registry = Arc::new(
        Registry::new(vec![(entry.spec.unwrap())(), lease_row]).with_ready(entry.group, ready),
    );
    let probe = GenerationProbe::new(&registry, 6 * SECOND);
    let lease = ProbeNative::new("lease-timer-step", Duration::ZERO);
    registry
        .bind_native(entry.step, Arc::new(probe.clone()))
        .unwrap();
    registry
        .bind_native("lease-timer-step", Arc::new(lease.clone()))
        .unwrap();
    let worker = FakeWorker::scheduling(&[]);
    let handle = driver(&registry);
    sleep(SECOND).await;
    let pre_attach = probe.events();
    let withheld_slot = registry
        .statuses()
        .group("lease-timer")
        .unwrap()
        .withheld
        .clone();
    let slots = [RecoverySlot::CronScheduler];
    attach_with_slots(&handle, GENERATION, &worker, &slots);
    sleep(SECOND).await;
    let unready = (
        probe.events(),
        registry
            .statuses()
            .group(entry.group)
            .unwrap()
            .withheld
            .clone(),
    );
    let lease_first = lease.run_count();
    attach_with_slots(&handle, GENERATION + 1, &worker, &slots);
    sleep(SECOND).await;
    let outgoing = probe.events();
    attach_with_slots(&handle, GENERATION + 2, &worker, &slots);
    sleep(SECOND).await;
    let replacement_pending = last_result(&registry, entry.group);
    let lease_after_replace = lease.run_count();
    sleep(8 * SECOND).await;
    let replacement = (
        registry.generation(),
        last_result(&registry, entry.group).map(|result| result.ok),
        probe.events(),
    );
    let lease_after_due = lease.run_count();
    handle.drain().await;

    // CONTROL: a missing recovery slot withholds the lease-native fixture.
    assert_eq!(withheld_slot.as_deref(), Some("withheld:CronScheduler"));
    // CONTROL: the lease-native timer survives generation replacement without resetting.
    assert_eq!(
        (lease_first, lease_after_replace, lease_after_due),
        (1, 1, 2)
    );
    // CONTROL: a node uses its own slot and never starts the hub-only row.
    node_role_controls().await;
    // RED: no pre-attach run; no false-ready run and a fixed reason; an admitted successor
    // starts once after the old attempt ends, owns the new status, and never records old failure.
    assert_eq!(
        (
            pre_attach,
            unready,
            outgoing,
            replacement_pending,
            replacement
        ),
        (
            vec![],
            (vec![], Some("withheld:not_ready".to_owned())),
            vec![GenerationEvent::Started(Some(GENERATION + 1))],
            None,
            (
                Some(GENERATION + 2),
                Some(true),
                vec![
                    GenerationEvent::Started(Some(GENERATION + 1)),
                    GenerationEvent::Stopped(Some(GENERATION + 1)),
                    GenerationEvent::Finished(Some(GENERATION + 1)),
                    GenerationEvent::Started(Some(GENERATION + 2)),
                    GenerationEvent::Finished(Some(GENERATION + 2)),
                ],
            ),
        ),
        "RED i: preattach; ii: readiness; iii: generation replacement and result ownership"
    );
}

async fn node_role_controls() {
    // test-quality: allow SLEEP_IN_TEST -- caller uses a start_paused clock
    let mut node_row = native_group("node-row", "node-step", 60 * SECOND);
    node_row.slots = vec![RecoverySlot::CronScheduler];
    node_row.node_slots = Some(vec![RecoverySlot::NodeMachineLocalLifecycle]);
    let mut hub_row = native_group("hub-row", "hub-step", 60 * SECOND);
    hub_row.hub_only = true;
    let registry = Arc::new(Registry::new(vec![node_row, hub_row]));
    let node = ProbeNative::new("node-step", Duration::ZERO);
    let hub = ProbeNative::new("hub-step", Duration::ZERO);
    registry
        .bind_native("node-step", Arc::new(node.clone()))
        .unwrap();
    registry
        .bind_native("hub-step", Arc::new(hub.clone()))
        .unwrap();
    let handle = start(
        RunnerMode::Rust,
        Arc::clone(&registry),
        AdmissionDeps { hub: false },
    )
    .unwrap();
    let worker = FakeWorker::scheduling(&[]);
    attach_with_slots(&handle, GENERATION, &worker, &[RecoverySlot::CronScheduler]);
    sleep(SECOND).await;
    let withheld = registry
        .statuses()
        .group("node-row")
        .unwrap()
        .withheld
        .clone();
    let wrong_slots = node.run_count();
    attach_with_slots(
        &handle,
        GENERATION + 1,
        &worker,
        &[RecoverySlot::NodeMachineLocalLifecycle],
    );
    sleep(SECOND).await;
    handle.drain().await;
    // CONTROL: a hub receipt does not satisfy the node slot.
    assert_eq!(
        (wrong_slots, withheld.as_deref()),
        (0, Some("withheld:NodeMachineLocalLifecycle"))
    );
    // CONTROL: matching node slot permits one run, but a hub-only row stays skipped.
    assert_eq!((node.run_count(), hub.run_count()), (1, 0));
}

#[tokio::test(start_paused = true)]
async fn native_generation_drain_joins() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let mut row = native_group("generation-drain", "generation-drain-step", 60 * SECOND);
    row.slots = vec![RecoverySlot::CronScheduler];
    let registry = Arc::new(Registry::new(vec![row]));
    let probe = GenerationProbe::new(&registry, 30 * SECOND);
    registry
        .bind_native("generation-drain-step", Arc::new(probe.clone()))
        .unwrap();
    let worker = FakeWorker::scheduling(&[]);
    let handle = driver(&registry);
    let slots = [RecoverySlot::CronScheduler];
    attach_with_slots(&handle, GENERATION, &worker, &slots);
    sleep(SECOND).await;
    let before_detach = probe.events();
    let detached_at = Instant::now();
    handle.detach(GENERATION);
    attach_with_slots(&handle, GENERATION + 1, &worker, &slots);
    sleep(6 * SECOND).await;
    let after = probe.trace.lock().unwrap().clone();
    let elapsed = after.iter().find_map(|(at, event)| {
        matches!(event, GenerationEvent::Finished(Some(GENERATION))).then(|| *at - detached_at)
    });
    let events = after
        .into_iter()
        .map(|(_, event)| event)
        .collect::<Vec<_>>();
    let successor_result = last_result(&registry, "generation-drain").map(|result| result.ok);
    let drain_at = Instant::now();
    handle.lease_lost().await;
    // CONTROL: full lease loss remains bounded.
    assert!(drain_at.elapsed() <= crate::periodic::driver::LEASE_LOSS_BOUND);
    // RED: detach signals and joins the old attempt within the bound before a successor starts.
    assert_eq!(
        (
            before_detach,
            events,
            elapsed.is_some_and(|elapsed| elapsed <= crate::periodic::driver::NATIVE_STOP_BOUND),
            successor_result
        ),
        (
            vec![GenerationEvent::Started(Some(GENERATION))],
            vec![
                GenerationEvent::Started(Some(GENERATION)),
                GenerationEvent::Stopped(Some(GENERATION)),
                GenerationEvent::Finished(Some(GENERATION)),
                GenerationEvent::Started(Some(GENERATION + 1)),
                GenerationEvent::Finished(Some(GENERATION + 1)),
            ],
            true,
            Some(true),
        ),
        "detach joins generation-native work in order within its stop bound"
    );
}

/// A pair constructed as one cohort, with a receipt that is ready only for the middle
/// generation. The independent native and remaining Python step, when present, do not
/// belong to that cohort.
fn ready_worker_cohort(mixed: bool) -> (Arc<Registry>, [ProbeNative; 2], ProbeNative) {
    let pair = [
        ProbeNative::new("cohort-a", Duration::ZERO),
        ProbeNative::new("cohort-b", Duration::ZERO),
    ];
    let sibling = ProbeNative::new("independent", Duration::ZERO);
    let mut steps = vec!["cohort-a".to_owned(), "cohort-b".to_owned()];
    if mixed {
        steps.extend(["python-sibling".to_owned(), "independent".to_owned()]);
    }
    let registry = Arc::new(Registry::new(vec![group(
        "cohort-row",
        vec![SegmentSpec::Python { steps }],
    )]));
    assert!(registry.bind_cohort(
        "cohort-row",
        vec![
            ("cohort-a", Arc::new(pair[0].clone())),
            ("cohort-b", Arc::new(pair[1].clone())),
        ],
    ));
    registry.set_ready("cohort-row", |generation| generation == GENERATION + 1);
    if mixed {
        registry
            .bind_native("independent", Arc::new(sibling.clone()))
            .expect("bind independent sibling");
    }
    (registry, pair, sibling)
}

fn advertised(worker: &FakeWorker) -> Vec<String> {
    worker
        .frames()
        .into_iter()
        .find(|frame| frame.op == "periodic.schedule")
        .expect("generation requested its schedule")
        .bound_natives
}

#[tokio::test(start_paused = true)]
async fn unready_mixed_worker_cohort_keeps_python_slots_and_rechecks_each_generation() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let (registry, pair, sibling) = ready_worker_cohort(true);
    assert_eq!(
        registry.bound_natives(),
        ["cohort-a", "cohort-b", "independent"]
    );
    let handle = driver(&registry);
    let mut observed = Vec::new();
    for (generation, kinds) in [
        (GENERATION, &["python", "native:independent"][..]),
        (
            GENERATION + 1,
            &[
                "native:cohort-a",
                "native:cohort-b",
                "python",
                "native:independent",
            ][..],
        ),
        (GENERATION + 2, &["python", "native:independent"][..]),
    ] {
        let worker = FakeWorker::scheduling(&[("cohort-row", 0, kinds)]);
        attach(&handle, generation, &worker);
        sleep(SECOND).await;
        observed.push((
            advertised(&worker),
            worker
                .starts("cohort-row")
                .iter()
                .map(|frame| frame.segment)
                .collect::<Vec<_>>(),
            [
                pair[0].run_count(),
                pair[1].run_count(),
                sibling.run_count(),
            ],
            registry.statuses().group("cohort-row").unwrap().enabled,
        ));
    }
    handle.drain().await;
    // The worker agrees with the generation's advertised partition: the two cohort members
    // return to the Python run when unready, while the independent native runs every time.
    assert_eq!(
        observed,
        [
            (
                vec!["independent".to_owned()],
                vec![Some(0)],
                [0, 0, 1],
                true
            ),
            (
                vec![
                    "cohort-a".to_owned(),
                    "cohort-b".to_owned(),
                    "independent".to_owned()
                ],
                vec![Some(2)],
                [1, 1, 2],
                true,
            ),
            (
                vec!["independent".to_owned()],
                vec![Some(0)],
                [1, 1, 3],
                true
            ),
        ],
    );
}

#[tokio::test(start_paused = true)]
async fn unready_all_native_worker_cohort_stays_python_then_is_admitted() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    let (registry, pair, _) = ready_worker_cohort(false);
    assert_eq!(registry.bound_natives(), ["cohort-a", "cohort-b"]);
    let handle = driver(&registry);
    let unready = FakeWorker::scheduling(&[("cohort-row", 0, &["python"])]);
    attach(&handle, GENERATION, &unready);
    sleep(SECOND).await;
    let status = registry.statuses();
    let row = status.group("cohort-row").unwrap();
    let python = (
        advertised(&unready),
        unready.starts("cohort-row").len(),
        [pair[0].run_count(), pair[1].run_count()],
        row.enabled,
        row.withheld.clone(),
    );
    let ready =
        FakeWorker::scheduling(&[("cohort-row", 0, &["native:cohort-a", "native:cohort-b"])]);
    attach(&handle, GENERATION + 1, &ready);
    sleep(SECOND).await;
    let status = registry.statuses();
    let row = status.group("cohort-row").unwrap();
    let admitted = (
        advertised(&ready),
        ready.starts("cohort-row").len(),
        [pair[0].run_count(), pair[1].run_count()],
        row.enabled,
        row.withheld.clone(),
    );
    handle.drain().await;
    assert_eq!(
        (python, admitted),
        (
            (vec![], 1, [0, 0], true, None),
            (
                vec!["cohort-a".to_owned(), "cohort-b".to_owned()],
                0,
                [1, 1],
                true,
                None
            ),
        ),
    );
}

#[tokio::test(start_paused = true)]
async fn registration_survives_relocation_without_restarting_the_job() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    const ROW: &str = "relocation-row";
    const STEP: &str = "relocation-step";
    const CUT: &str = "relocation-cut";
    static PROBES: OnceLock<[ProbeNative; 2]> = OnceLock::new();

    fn probes() -> &'static [ProbeNative; 2] {
        PROBES.get_or_init(|| {
            [
                ProbeNative::new("opaque-old-service", SECOND),
                ProbeNative::new("opaque-new-service", SECOND),
            ]
        })
    }
    fn old(context: &NativeContext<'_>) -> std::io::Result<Arc<dyn NativeStep>> {
        assert_eq!(context.home, Path::new("/opaque-old-service"));
        Ok(Arc::new(probes()[0].clone()))
    }
    fn relocated(context: &NativeContext<'_>) -> std::io::Result<Arc<dyn NativeStep>> {
        assert_eq!(context.home, Path::new("/opaque-new-service"));
        Ok(Arc::new(probes()[1].clone()))
    }
    fn active(id: &str, context: &NativeContext<'_>) -> bool {
        id == CUT
            && (context.home == Path::new("/opaque-old-service")
                || context.home == Path::new("/opaque-new-service"))
    }

    let constructors: [crate::periodic::natives::Construct; 2] = [old, relocated];
    let mut observations = Vec::new();
    for (index, (construct, locator)) in constructors
        .into_iter()
        .zip(["/opaque-old-service", "/opaque-new-service"])
        .enumerate()
    {
        let entry = NativeEntry::existing(ROW, STEP, None, false, construct).cut(CUT, active);
        let context = NativeContext {
            database_url: "",
            home: Path::new(locator),
            fence: None,
            family: None,
            native_families: None,
            clock: None,
        };
        let cut = entry.cut.as_ref().expect("the fixture declares its cut");
        assert_eq!((entry.group, entry.step, cut.id), (ROW, STEP, CUT));
        assert!((cut.active)(cut.id, &context));
        let registry = Arc::new(Registry::new(vec![group(
            ROW,
            vec![python("before"), python(STEP), python("after")],
        )]));
        let step = (entry.construct)(&context).expect("construct at opaque locator");
        registry
            .bind_native(entry.step, step)
            .expect("bind the stable key");
        let worker = FakeWorker::scheduling(&[(
            ROW,
            5_000,
            &["python", "native:relocation-step", "python"],
        )]);
        let handle = driver(&registry);
        let origin = Instant::now();
        attach(&handle, GENERATION + index as u64, &worker);
        sleep(70 * SECOND).await;
        // The predecessor is fully drained before its successor can be constructed and bound.
        handle.drain().await;
        let starts = worker.starts(ROW);
        let probe = &probes()[index];
        let began = probe
            .began()
            .into_iter()
            .map(|at| at - origin)
            .collect::<Vec<_>>();
        let ended = probe
            .ended()
            .into_iter()
            .map(|at| at - origin)
            .collect::<Vec<_>>();
        assert_eq!(advertised(&worker), [STEP]);
        assert_eq!(registry.bound_natives(), [STEP]);
        assert_eq!(probe.run_count(), 2);
        assert_eq!(starts.len(), 4);
        assert_eq!(starts[0].at - origin, 5 * SECOND);
        for (iteration, pair) in starts.as_chunks::<2>().0.iter().enumerate() {
            assert_eq!([pair[0].segment, pair[1].segment], [Some(0), Some(2)]);
            assert!(pair[0].at - origin <= began[iteration]);
            assert_eq!(ended[iteration] - began[iteration], SECOND);
            assert!(ended[iteration] <= pair[1].at - origin);
        }
        observations.push((
            starts
                .iter()
                .map(|frame| (frame.segment, frame.at - origin))
                .collect::<Vec<_>>(),
            began,
            ended,
        ));
    }
    // CONTROL: stable identity and exact timing/order survive construction at a different
    // opaque locator, without any additional pass from the drained predecessor.
    assert_eq!(observations[0], observations[1]);
    assert_eq!([probes()[0].run_count(), probes()[1].run_count()], [2, 2]);
    assert!(probes()[0].ended().last().unwrap() < probes()[1].began().first().unwrap());
}

#[tokio::test(start_paused = true)]
async fn timed_results_are_per_native_step() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    use crate::periodic::registry::{StepOutcome, StepResult};

    let row = GroupSpec {
        iteration_timeout: Some(10 * SECOND),
        cadence: Cadence {
            first_run: Duration::ZERO,
            next: 20 * SECOND,
        },
        ..group(
            "alpha",
            vec![
                native_in("gate", true, "shared"),
                native_in("work", false, "shared"),
                native_in("slow", false, "independent"),
            ],
        )
    };
    let registry = Arc::new(Registry::new(vec![row]));
    let gate = CaptureProbe {
        outcomes: vec![
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: None,
            },
            failure("synthetic native failure"),
        ],
        ..CaptureProbe::default()
    };
    let work = ProbeNative::new("work", 2 * SECOND);
    let slow = ProbeNative::new("slow", 30 * SECOND);
    for (name, step) in [
        ("gate", Arc::new(gate) as Arc<dyn NativeStep>),
        ("work", Arc::new(work.clone())),
        ("slow", Arc::new(slow)),
    ] {
        registry.bind_native(name, step).unwrap();
    }
    let worker =
        FakeWorker::scheduling(&[("alpha", 0, &["native:gate", "native:work", "native:slow"])]);
    let handle = driver(&registry);
    let results = || {
        registry
            .statuses()
            .group("alpha")
            .unwrap()
            .native_results
            .clone()
    };
    attach(&handle, GENERATION, &worker);
    sleep(12 * SECOND).await;
    let first = results();
    sleep(30 * SECOND).await;
    let second = results();
    handle.detach(GENERATION);
    sleep(SECOND).await;
    assert_eq!(registry.generation(), None);
    registry.update(0, Some(GENERATION), |status| status.native_results.clear());
    let after_stale_update = results();
    handle.drain().await;

    let step_result = |elapsed, outcome| StepResult { elapsed, outcome };
    assert_eq!(
        first,
        BTreeMap::from([
            (
                "gate".to_owned(),
                step_result(Duration::ZERO, StepOutcome::Succeeded)
            ),
            (
                "work".to_owned(),
                step_result(2 * SECOND, StepOutcome::Succeeded)
            ),
            (
                "slow".to_owned(),
                step_result(8 * SECOND, StepOutcome::TimedOut)
            ),
        ]),
        "each attempted step records its own monotonic duration and outcome"
    );
    assert_eq!(work.run_count(), 1, "the second attempt skips shared work");
    assert_eq!(
        second,
        BTreeMap::from([
            (
                "gate".to_owned(),
                step_result(Duration::ZERO, StepOutcome::Failed)
            ),
            (
                "work".to_owned(),
                step_result(2 * SECOND, StepOutcome::Succeeded)
            ),
            (
                "slow".to_owned(),
                step_result(10 * SECOND, StepOutcome::TimedOut)
            ),
        ]),
        "scope skip retains the previous result while attempted steps replace theirs"
    );
    assert_eq!(
        after_stale_update, second,
        "detached generation cannot update results"
    );
}

#[tokio::test(start_paused = true)]
async fn lease_native_step_result_reaches_only_its_lease() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    use crate::periodic::registry::{StepOutcome, StepResult};

    let lease = |first_run| {
        let row = GroupSpec {
            origin: GroupOrigin::LeaseNative,
            cadence: Cadence {
                first_run,
                next: 60 * SECOND,
            },
            ..group("sweep-fixture", vec![native("lease-step", false)])
        };
        let registry = Arc::new(Registry::new(vec![row]));
        registry
            .bind_native(
                "lease-step",
                Arc::new(ProbeNative::new("lease-step", SECOND)),
            )
            .unwrap();
        let handle = driver(&registry);
        (registry, handle)
    };
    let (first, first_handle) = lease(Duration::ZERO);
    let (other, other_handle) = lease(30 * SECOND);
    sleep(2 * SECOND).await;
    first_handle.drain().await;
    other_handle.drain().await;

    let first_status = first.statuses();
    let other_status = other.statuses();
    let first_group = first_status.group("sweep-fixture").unwrap();
    let other_group = other_status.group("sweep-fixture").unwrap();
    assert!(
        first_group
            .last_result
            .as_ref()
            .is_some_and(|result| result.ok)
    );
    assert!(other_group.last_result.is_none());
    assert_eq!(
        first_group.native_results.get("lease-step"),
        Some(&StepResult {
            elapsed: SECOND,
            outcome: StepOutcome::Succeeded
        }),
        "the lease that ran the native receives its result"
    );
    assert!(other_group.native_results.is_empty());
}

#[tokio::test(start_paused = true)]
async fn loop_progress_cleanup_runs_once_on_each_worker_admission() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    use crate::periodic::natives::LOOP_PROGRESS_CLEANUP;

    let step = LOOP_PROGRESS_CLEANUP;
    let row = crate::periodic::steps::groups()
        .into_iter()
        .find(|row| row.group == step)
        .expect("cleanup row from the static step table");
    assert_eq!(row.origin, GroupOrigin::WorkerRow);
    assert_eq!(row.cadence.first_run, Duration::ZERO);
    let registry = Arc::new(Registry::new(vec![row]));
    let probe = ProbeNative::new(step, SECOND);
    registry.bind_native(step, Arc::new(probe.clone())).unwrap();
    let segment = format!("native:{step}");
    let old = FakeWorker::scheduling(&[(step, 0, &[&segment])]);
    let new = FakeWorker::scheduling(&[(step, 0, &[&segment])]);
    let handle = driver(&registry);

    sleep(5 * SECOND).await;
    assert!(
        probe.began().is_empty(),
        "cleanup waits for worker admission"
    );
    let first_attach = Instant::now();
    attach(&handle, GENERATION, &old);
    sleep(2 * SECOND).await;
    assert_eq!(probe.began(), [first_attach]);
    assert_eq!(probe.ended(), [first_attach + SECOND]);
    handle.detach(GENERATION);
    sleep(5 * SECOND).await;
    assert_eq!(probe.began(), [first_attach], "cleanup waits during detach");

    let second_attach = Instant::now();
    attach(&handle, GENERATION + 1, &new);
    sleep(2 * SECOND).await;
    handle.drain().await;
    assert_eq!(probe.began(), [first_attach, second_attach]);
    assert_eq!(
        probe.ended(),
        [first_attach + SECOND, second_attach + SECOND]
    );
    assert!(old.starts(step).is_empty());
    assert!(new.starts(step).is_empty());
}

#[tokio::test(start_paused = true)]
async fn worker_row_replacement_joins_before_native_successor() {
    worker_row_replacement_joins_before_successor(true).await;
}

#[tokio::test(start_paused = true)]
async fn worker_row_replacement_joins_before_python_successor() {
    worker_row_replacement_joins_before_successor(false).await;
}

async fn worker_row_replacement_joins_before_successor(successor_native: bool) {
    // test-quality: allow SLEEP_IN_TEST -- callers use the paused Tokio clock
    use crate::periodic::driver::NATIVE_STOP_BOUND;
    use crate::periodic::registry::StepOutcome;

    const ROW: &str = "retiring-row";
    const STEP: &str = "retiring-step";
    let registry = Arc::new(Registry::new(vec![group(ROW, vec![python(STEP)])]));
    if !successor_native {
        registry.set_step_ready(ROW, STEP, |generation| generation == GENERATION);
    }
    let stop_delay = 2 * SECOND;
    let probe = GenerationProbe {
        stop_delay: Some(stop_delay),
        ..GenerationProbe::new(&registry, 30 * SECOND)
    };
    registry.bind_native(STEP, Arc::new(probe.clone())).unwrap();
    let native_plan = ["native:retiring-step"];
    let old = FakeWorker::scheduling(&[(ROW, 0, &native_plan)]);
    let successor_plan = if successor_native {
        native_plan
    } else {
        ["python"]
    };
    let new = FakeWorker::scheduling(&[(ROW, 0, &successor_plan)]);
    new.script(
        ROW,
        0,
        SegScript {
            elapsed: 2 * SECOND,
            ..SegScript::default()
        },
    );
    let handle = driver(&registry);
    attach(&handle, GENERATION, &old);
    sleep(SECOND).await;
    let before = probe.events();

    let replaced_at = Instant::now();
    attach(&handle, GENERATION + 1, &new);
    sleep(3 * SECOND).await;
    let at_join = registry.statuses();
    sleep(5 * SECOND).await;
    let after = registry.statuses();
    let trace = probe.trace.lock().unwrap().clone();
    let python_starts = new.starts(ROW);
    let schedule_at = new
        .frames()
        .into_iter()
        .find(|frame| frame.op == "periodic.schedule")
        .map(|frame| frame.at);
    handle.drain().await;

    assert_eq!(before, [GenerationEvent::Started(Some(GENERATION))]);
    assert_eq!(advertised(&old), [STEP]);
    assert_eq!(
        advertised(&new),
        if successor_native { vec![STEP] } else { vec![] }
    );
    assert_eq!(python_starts.len(), usize::from(!successor_native));
    let event_time = |target| {
        trace
            .iter()
            .find_map(|(at, event)| (*event == target).then_some(*at))
    };
    let stopped = event_time(GenerationEvent::Stopped(Some(GENERATION)));
    let finished = event_time(GenerationEvent::Finished(Some(GENERATION)));
    let incoming = if successor_native {
        event_time(GenerationEvent::Started(Some(GENERATION + 1)))
    } else {
        python_starts.first().map(|frame| frame.at)
    };
    assert!(
        incoming.is_some(),
        "the successor dispatches its agreed row"
    );
    assert!(
        matches!((stopped, finished, schedule_at, incoming),
            (Some(stopped), Some(finished), Some(schedule), Some(incoming))
            if replaced_at <= stopped && stopped + stop_delay == finished
                && finished <= replaced_at + NATIVE_STOP_BOUND
                && finished <= schedule && schedule <= incoming),
        "replacement must stop and join the outgoing native within its bound before admitting: \
         stopped={stopped:?}, finished={finished:?}, schedule={schedule_at:?}, incoming={incoming:?}"
    );
    let during = at_join.group(ROW).unwrap();
    assert!(
        during.last_result.is_none(),
        "the outgoing result is fenced after replacement"
    );
    assert!(
        during.native_results.is_empty(),
        "the outgoing step result is fenced too"
    );
    let final_row = after.group(ROW).unwrap();
    assert!(
        final_row
            .last_result
            .as_ref()
            .is_some_and(|result| result.ok)
    );
    assert_eq!(
        final_row
            .native_results
            .get(STEP)
            .map(|result| result.outcome),
        successor_native.then_some(StepOutcome::Succeeded)
    );
}

#[tokio::test(start_paused = true)]
async fn worker_row_successor_starts_after_forced_cancel_is_joined() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused clock: sleep advances virtual time only
    use crate::periodic::driver::NATIVE_STOP_BOUND;

    struct ScheduleAfterDrop {
        worker: FakeWorker,
        outgoing: ProbeNative,
        drop_preceded_schedule: Arc<AtomicBool>,
    }

    impl WorkerPort for ScheduleAfterDrop {
        fn request(&self, request: PeriodicRequest) -> PortFuture {
            if matches!(&request, PeriodicRequest::Schedule { .. }) {
                self.drop_preceded_schedule
                    .fetch_and(!self.outgoing.dropped().is_empty(), Ordering::SeqCst);
            }
            self.worker.request(request)
        }
    }

    const ROW: &str = "bounded-cancel-row";
    const STEP: &str = "bounded-cancel-step";
    // Pin the existing abort-join allowance without changing its production visibility.
    let join_allowance = Duration::from_millis(250);
    let registry = Arc::new(Registry::new(vec![group(ROW, vec![python(STEP)])]));
    let probe = ProbeNative::new(STEP, 30 * SECOND);
    registry.bind_native(STEP, Arc::new(probe.clone())).unwrap();
    let worker = || FakeWorker::scheduling(&[(ROW, 0, &["native:bounded-cancel-step"])]);
    let old = worker();
    let drop_preceded_schedule = Arc::new(AtomicBool::new(true));
    let new = ScheduleAfterDrop {
        worker: worker(),
        outgoing: probe.clone(),
        drop_preceded_schedule: Arc::clone(&drop_preceded_schedule),
    };
    let handle = driver(&registry);
    attach(&handle, GENERATION, &old);
    sleep(SECOND).await;
    let before = (probe.run_count(), probe.dropped());
    let replaced_at = Instant::now();
    handle.attach(Attachment {
        generation: GENERATION + 1,
        port: Arc::new(new),
        succeeded: BTreeSet::new(),
        owner_proof: None,
        held: BTreeMap::new(),
    });
    sleep(NATIVE_STOP_BOUND + join_allowance + SECOND).await;
    let ended = probe.dropped();
    let began = probe.began();
    let status = registry.statuses();
    handle.lease_lost().await;

    assert_eq!(before, (1, vec![]), "the outgoing native was in flight");
    let deadline = replaced_at + NATIVE_STOP_BOUND;
    assert_eq!(
        ended,
        [deadline],
        "the old future gets the full stop window"
    );
    assert!(
        drop_preceded_schedule.load(Ordering::SeqCst),
        "the successor's schedule is requested only after the old future drops"
    );
    assert!(
        matches!(began.as_slice(), [_, next] if (deadline..=deadline + join_allowance).contains(next)),
        "the successor starts only after the old future drops, within the join allowance"
    );
    let row = status.group(ROW).unwrap();
    assert!(row.enabled);
    assert_eq!(row.withheld, None);
    assert!(row.last_result.is_none());
    assert!(row.native_results.is_empty());
}

struct HeldWorkerDrop {
    releasing: std::sync::mpsc::Receiver<()>,
    entered: Arc<tokio::sync::Notify>,
}

impl Drop for HeldWorkerDrop {
    fn drop(&mut self) {
        self.entered.notify_one();
        // The test owns the only sender. Unwinding the test also releases this drop.
        let _ = self.releasing.recv();
    }
}

#[derive(Clone)]
struct HeldWorkerNative {
    drop_guard: Arc<Mutex<Option<HeldWorkerDrop>>>,
    started: Arc<tokio::sync::Notify>,
    runs: Arc<std::sync::atomic::AtomicUsize>,
}

impl NativeStep for HeldWorkerNative {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let probe = self.clone();
        Box::pin(async move {
            probe.runs.fetch_add(1, Ordering::SeqCst);
            let held = probe.drop_guard.lock().unwrap().take();
            if let Some(_held) = held {
                probe.started.notify_one();
                std::future::pending::<NativeOutcome>().await
            } else {
                NativeOutcome {
                    ok: true,
                    error: None,
                    next_delay: None,
                    count: None,
                }
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn blocked_worker_native_drop_withholds_only_its_successor_row() {
    // test-quality: allow SLEEP_IN_TEST -- bounded polling on the live clock while a drop is held
    use crate::periodic::driver::{LEASE_LOSS_BOUND, NATIVE_STOP_BOUND};
    use tokio::time::timeout;

    const HELD: &str = "blocked-drop-row";
    const STEP: &str = "blocked-drop-step";
    const OTHER: &str = "independent-row";
    let registry = Arc::new(Registry::new(vec![
        group(HELD, vec![python(STEP)]),
        group(OTHER, vec![python("independent-step")]),
    ]));
    registry.set_step_ready(HELD, STEP, |generation| generation == GENERATION);
    let (release, releasing) = std::sync::mpsc::channel();
    let dropping = Arc::new(tokio::sync::Notify::new());
    let probe = HeldWorkerNative {
        drop_guard: Arc::new(Mutex::new(Some(HeldWorkerDrop {
            releasing,
            entered: Arc::clone(&dropping),
        }))),
        started: Arc::new(tokio::sync::Notify::new()),
        runs: Arc::default(),
    };
    // On unwind, release the receiver before dropping the last probe that owns it.
    let release_on_unwind = release;
    registry.bind_native(STEP, Arc::new(probe.clone())).unwrap();
    let old = FakeWorker::scheduling(&[(HELD, 0, &["native:blocked-drop-step"])]);
    let new = FakeWorker::scheduling(&[(HELD, 0, &["python"]), (OTHER, 0, &["python"])]);
    let handle = driver(&registry);
    attach(&handle, GENERATION, &old);
    timeout(3 * NATIVE_STOP_BOUND, probe.started.notified())
        .await
        .unwrap();
    attach(&handle, GENERATION + 1, &new);
    let unrelated_started = timeout(3 * NATIVE_STOP_BOUND, async {
        dropping.notified().await;
        while new.starts(OTHER).is_empty() {
            sleep(20 * MS).await;
        }
    })
    .await;
    let status_while_held = registry.statuses();
    let python_starts_while_held = new.starts(HELD);
    let native_runs_while_held = probe.runs.load(Ordering::SeqCst);
    drop(release_on_unwind);
    let joined = timeout(
        LEASE_LOSS_BOUND + Duration::from_millis(250),
        handle.lease_lost(),
    )
    .await;

    assert!(
        unrelated_started.is_ok(),
        "the unrelated row dispatches while the old drop is held"
    );
    let row = status_while_held.group(HELD).unwrap();
    assert_eq!(
        (
            row.withheld.as_deref(),
            python_starts_while_held.len(),
            native_runs_while_held
        ),
        (Some("withheld:previous_owner_unsettled"), 0, 1),
        "only the row whose outgoing native still has a blocked drop is withheld"
    );
    assert!(
        joined.is_ok(),
        "lease teardown joins after the held drop is released"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drain_timeout_withholds_successor_owner() {
    // test-quality: allow SLEEP_IN_TEST -- bounded polling on the live clock while a drop is held
    use crate::periodic::driver::NATIVE_STOP_BOUND;
    use tokio::time::timeout;

    let registry = cron_proof_registry(3600 * SECOND);
    let (release, releasing) = std::sync::mpsc::channel();
    let dropping = Arc::new(tokio::sync::Notify::new());
    let tick = HeldWorkerNative {
        drop_guard: Arc::new(Mutex::new(Some(HeldWorkerDrop {
            releasing,
            entered: Arc::clone(&dropping),
        }))),
        started: Arc::new(tokio::sync::Notify::new()),
        runs: Arc::default(),
    };
    let release_on_unwind = release;
    let cleanup = ProbeNative::new(CRON[1], Duration::ZERO);
    registry
        .bind_native(CRON[0], Arc::new(tick.clone()))
        .unwrap();
    registry
        .bind_native(CRON[1], Arc::new(cleanup.clone()))
        .unwrap();

    let handle = driver(&registry);
    let bound = 3 * NATIVE_STOP_BOUND;
    let old = cron_proof_worker();
    attach_cron_proof(&handle, GENERATION, old.clone(), Some(GENERATION));
    timeout(bound, async {
        tick.started.notified().await;
        while cleanup.run_count() == 0 {
            sleep(20 * MS).await;
        }
    })
    .await
    .expect("both mapped rows ran under the first worker's proof");

    let blocked = cron_proof_worker();
    attach_cron_proof(
        &handle,
        GENERATION + 1,
        blocked.clone(),
        Some(GENERATION + 1),
    );
    let admitted_control = timeout(bound, async {
        dropping.notified().await;
        while blocked.starts(PROOF_CONTROL).is_empty() {
            sleep(20 * MS).await;
        }
    })
    .await;
    let withheld = registry.statuses();
    let counts_while_held = (tick.runs.load(Ordering::SeqCst), cleanup.run_count());
    assert!(
        admitted_control.is_ok(),
        "the unrelated row ran after the drain deadline"
    );
    assert_eq!(
        counts_while_held,
        (1, 1),
        "neither mapped step ran while the predecessor was stuck"
    );
    for name in CRON {
        let row = withheld.group(name).unwrap();
        assert_eq!(
            (row.enabled, row.withheld.as_deref()),
            (false, Some("withheld:previous_owner_unsettled")),
            "a mapped row with a stuck predecessor cannot report enabled: {name}"
        );
    }

    // Every mapped row is either admitted or withheld. Statuses reset at attach and the
    // withholding is shown before admit, so once the new control row has started, this reads
    // the new generation's decision.
    let decided = || {
        let statuses = registry.statuses();
        CRON.iter().all(|name| {
            let row = statuses.group(name).unwrap();
            row.enabled || row.withheld.is_some()
        })
    };
    drop(release_on_unwind);
    timeout(bound, handle.settled())
        .await
        .expect("the predecessor's join ends once its drop is released");
    let settled = cron_proof_worker();
    attach_cron_proof(
        &handle,
        GENERATION + 2,
        settled.clone(),
        Some(GENERATION + 2),
    );
    timeout(bound, async {
        while settled.starts(PROOF_CONTROL).is_empty() || !decided() {
            sleep(20 * MS).await;
        }
    })
    .await
    .expect("the new proven attachment was admitted");
    let after_join = registry.statuses();
    for name in CRON {
        let row = after_join.group(name).unwrap();
        assert_eq!(
            (row.enabled, row.withheld.as_deref()),
            (true, None),
            "a mapped row is admitted once its predecessor's join has ended: {name}"
        );
    }
    timeout(bound, async {
        while tick.runs.load(Ordering::SeqCst) < 2 {
            sleep(20 * MS).await;
        }
    })
    .await
    .expect("a new proven attachment ran after the join");
    handle.drain().await;
    for worker in [&old, &blocked, &settled] {
        assert!(CRON.iter().all(|group| worker.starts(group).is_empty()));
    }
}
