use std::time::SystemTime;

use gobby_core::family::ConfigEpoch;
use gobby_core::periodic::AttemptContext;
use gobby_core::recovery_step::{Reached, RecoverySlot};
use gobby_core::write_fence::WriteFence;
use tokio::sync::watch;
use tokio::task::yield_now;

use super::*;
use crate::lease::LeaseState;
use crate::lifecycle::no_worker::NoWorkerAuthority;
use crate::periodic::registry::WorkerStep;

struct AuthorityFixture {
    fence: WriteFence,
    lease: watch::Sender<LeaseState>,
    progress: watch::Sender<Reached>,
    stopping: watch::Sender<bool>,
}

impl AuthorityFixture {
    fn new() -> Self {
        Self {
            fence: WriteFence::new("periodic-schedule-fixture", 1),
            lease: watch::channel(LeaseState::Active).0,
            progress: watch::channel(Reached {
                spawn: GENERATION,
                last: None,
                failed: Vec::new(),
                succeeded: Vec::new(),
                complete: true,
            })
            .0,
            stopping: watch::channel(false).0,
        }
    }

    fn driver(&self, registry: &Arc<Registry>) -> DriverHandle {
        DriverHandle::spawn_fenced(
            Arc::clone(registry),
            AdmissionDeps { hub: true },
            self.fence.clone(),
        )
    }

    fn attach(&self, handle: &DriverHandle) -> bool {
        let (generation, succeeded) = {
            let reached = self.progress.borrow();
            (reached.spawn, reached.succeeded.iter().copied().collect())
        };
        handle.attach_native(
            NoWorkerAuthority::issue_for_periodic_test(
                generation,
                self.fence.clone(),
                self.lease.subscribe(),
                self.progress.subscribe(),
                self.stopping.subscribe(),
            ),
            succeeded,
        )
    }
}

async fn settle_for(duration: Duration) {
    // These tests use a paused clock. Allow admission and group tasks to consume their wakes.
    sleep(duration).await;
    for _ in 0..8 {
        yield_now().await;
    }
}

fn bind(registry: &Registry, probe: &ProbeNative) {
    registry
        .bind_native(probe.step, Arc::new(probe.clone()))
        .expect("bind the fixture step");
}

fn withheld(registry: &Registry, name: &str) -> Option<String> {
    registry.statuses().group(name).unwrap().withheld.clone()
}

#[tokio::test(start_paused = true)]
async fn a_native_row_runs_on_the_registry_schedule() {
    let first = ProbeNative::new("read-queue", MS);
    let second = ProbeNative::new("record-queue", MS);
    let mut row = group("queue-row", vec![python(first.step), python(second.step)]);
    row.cadence.first_run = 5 * SECOND;
    let registry = registry_with_defaults(vec![row]);
    bind(&registry, &first);
    bind(&registry, &second);

    // Use the worker driver to prove requests are observable before testing the native driver
    // with the same row. The worker's valid schedule omits the row.
    let worker = FakeWorker::scheduling(&[]);
    let worker_handle = driver(&registry);
    attach(&worker_handle, GENERATION - 1, &worker);
    settle_for(SECOND).await;
    assert_eq!(worker.frames().len(), 1);
    assert_eq!(worker.frames()[0].op, "periodic.schedule");
    worker_handle.drain().await;
    let worker_request_count = worker.frames().len();

    let authority = AuthorityFixture::new();
    let handle = authority.driver(&registry);
    let origin = Instant::now();
    assert!(authority.attach(&handle));
    settle_for(5 * SECOND - MS).await;
    assert!(first.began().is_empty());
    assert!(second.began().is_empty());
    settle_for(SECOND).await;
    assert_eq!(first.began(), [origin + 5 * SECOND]);
    assert_eq!(second.began(), first.ended());
    assert_eq!(second.run_count(), 1);
    assert_eq!(worker.frames().len(), worker_request_count);
    assert!(last_result(&registry, "queue-row").is_some_and(|result| result.ok));
    handle.drain().await;
}

