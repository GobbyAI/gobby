//! The static table against the loop list it is written from.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use gobby_core::family::{
    ConfigEpoch, ConfigEpochPublisher, ContextParts, FamilyContext, config_channel,
};
use gobby_core::periodic::{AttemptContext, NativeFuture, NativeOutcome, NativeStep, NativeStop};
use serde_json::Value;

use super::{groups, python_rule};
use crate::lifecycle::worker_handshake::RunnerMode;
use crate::periodic::AdmissionDeps;
use crate::periodic::natives::{GENERATION_STEPS, NATIVE_STEPS, NativeContext, registered};
use crate::periodic::registry::{GroupOrigin, GroupSpec, Registry, SegmentSpec};

const LOOP_LIST: &str = include_str!("../../../../../tests/contracts/periodic/loop_list.json");

const OBS_HELD_BACK: &[(&str, &str)] = &[
    ("metrics-cleanup", "tool-metrics-cleanup"),
    ("metrics-archive", "metrics-archive"),
    ("span-cleanup", "span-cleanup"),
    (
        "unmodeled-observation-cleanup",
        "unmodeled-observation-cleanup",
    ),
    ("metric-snapshot", "metric-snapshot"),
    ("resource-monitor", "resource-monitor"),
];

/// The steps, by group and name, that are registered and held back: each predicate refuses its
/// own cut. `terminal-run-sessions` waits for a production host terminal. The three cleanup steps
/// wait for `CP-WAVE2-CUT`. The pipeline steps wait for a mounted pipeline runtime.
/// Whoever activates a held step removes it from this list.
const HELD_BACK: &[(&str, &str)] = &[
    ("mcp-oauth-keepalive", "oauth-keepalive"),
    ("remote-run-reconcile", "remote-run-reconcile"),
    ("tool-result-cleanup", "tool-result-cleanup"),
    ("agent-monitor", "terminal-run-sessions"),
    ("agent-monitor", "dispatch-mutex-refresh"),
    ("agent-monitor", "parked-non-task-resume"),
    ("agent-monitor", "reconcile-pending-terminations"),
    ("agent-monitor", "initialization-timeout"),
    ("agent-monitor", "trust-prompts"),
    ("agent-monitor", "loop-prompts"),
    ("agent-monitor", "approval-prompts"),
    ("agent-monitor", "queued-continuation-prompts"),
    ("agent-monitor", "periodic-enters"),
    ("agent-monitor", "daemon-stop-orphans"),
    ("agent-monitor", "provider-stalls"),
    ("agent-monitor", "autonomous-stuck-agents"),
    #[cfg(unix)]
    ("agent-monitor", "acknowledged-stale-sweep"),
    ("zombie-message-cleanup", "zombie-message-cleanup"),
    ("comms-message-cleanup", "delivered-mailbox-retention"),
    ("comms-message-cleanup", "comms-old-attachments"),
    ("session-expire", "prompt-file-cleanup"),
    ("session-expire", "compact-workflow-prune"),
    ("approval-timeout-expiry", "approval-timeout-expiry"),
    ("system-automation", "pipeline-maintenance"),
    ("expired-isolation-cleanup", "expired-worktrees"),
    ("expired-isolation-cleanup", "expired-clones"),
    ("expired-isolation-cleanup", "remote-workspace-expiry"),
    ("expired-isolation-cleanup", "missing-isolation-records"),
    ("expired-isolation-cleanup", "isolation-registry-reconcile"),
];

