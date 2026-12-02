//! The static table against the loop list it is written from.

use std::time::Duration;

use serde_json::Value;

use super::groups;
use crate::periodic::registry::{GroupSpec, SegmentSpec};

const LOOP_LIST: &str = include_str!("../../../../../tests/contracts/periodic/loop_list.json");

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
/// slots, hub only, and segments as (native step and skip rule) or Python steps.
type Shape = (
    String,
    Duration,
    Duration,
    Option<Duration>,
    Vec<String>,
    Option<Vec<String>>,
    bool,
    Vec<(Option<(String, bool)>, Vec<String>)>,
);

/// Whether a failure of `step` ends the iteration. A listed skip ends only the later steps of
/// the step's own error scope, so it ends the iteration only when every later step shares it.
fn ends_iteration(steps: &[&Value], step: &Value) -> bool {
    let at = steps
        .iter()
        .position(|listed| *listed == step)
        .expect("the step is in its group");
    step["skip_rest_on_error"].as_bool().unwrap_or(false)
        && steps[at + 1..]
            .iter()
            .all(|later| later["error_scope"] == step["error_scope"])
}

fn listed(group: &Value) -> Shape {
    let cadence = &group["cadence"];
    let first_run = match cadence["first_run"].as_str() {
        Some("delay") => cadence["first_run_ms"].as_u64().unwrap_or(u64::MAX),
        // The worker's schedule supplies a deterministic offset; the table carries zero.
        _ => 0,
    };
    let gates = &group["gates"];
    let all_steps: Vec<&Value> = group["segments"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|segment| segment["steps"].as_array().into_iter().flatten())
        .collect();
    let segments = group["segments"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|segment| {
            let steps = segment["steps"].as_array().cloned().unwrap_or_default();
            let names = steps
                .iter()
                .filter_map(|step| step["step"].as_str().map(str::to_owned))
                .collect::<Vec<_>>();
            if segment["kind"] == "native" {
                let step = &steps[0];
                let native = (
                    step["step"].as_str().unwrap_or_default().to_owned(),
                    ends_iteration(&all_steps, step),
                );
                (Some(native), Vec::new())
            } else {
                (None, names)
            }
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
            .map(|segment| match segment {
                SegmentSpec::Python { steps } => (None, steps.clone()),
                SegmentSpec::Native {
                    step,
                    skip_rest_on_error,
                } => (Some((step.clone(), *skip_rest_on_error)), Vec::new()),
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