async fn run_error_case(
    worker: Option<&FakeWorker>,
    skip_scope: bool,
) -> (Vec<usize>, Option<LastResult>) {
    let failing = ProbeNative {
        ok: false,
        ..ProbeNative::new("fails", MS)
    };
    let same = ProbeNative::new("same-scope", MS);
    let separate = ProbeNative::new("other-scope", MS);
    let registry = registry_with_defaults(vec![group(
        "errors",
        vec![
            native_in(failing.step, skip_scope, "shared"),
            native_in(same.step, false, "shared"),
            native_in(separate.step, false, "separate"),
        ],
    )]);
    for probe in [&failing, &same, &separate] {
        bind(&registry, probe);
    }
    let authority = AuthorityFixture::new();
    let handle = if let Some(worker) = worker {
        let handle = driver(&registry);
        attach(&handle, GENERATION, worker);
        handle
    } else {
        let handle = authority.driver(&registry);
        assert!(authority.attach(&handle));
        handle
    };
    settle_for(SECOND).await;
    let result = last_result(&registry, "errors");
    handle.drain().await;
    (
        vec![failing.run_count(), same.run_count(), separate.run_count()],
        result,
    )
}

#[tokio::test(start_paused = true)]
async fn error_rules_match_the_worker_form() {
    for skip_scope in [true, false] {
        let worker = FakeWorker::scheduling(&[(
            "errors",
            0,
            &["native:fails", "native:same-scope", "native:other-scope"],
        )]);
        let worker_result = run_error_case(Some(&worker), skip_scope).await;
        let (counts, result) = &worker_result;
        assert_eq!(counts, &[1, usize::from(!skip_scope), 1]);
        assert_eq!(
            result.as_ref().and_then(|result| result.error.as_deref()),
            Some("fails failed")
        );
        assert_eq!(run_error_case(None, skip_scope).await, worker_result);
    }
}

struct WorkerOnly(ProbeNative);

impl NativeStep for WorkerOnly {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        self.0.run(stop)
    }
}

impl WorkerStep for WorkerOnly {
    fn run_for_worker(&self, stop: NativeStop, _worker: &dyn WorkerPort) -> NativeFuture {
        self.0.run(stop)
    }
}