fn slots(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|slots| {
            slots
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// A group of the loop list in the table's shape: name, first run, next, timeout, slots, node
/// slots, hub only, and its steps in order as (step, native, skip rule, error scope). A
/// Python step of the table takes its rule from `python_rule`.
type Shape = (
    String,
    Duration,
    Duration,
    Option<Duration>,
    Vec<String>,
    Option<Vec<String>>,
    bool,
    Vec<(String, bool, bool, String)>,
);

fn listed(group: &Value) -> Shape {
    let cadence = &group["cadence"];
    let first_run = match cadence["first_run"].as_str() {
        Some("immediate") => 0,
        Some("delay") => cadence["first_run_ms"].as_u64().expect("a listed delay"),
        Some("deterministic_offset") => match cadence["offset_name"].as_str() {
            Some("metrics-cleanup") => 24_000,
            Some("tool-result-cleanup") => 18_000,
            Some("metrics-archive") => 165_000,
            Some("memory-reconcile") => 221_000,
            Some("deleted-skill-purge") => 71_000,
            Some("comms-message-cleanup") => 194_000,
            name => panic!("unexpected offset name {name:?}"),
        },
        mode => panic!("unexpected first-run mode {mode:?}"),
    };
    let gates = &group["gates"];
    let segments = group["segments"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|segment| {
            let native = segment["kind"] == "native";
            segment["steps"]
                .as_array()
                .into_iter()
                .flatten()
                .map(move |step| {
                    (
                        step["step"]
                            .as_str()
                            .expect("a listed step name")
                            .to_owned(),
                        native,
                        step["skip_rest_on_error"]
                            .as_bool()
                            .expect("a listed skip rule"),
                        step["error_scope"]
                            .as_str()
                            .expect("a listed error scope")
                            .to_owned(),
                    )
                })
        })
        .collect();
    (
        group["group"].as_str().unwrap_or_default().to_owned(),
        Duration::from_millis(first_run),
        Duration::from_millis(cadence["next_ms"].as_u64().unwrap_or(u64::MAX)),
        group["iteration_timeout_ms"]
            .as_u64()
            .map(Duration::from_millis),
        slots(&gates["slots"]),
        gates.get("node_slots").map(slots),
        gates["hub_only"].as_bool().unwrap_or(false),
        segments,
    )
}

fn tabled(spec: &GroupSpec) -> Shape {
    let names = |slots: &[gobby_core::recovery_step::RecoverySlot]| {
        slots.iter().map(|slot| format!("{slot:?}")).collect()
    };
    (
        spec.group.clone(),
        spec.native_first_run(&ConfigEpoch::unpublished())
            .expect("group is built with the default configuration"),
        spec.cadence.next,
        spec.iteration_timeout,
        names(&spec.slots),
        spec.node_slots.as_deref().map(names),
        spec.hub_only,
        spec.segments
            .iter()
            .flat_map(|segment| match segment {
                SegmentSpec::Python { steps } => steps
                    .iter()
                    .map(|step| {
                        let (skip_rest_on_error, error_scope) = python_rule(&spec.group, step);
                        (
                            step.clone(),
                            false,
                            skip_rest_on_error,
                            error_scope.to_owned(),
                        )
                    })
                    .collect::<Vec<_>>(),
                SegmentSpec::Native {
                    step,
                    skip_rest_on_error,
                    error_scope,
                } => vec![(step.clone(), true, *skip_rest_on_error, error_scope.clone())],
            })
            .collect(),
    )
}

#[test]
fn first_run_and_interval_match_the_loop_list() {
    let list: Value = serde_json::from_str(LOOP_LIST).expect("the loop list parses");
    let expected: Vec<Shape> = list["groups"]
        .as_array()
        .expect("the loop list has groups")
        .iter()
        .map(listed)
        .collect();
    let mut actual: Vec<Shape> = groups().iter().map(tabled).collect();
    // The generation-owned reconciler declares its own schedule outside the table.
    let reconcile = GENERATION_STEPS
        .iter()
        .find(|entry| entry.group == "remote-run-reconcile")
        .and_then(|entry| entry.spec)
        .expect("remote-run-reconcile declares a generation group")();
    let ordinal = expected
        .iter()
        .position(|shape| shape.0 == "remote-run-reconcile")
        .expect("the loop list names remote-run-reconcile");
    actual.insert(ordinal, tabled(&reconcile));
    assert_eq!(
        actual.len(),
        expected.len(),
        "one schedule per loop-list group"
    );
    for (actual, expected) in actual.iter().zip(&expected) {
        assert_eq!(actual, expected, "loop-list group {}", expected.0);
    }
}

fn config_epoch(revision: i64, values: &[(&str, Value)]) -> ConfigEpoch {
    ConfigEpoch {
        revision,
        active_values: Arc::new(
            values
                .iter()
                .map(|(key, value)| ((*key).to_owned(), value.clone()))
                .collect(),
        ),
    }
}

fn group(name: &str) -> GroupSpec {
    groups()
        .into_iter()
        .find(|spec| spec.group == name)
        .unwrap_or_else(|| panic!("missing loop-list group {name}"))
}

struct ReloadConfig {
    publisher: Arc<ConfigEpochPublisher>,
    next: ConfigEpoch,
}

impl NativeStep for ReloadConfig {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        let publisher = Arc::clone(&self.publisher);
        let next = self.next.clone();
        Box::pin(async move {
            publisher
                .reload(|| async { Ok::<_, ()>(next) })
                .await
                .expect("publish the next configuration during the attempt");
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: None,
            }
        })
    }
}

