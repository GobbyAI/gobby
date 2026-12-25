//! The static table against the loop list it is written from.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gobby_core::family::{ConfigEpoch, ContextParts, FamilyContext, config_channel};
use serde_json::Value;

use super::{groups, python_rule};
use crate::periodic::natives::{NATIVE_STEPS, NativeContext};
use crate::periodic::registry::{GroupSpec, SegmentSpec};

const LOOP_LIST: &str = include_str!("../../../../../tests/contracts/periodic/loop_list.json");

/// The steps, by group and name, that are registered and held back: each predicate refuses its
/// own cut. Whoever activates one removes it.
const HELD_BACK: &[(&str, &str)] = &[
    ("agent-monitor", "terminal-run-sessions"),
    #[cfg(unix)]
    ("agent-monitor", "acknowledged-stale-sweep"),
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
        Some("delay") => cadence["first_run_ms"].as_u64().unwrap_or(u64::MAX),
        // The worker's schedule supplies a deterministic offset; the table carries zero.
        _ => 0,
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
        spec.cadence.first_run,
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
fn table_equals_the_loop_list() {
    let list: Value = serde_json::from_str(LOOP_LIST).expect("the loop list parses");
    let expected: Vec<Shape> = list["groups"]
        .as_array()
        .expect("the loop list has groups")
        .iter()
        .map(listed)
        .collect();
    let actual: Vec<Shape> = groups().iter().map(tabled).collect();
    assert_eq!(
        actual.len(),
        expected.len(),
        "one table row per loop-list group"
    );
    for (actual, expected) in actual.iter().zip(&expected) {
        assert_eq!(actual, expected, "the table row equals its loop-list group");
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
    for entry in NATIVE_STEPS
        .iter()
        .filter(|entry| entry.family.is_some() || entry.cut.is_some())
    {
        let key = format!("{}/{}", entry.group, entry.step);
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
        if active == HELD_BACK.contains(&(entry.group, entry.step)) {
            failures.push(format!(
                "{key}: predicate answers {active} for its declared cut {:?}",
                cut.id
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
#[cfg(unix)]
fn acknowledged_stale_sweep_has_one_dormant_fenced_constructor() {
    let entries: Vec<_> = NATIVE_STEPS
        .iter()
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