#[tokio::test(start_paused = true)]
async fn a_row_with_a_missing_owner_is_withheld_by_name() {
    for worker_only in [false, true] {
        let before = ProbeNative::new("before-owner-gap", MS);
        let missing = ProbeNative::new("owner-gap", MS);
        let after = ProbeNative::new("after-owner-gap", MS);
        let registry = registry_with_defaults(vec![group(
            "needs-owner",
            vec![
                python(before.step),
                python(missing.step),
                python(after.step),
            ],
        )]);
        bind(&registry, &before);
        bind(&registry, &after);
        if worker_only {
            registry
                .bind_worker_native(missing.step, Arc::new(WorkerOnly(missing.clone())))
                .expect("bind the worker-only owner");
        }
        let authority = AuthorityFixture::new();
        let handle = authority.driver(&registry);
        assert!(authority.attach(&handle));
        settle_for(SECOND).await;
        assert_eq!(registry.generation(), Some(GENERATION));
        assert_eq!(
            withheld(&registry, "needs-owner").as_deref(),
            Some("withheld:no_native_owner:owner-gap"),
            "worker-only binding: {worker_only}"
        );
        assert_eq!(
            [before.run_count(), missing.run_count(), after.run_count()],
            [0; 3]
        );
        handle.drain().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_silent_worker_never_selects_the_native_schedule() {
    let valid = FakeWorker::scheduling(&[("worker-row", 0, &["native:write-step"])]);
    let malformed = FakeWorker::sealed();
    malformed.with(|state| state.schedule = Some(json!({"groups": "malformed"})));
    let silent = FakeWorker::sealed();

    for (worker, expected_runs) in [(valid, 1), (malformed, 0), (silent, 0)] {
        let probe = ProbeNative::new("write-step", MS);
        let registry = Arc::new(Registry::new(vec![group(
            "worker-row",
            vec![python(probe.step)],
        )]));
        bind(&registry, &probe);
        let handle = driver(&registry);
        attach(&handle, GENERATION, &worker);
        settle_for(SECOND).await;
        assert_eq!(worker.frames().len(), 1);
        assert_eq!(worker.frames()[0].op, "periodic.schedule");
        assert_eq!(probe.run_count(), expected_runs);
        assert_eq!(
            last_result(&registry, "worker-row").is_some(),
            expected_runs > 0
        );
        handle.drain().await;
    }
}

#[tokio::test(start_paused = true)]
async fn an_atomic_row_is_admitted_whole() {
    for (owners, missing) in [
        ([true, false], Some("withheld:no_native_owner:prune")),
        ([false, true], Some("withheld:no_native_owner:drain")),
        ([true, true], None),
    ] {
        let drain = ProbeNative::new("drain", MS);
        let prune = ProbeNative::new("prune", MS);
        let registry = registry_with_defaults(vec![group(
            "drain-and-prune",
            vec![python(drain.step), python(prune.step)],
        )]);
        for (present, probe) in owners.into_iter().zip([&drain, &prune]) {
            if present {
                bind(&registry, probe);
            }
        }
        let authority = AuthorityFixture::new();
        let handle = authority.driver(&registry);
        assert!(authority.attach(&handle));
        settle_for(SECOND).await;
        assert_eq!(withheld(&registry, "drain-and-prune").as_deref(), missing);
        assert_eq!(
            [drain.run_count(), prune.run_count()],
            [usize::from(missing.is_none()); 2]
        );
        assert_eq!(prune.began(), drain.ended());
        handle.drain().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_missing_cohort_member_withholds_rows_linked_through_another_cohort() {
    use gobby_core::bootstrap::RouteBackend;
    use gobby_core::family::FamilyContext;
    use gobby_core::family::lifecycle::ActivationEntry;
    use gobby_core::route_family::RouteFamily;

    use crate::lifecycle::ownership::{OwnerKey, OwnerRow, OwnerSnapshot};

    const FIRST: &str = "prune-startup-marks";
    const BRIDGE_FIRST: &str = "prune-empty-sessions";
    const BRIDGE_LAST: &str = "prune-thread-hosts";
    const LAST: &str = "expire-stale-sessions";

    struct ProbeFamily;

    impl RouteFamily<()> for ProbeFamily {
        fn name(&self) -> &'static str {
            "schedule-cohort-probe"
        }

        fn prefixes(&self) -> &'static [&'static str] {
            &[]
        }

        fn router(&self) -> axum::Router<()> {
            axum::Router::new()
        }
    }

    for last_bound in [false, true] {
        let [first, bridge_first, bridge_last, last] =
            [FIRST, BRIDGE_FIRST, BRIDGE_LAST, LAST].map(|step| ProbeNative::new(step, MS));
        let registry = registry_with_defaults(vec![
            group("first-row", vec![python(first.step)]),
            group(
                "bridge-row",
                vec![python(bridge_first.step), python(bridge_last.step)],
            ),
            group("last-row", vec![python(last.step)]),
        ]);
        registry.install_owners(Arc::new(
            OwnerSnapshot::resolve(
                &[
                    OwnerRow {
                        keys: &[
                            OwnerKey::PeriodicStep(FIRST),
                            OwnerKey::PeriodicStep(BRIDGE_FIRST),
                        ],
                        family: "schedule-cohort-probe",
                        cut: |_| true,
                    },
                    OwnerRow {
                        keys: &[
                            OwnerKey::PeriodicStep(BRIDGE_LAST),
                            OwnerKey::PeriodicStep(LAST),
                        ],
                        family: "schedule-cohort-probe",
                        cut: |_| true,
                    },
                ],
                &[ActivationEntry {
                    family: &ProbeFamily,
                    backend: RouteBackend::Native,
                }],
                &FamilyContext::unconfigured(),
            )
            .expect("resolve both fixture cohorts"),
        ));
        for probe in [&first, &bridge_first, &bridge_last] {
            bind(&registry, probe);
        }
        if last_bound {
            bind(&registry, &last);
        }

        let authority = AuthorityFixture::new();
        let handle = authority.driver(&registry);
        assert!(authority.attach(&handle));
        settle_for(SECOND).await;
        assert_eq!(
            [&first, &bridge_first, &bridge_last, &last].map(ProbeNative::run_count),
            [usize::from(last_bound); 4],
        );
        for row in ["first-row", "bridge-row"] {
            assert_eq!(
                withheld(&registry, row).as_deref(),
                (!last_bound).then_some("withheld:owner_binding_unproven"),
                "{row}",
            );
        }
        assert_eq!(
            withheld(&registry, "last-row").as_deref(),
            (!last_bound).then_some("withheld:no_native_owner:expire-stale-sessions"),
        );
        handle.drain().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_missing_recovery_slot_withholds_a_bound_row() {
    for slot_succeeded in [false, true] {
        let probe = ProbeNative::new("after-recovery", MS);
        let mut row = group("gated-row", vec![python(probe.step)]);
        row.slots = vec![RecoverySlot::HookInboxDrain];
        let registry = registry_with_defaults(vec![row]);
        bind(&registry, &probe);
        let authority = AuthorityFixture::new();
        let handle = authority.driver(&registry);
        if slot_succeeded {
            authority
                .progress
                .send_modify(|reached| reached.succeeded.push(RecoverySlot::HookInboxDrain));
        }
        assert!(authority.attach(&handle));
        settle_for(SECOND).await;
        assert_eq!(
            withheld(&registry, "gated-row").as_deref(),
            (!slot_succeeded).then_some("withheld:HookInboxDrain")
        );
        assert_eq!(probe.run_count(), usize::from(slot_succeeded));
        handle.drain().await;
    }
}

#[tokio::test(start_paused = true)]
async fn one_safe_periodic_warning_follows_each_generation() {
    use std::io::{self, Write};
    use std::sync::Mutex;

    #[derive(Clone, Default)]
    struct Output(Arc<Mutex<Vec<u8>>>);

    impl Write for Output {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    const WORKER_REFUSAL: &str = "synthetic-worker-refusal-marker";
    const DATABASE_ERROR: &str = "synthetic-database-error-marker";
    const UNKNOWN_STEP: &str = "synthetic-unknown-step";
    const WARNING: &str = "periodic generation withheld work";

    let output = Output::default();
    let writer = output.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _subscriber = tracing::subscriber::set_default(subscriber);
    let warnings = || {
        String::from_utf8(output.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .filter(|line| line.contains(WARNING))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };

    let sweep = crate::periodic::sweep::sweep_group();
    let sweep_name = sweep.group.clone();
    let cron = crate::periodic::steps::groups()
        .into_iter()
        .find(|spec| spec.group == "cron-tick")
        .expect("compiled cron row");
    let registry = registry_with_defaults(vec![sweep, cron]);
    registry.install_report(crate::periodic::owners::ReportInputs {
        hub: true,
        no_worker: true,
        missing_slots: Vec::new(),
        lease: None,
    });
    registry.update(0, None, |status| {
        status.refused = Some(format!("refused:{WORKER_REFUSAL}"));
        status.withheld = Some(format!("withheld:no_native_owner:{UNKNOWN_STEP}"));
    });
    registry.update(1, None, |status| {
        status.last_result = Some(crate::periodic::LastResult {
            ok: false,
            error: Some(DATABASE_ERROR.to_owned()),
            timed_out: false,
            skipped_rest: false,
            counts: Default::default(),
        });
    });
    let authority = AuthorityFixture::new();
    let handle = authority.driver(&registry);
    assert!(warnings().is_empty(), "no warning before attachment");

    for generation in [GENERATION, GENERATION + 1] {
        authority
            .progress
            .send_modify(|reached| reached.spawn = generation);
        assert!(authority.attach(&handle));
        settle_for(SECOND).await;
        assert_eq!(registry.generation(), Some(generation));
        let statuses = registry.statuses();
        let cron = statuses.group("cron-tick").unwrap();
        assert_eq!(cron.withheld.as_deref(), Some("withheld:CronScheduler"));
        assert_eq!(
            cron.last_result.as_ref().unwrap().error.as_deref(),
            Some(DATABASE_ERROR)
        );
        let sweep = statuses.group(&sweep_name).unwrap();
        assert_eq!(sweep.refused, Some(format!("refused:{WORKER_REFUSAL}")));
    }

    handle.detach(GENERATION);
    settle_for(SECOND).await;
    assert_eq!(registry.generation(), Some(GENERATION + 1));
    assert_eq!(
        withheld(&registry, "cron-tick").as_deref(),
        Some("withheld:CronScheduler"),
        "late removal of the old generation preserves the newer report"
    );

    handle.drain().await;
    let warnings = warnings();
    assert_eq!(warnings.len(), 2, "one warning per attached generation");
    for (warning, generation) in warnings.iter().zip([GENERATION, GENERATION + 1]) {
        assert!(warning.contains(&format!("generation={generation}")));
        assert!(warning.contains("cron-tick"));
        assert!(warning.contains("withheld:CronScheduler"));
        assert!(warning.contains("cron-tick/check-due-jobs"));
        assert!(warning.contains("withheld:unknown_reason"));
        assert!(!warning.contains(UNKNOWN_STEP));
        assert!(!warning.contains(WORKER_REFUSAL));
        assert!(!warning.contains(DATABASE_ERROR));
    }
}

fn captured_epoch(values: impl IntoIterator<Item = (&'static str, Value)>) -> ConfigEpoch {
    ConfigEpoch {
        revision: 1,
        active_values: Arc::new(
            values
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value))
                .collect(),
        ),
    }
}

fn registry_with_defaults(rows: Vec<GroupSpec>) -> Arc<Registry> {
    registry_with_epoch(rows, captured_epoch([]))
}

fn registry_with_epoch(rows: Vec<GroupSpec>, epoch: ConfigEpoch) -> Arc<Registry> {
    Arc::new(
        Registry::new(rows).with_attempt_capture(move || AttemptContext {
            epoch: epoch.clone(),
            utc_anchor: SystemTime::UNIX_EPOCH,
        }),
    )
}

#[tokio::test(start_paused = true)]
async fn an_idle_native_row_waits_for_its_configured_first_run() {
    let probe = ProbeNative::new("index-fixture", MS);
    let registry = registry_with_epoch(
        vec![group("code-index-maintenance", vec![python(probe.step)])],
        captured_epoch([("code_index.maintenance_interval_seconds", Value::from(17))]),
    );
    bind(&registry, &probe);
    let authority = AuthorityFixture::new();
    let handle = authority.driver(&registry);
    let origin = Instant::now();
    assert!(authority.attach(&handle));
    settle_for(16 * SECOND).await;
    assert!(probe.began().is_empty());
    settle_for(2 * SECOND).await;
    assert_eq!(probe.began(), [origin + 17 * SECOND]);
    handle.drain().await;
}

#[tokio::test(start_paused = true)]
async fn a_disabled_native_row_reports_not_built() {
    for enabled in [false, true] {
        let probe = ProbeNative::new("capability-fixture", MS);
        let registry = registry_with_epoch(
            vec![group(
                "provider-capability-refresh",
                vec![python(probe.step)],
            )],
            captured_epoch([(
                "provider_capabilities.refresh_enabled",
                Value::Bool(enabled),
            )]),
        );
        bind(&registry, &probe);
        let authority = AuthorityFixture::new();
        let handle = authority.driver(&registry);
        assert!(authority.attach(&handle));
        settle_for(SECOND).await;
        assert_eq!(
            withheld(&registry, "provider-capability-refresh").as_deref(),
            (!enabled).then_some("withheld:not_built")
        );
        assert_eq!(probe.run_count(), usize::from(enabled));
        handle.drain().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_configured_row_is_withheld_without_a_captured_epoch() {
    let probe = ProbeNative::new("capability-fixture", MS);
    let registry = Arc::new(Registry::new(vec![group(
        "provider-capability-refresh",
        vec![python(probe.step)],
    )]));
    bind(&registry, &probe);
    let authority = AuthorityFixture::new();
    let handle = authority.driver(&registry);
    assert!(authority.attach(&handle));
    settle_for(SECOND).await;
    assert_eq!(probe.run_count(), 0);
    assert_eq!(
        withheld(&registry, "provider-capability-refresh").as_deref(),
        Some("withheld:config_unavailable"),
    );
    handle.drain().await;
}

#[derive(Clone, Copy, Debug)]
enum AuthorityChange {
    Current,
    Superseded,
    Revoked,
    Stopped,
}

#[tokio::test(start_paused = true)]
async fn a_superseded_or_revoked_authority_starts_no_write() {
    for (change, change_at, expected) in [
        (AuthorityChange::Superseded, SECOND, [0, 0]),
        (AuthorityChange::Revoked, SECOND, [0, 0]),
        (AuthorityChange::Stopped, SECOND, [0, 0]),
        (AuthorityChange::Superseded, 6 * SECOND, [1, 0]),
        (AuthorityChange::Revoked, 6 * SECOND, [1, 0]),
        (AuthorityChange::Stopped, 6 * SECOND, [1, 0]),
        (AuthorityChange::Current, 6 * SECOND, [1, 1]),
    ] {
        let first = ProbeNative::new("first-write", 2 * SECOND);
        let last = ProbeNative::new("last-write", MS);
        let mut row = group("writes", vec![python(first.step), python(last.step)]);
        row.cadence.first_run = 5 * SECOND;
        let registry = registry_with_defaults(vec![row]);
        bind(&registry, &first);
        bind(&registry, &last);
        let authority = AuthorityFixture::new();
        let handle = authority.driver(&registry);
        assert!(authority.attach(&handle));
        settle_for(change_at).await;
        assert_eq!(registry.generation(), Some(GENERATION));
        match change {
            AuthorityChange::Current => {}
            AuthorityChange::Superseded => {
                authority.progress.send_modify(|reached| reached.spawn += 1);
            }
            AuthorityChange::Revoked => {
                authority.lease.send_replace(LeaseState::Lost);
            }
            AuthorityChange::Stopped => {
                authority.stopping.send_replace(true);
            }
        }
        settle_for(5 * SECOND).await;
        assert_eq!(
            [first.run_count(), last.run_count()],
            expected,
            "{change:?} at {change_at:?}"
        );
        handle.drain().await;
    }
}