#[tokio::test(start_paused = true)]
async fn group_intervals_follow_the_captured_configuration() {
    // test-quality: allow SLEEP_IN_TEST -- start_paused advances virtual time only
    let cases = [
        (
            "session-expire",
            "session_lifecycle.expire_check_interval_minutes",
            60,
            7,
            11,
        ),
        (
            "session-kg",
            "knowledge_graph_queue.interval_minutes",
            60,
            13,
            17,
        ),
        (
            "system-automation",
            "system_loops.automation.interval_seconds",
            1,
            19,
            23,
        ),
        (
            "code-index-maintenance",
            "code_index.maintenance_interval_seconds",
            1,
            29,
            31,
        ),
    ];
    let first_values = cases.map(|(_, key, _, first, _)| (key, Value::from(first)));
    let second_values = cases.map(|(_, key, _, _, second)| (key, Value::from(second)));
    let initial = config_epoch(1, &first_values);
    let updated = config_epoch(2, &second_values);

    for (name, _, seconds_per_unit, first, second) in cases {
        let mut spec = group(name);
        // Exercise the cadence through the existing workerless scheduler.
        spec.origin = GroupOrigin::LeaseNative;
        spec.slots.clear();
        spec.cadence.first_run = Duration::ZERO;
        spec.segments = vec![SegmentSpec::Native {
            step: "reload-config".to_owned(),
            skip_rest_on_error: false,
            error_scope: "pass".to_owned(),
        }];
        let (publisher, active) = config_channel(initial.clone());
        let capture = move || AttemptContext {
            epoch: active.borrow().clone(),
            utc_anchor: SystemTime::UNIX_EPOCH,
        };
        let registry = Arc::new(Registry::new(vec![spec]).with_attempt_capture(capture));
        registry
            .bind_native(
                "reload-config",
                Arc::new(ReloadConfig {
                    publisher,
                    next: updated.clone(),
                }),
            )
            .expect("bind the config publisher");
        let driver = crate::periodic::start(
            RunnerMode::Rust,
            Arc::clone(&registry),
            AdmissionDeps { hub: true },
        )
        .expect("start the lease-native group");
        let progress = || {
            let statuses = registry.statuses();
            let status = statuses.group(name).expect("group status");
            (status.tick_count, status.interval)
        };
        let first_delay = Duration::from_secs(first * seconds_per_unit);
        tokio::time::sleep(Duration::from_secs(1)).await;
        let (ticks, interval) = progress();
        assert_eq!(ticks, 1, "{name} runs at startup");
        assert_eq!(
            interval,
            Some(first_delay),
            "{name} finishes using its captured configuration"
        );
        tokio::time::sleep(first_delay).await;
        let (ticks, interval) = progress();
        assert_eq!(ticks, 2, "{name} runs after the first delay");
        assert_eq!(
            interval,
            Some(Duration::from_secs(second * seconds_per_unit)),
            "{name} uses the new configuration on its next attempt"
        );
        driver.drain().await;
    }
    let code_index = group("code-index-maintenance");
    assert_eq!(
        code_index.native_first_run(&initial),
        Some(Duration::from_secs(29))
    );
    assert_eq!(
        code_index.native_first_run(&updated),
        Some(Duration::from_secs(31))
    );
}

#[test]
fn nonpositive_intervals_keep_the_fixed_cadence() {
    for (name, key) in [
        (
            "session-expire",
            "session_lifecycle.expire_check_interval_minutes",
        ),
        (
            "system-automation",
            "system_loops.automation.interval_seconds",
        ),
    ] {
        let spec = group(name);
        for value in [0, -1] {
            let epoch = config_epoch(1, &[(key, Value::from(value))]);
            assert_eq!(
                spec.native_interval(&epoch),
                spec.cadence.next,
                "{name} with interval {value}"
            );
        }
    }
}

#[tokio::test]
async fn a_disabled_group_is_not_built() {
    for (name, key) in [
        (
            "provider-capability-refresh",
            "provider_capabilities.refresh_enabled",
        ),
        ("code-index-maintenance", "code_index.enabled"),
    ] {
        let spec = group(name);
        let (publisher, active) = config_channel(config_epoch(1, &[(key, Value::Bool(false))]));
        let startup = active.borrow().clone();
        let scheduled_at_start = spec.native_first_run(&startup);
        publisher
            .reload(|| async { Ok::<_, ()>(config_epoch(2, &[(key, Value::Bool(true))])) })
            .await
            .expect("publish the next configuration");
        assert_eq!(scheduled_at_start, None, "{name} is absent at startup");
        let next_start = active.borrow().clone();
        assert_eq!(
            spec.native_first_run(&next_start),
            Some(spec.cadence.first_run),
            "{name} can be built at a later startup"
        );
    }
}

/// A family context over a serve pool that never connects: some cuts are active only with one.
fn family_with_serve_pool() -> FamilyContext {
    let pool = crate::native_pools::build_serve("postgresql://127.0.0.1:1/loop_list_fixture")
        .expect("build a lazy serve pool");
    let unconfigured = FamilyContext::unconfigured();
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    FamilyContext::new(ContextParts {
        publisher: unconfigured.publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: Some(Arc::new(pool)),
        config,
        home: "/unused".into(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions: Default::default(),
    })
}

#[test]
fn native_cuts_match_the_loop_list() {
    let list: Value = serde_json::from_str(LOOP_LIST).expect("the loop list parses");
    let groups = list["groups"].as_array().expect("the loop list has groups");
    let family = family_with_serve_pool();
    let context = NativeContext {
        database_url: "",
        home: Path::new("/unused"),
        fence: None,
        family: Some(&family),
        native_families: None,
        clock: None,
    };
    let mut failures = Vec::new();
    for entry in registered().filter(|entry| entry.family.is_some() || entry.cut.is_some()) {
        let key = format!("{}/{}", entry.group, entry.step);
        let key_parts = (entry.group, entry.step);
        let held_back = HELD_BACK.contains(&key_parts) || OBS_HELD_BACK.contains(&key_parts);
        // A generation-native job needs a ledger row if listed there or held for its cut.
        if entry.spec.is_some()
            && !held_back
            && !groups.iter().any(|group| group["group"] == entry.group)
        {
            continue;
        }
        let matching: Vec<_> = groups
            .iter()
            .filter(|group| group["group"] == entry.group)
            .flat_map(|group| group["segments"].as_array().into_iter().flatten())
            .flat_map(|segment| segment["steps"].as_array().into_iter().flatten())
            .filter(|step| step["step"] == entry.step)
            .collect();
        let [listed] = matching.as_slice() else {
            failures.push(format!(
                "{key}: expected one loop-list entry, found {}",
                matching.len()
            ));
            continue;
        };
        if listed["owner"].as_str().is_none_or(str::is_empty) {
            failures.push(format!("{key}: loop-list owner is missing"));
        }
        let ledger_cut = listed["cut"].as_str().filter(|id| !id.is_empty());
        if ledger_cut.is_none() {
            failures.push(format!("{key}: loop-list cut is missing"));
        }
        let Some(cut) = &entry.cut else {
            failures.push(format!("{key}: native entry has no cut"));
            continue;
        };
        if ledger_cut.is_some_and(|id| id != cut.id) {
            failures.push(format!(
                "{key}: native cut {:?} differs from loop-list cut {ledger_cut:?}",
                cut.id
            ));
        }
        let active = (cut.active)(cut.id, &context);
        if active == held_back {
            failures.push(format!(
                "{key}: predicate answers {active} for its declared cut {:?}",
                cut.id
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn loop_prompts_and_daemon_stop_orphans_have_dormant_native_entries() {
    let steps = ["loop-prompts", "daemon-stop-orphans"];
    let missing: Vec<_> = steps
        .iter()
        .filter(|&&step| {
            !registered().any(|entry| entry.group == "agent-monitor" && entry.step == step)
        })
        .collect();
    assert!(
        missing.is_empty(),
        "missing agent-monitor entries: {missing:?}"
    );

    let family = family_with_serve_pool();
    let context = NativeContext {
        database_url: "",
        home: Path::new("/unused"),
        fence: None,
        family: Some(&family),
        native_families: None,
        clock: None,
    };
    for step in steps {
        let mut entries =
            registered().filter(|entry| entry.group == "agent-monitor" && entry.step == step);
        let entry = entries
            .next()
            .unwrap_or_else(|| panic!("missing native entry for {step}"));
        assert!(
            entries.next().is_none(),
            "duplicate native entry for {step}"
        );
        assert_eq!(entry.family, Some("agents"), "{step}");
        assert!(
            entry.spec.is_none(),
            "{step} uses the existing monitor group"
        );
        let cut = entry
            .cut
            .as_ref()
            .expect("the step declares an activation cut");
        assert!(!(cut.active)(cut.id, &context), "{step} must stay dormant");
        assert!(
            (entry.construct)(&context).is_err(),
            "{step} requires a lease fence"
        );
    }
}

/// A step that does nothing: only its place in the group is under test.
struct Idle;

impl NativeStep for Idle {
    fn run(&self, _stop: NativeStop) -> NativeFuture {
        Box::pin(async {
            NativeOutcome {
                ok: true,
                error: None,
                next_delay: None,
                count: None,
            }
        })
    }
}

/// The dispatch lease renewal is registered once, held back, and refuses to exist without a
/// lease. Bound, it keeps its place in the group and the error rule of the step it replaces.
#[test]
fn the_dispatch_lease_renewal_is_dormant_and_keeps_its_place() {
    const GROUP: &str = "agent-monitor";
    const STEP: &str = "dispatch-mutex-refresh";
    let entries: Vec<_> = NATIVE_STEPS
        .iter()
        .filter(|entry| entry.group == GROUP && entry.step == STEP)
        .collect();
    let [entry] = entries.as_slice() else {
        panic!(
            "expected one dispatch lease renewal registration, found {}",
            entries.len()
        );
    };
    let family = family_with_serve_pool();
    let context = NativeContext {
        database_url: "",
        home: Path::new("/unused"),
        fence: None,
        family: Some(&family),
        native_families: None,
        clock: None,
    };
    let cut = entry.cut.as_ref().expect("the renewal has a cut");
    assert_eq!(entry.family, Some("agents"));
    assert!(entry.spec.is_none(), "it overlays the agent-monitor group");
    assert!(entry.cadence.is_none(), "the group owns the cadence");
    assert!(
        !(cut.active)(cut.id, &context),
        "the renewal remains dormant"
    );
    assert!(
        (entry.construct)(&context).is_err(),
        "a lease fence is required"
    );

    let step_names = |spec: &GroupSpec| -> Vec<String> {
        spec.segments
            .iter()
            .flat_map(|segment| match segment {
                SegmentSpec::Python { steps } => steps.clone(),
                SegmentSpec::Native { step, .. } => vec![step.clone()],
            })
            .collect()
    };
    let unbound = group(GROUP);
    let registry = Registry::new(vec![unbound.clone()]);
    registry
        .bind_native(STEP, Arc::new(Idle))
        .expect("the group has the step");
    let bound = registry.groups().remove(0);
    assert_eq!(step_names(&bound), step_names(&unbound));
    assert_eq!(bound.native_error_rule(STEP), Some((true, "monitor-pass")));
}

/// The parked run resume is registered once, held back, and refuses to exist without the spawn
/// slot. Bound, it keeps the error rule of the step it replaces.
#[test]
fn the_parked_run_resume_is_dormant_and_keeps_its_place() {
    const GROUP: &str = "agent-monitor";
    const STEP: &str = "parked-non-task-resume";
    let entries: Vec<_> = NATIVE_STEPS
        .iter()
        .filter(|entry| entry.group == GROUP && entry.step == STEP)
        .collect();
    let [entry] = entries.as_slice() else {
        panic!(
            "expected one parked run resume registration, found {}",
            entries.len()
        );
    };
    let family = family_with_serve_pool();
    let context = NativeContext {
        database_url: "",
        home: Path::new("/unused"),
        fence: None,
        family: Some(&family),
        native_families: None,
        clock: None,
    };
    let cut = entry.cut.as_ref().expect("the resume has a cut");
    assert_eq!(entry.family, Some("agents"));
    assert!(entry.spec.is_none(), "it overlays the agent-monitor group");
    assert!(entry.cadence.is_none(), "the group owns the cadence");
    assert!(
        !(cut.active)(cut.id, &context),
        "the resume remains dormant"
    );
    assert!(
        (entry.construct)(&context).is_err(),
        "the spawn slot is required"
    );

    let registry = Registry::new(vec![group(GROUP)]);
    registry
        .bind_native(STEP, Arc::new(Idle))
        .expect("the group has the step");
    let bound = registry.groups().remove(0);
    assert_eq!(
        bound.native_error_rule(STEP),
        Some((false, "resume-callback"))
    );
}

#[test]
#[cfg(unix)]
fn acknowledged_stale_sweep_has_one_dormant_fenced_constructor() {
    let entries: Vec<_> = registered()
        .filter(|entry| entry.group == "agent-monitor" && entry.step == "acknowledged-stale-sweep")
        .collect();
    let [entry] = entries.as_slice() else {
        panic!(
            "expected one acknowledged-stale sweep registration, found {}",
            entries.len()
        );
    };
    let family = family_with_serve_pool();
    let context = NativeContext {
        database_url: "",
        home: Path::new("/unused"),
        fence: None,
        family: Some(&family),
        native_families: None,
        clock: None,
    };
    let cut = entry.cut.as_ref().expect("the sweep has a cut");

    assert_eq!(entry.family, Some("agents"));
    assert!(
        entry.spec.is_none(),
        "the sweep overlays the agent-monitor group"
    );
    assert!(
        entry.cadence.is_none(),
        "the group owns its existing cadence"
    );
    assert!(!(cut.active)(cut.id, &context), "the sweep remains dormant");
    assert!(
        (entry.construct)(&context).is_err(),
        "a lease fence is required"
    );
}

/// RED 5139 item 4: the sweep's loop-list entry carries the remote reconcile as the worker op
/// the native step calls after each pass, and the embedded NODEHUB entry is gone (#26965 A1).
#[test]
fn the_sweep_entry_names_the_remote_reconcile_op() {
    let list: Value = serde_json::from_str(LOOP_LIST).expect("the loop list parses");
    let matching: Vec<_> = list["groups"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|group| group["group"] == "agent-monitor")
        .flat_map(|group| group["segments"].as_array().into_iter().flatten())
        .flat_map(|segment| segment["steps"].as_array().into_iter().flatten())
        .filter(|step| step["step"] == crate::periodic::unhealthy_agents::STEP)
        .collect();
    let [entry] = matching.as_slice() else {
        panic!("expected one sweep entry, found {}", matching.len());
    };

    assert!(entry.get("embedded").is_none(), "no embedded entry remains");
    assert_eq!(
        entry["worker_op"].as_str(),
        Some(crate::periodic::unhealthy_agents::RECONCILE_OP)
    );
}
