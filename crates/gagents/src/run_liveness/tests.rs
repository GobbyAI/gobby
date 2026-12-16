use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use serde_json::{Map, Value, json};

use super::{LivenessInputs, insert_liveness};

/// A running run whose child last moved long ago and has one tool open since `started`.
fn stalled_unless_tool(started: &str, now: DateTime<Utc>) -> Value {
    let mut listed = Map::new();
    let inputs = LivenessInputs {
        status: Some("running"),
        child_status: Some("active".into()),
        child_activity: Some(Utc.with_ymd_and_hms(2026, 1, 1, 12, 5, 0).unwrap()),
        lifecycle: Some(json!({"turn_lifecycle": {"open_tools": [["tool-1", started]]}})),
        coordination_wait: false,
        parent_wait: false,
        agent_wait: false,
        started_at: Some(Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap()),
        completed_at: None,
    };
    insert_liveness(&mut listed, inputs, now);
    listed["stall_suspected"].clone()
}

#[test]
fn a_recent_open_tool_in_a_legacy_naive_form_hides_a_stall_like_the_canonical_form() {
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
    let started = now - TimeDelta::minutes(1);
    let canonical = started.to_rfc3339();
    let spaced = started.format("%Y-%m-%d %H:%M:%S%.6f").to_string();
    let minutes = started.format("%Y-%m-%d %H:%M").to_string();
    for form in [canonical, spaced, minutes] {
        assert_eq!(stalled_unless_tool(&form, now), json!(false), "{form}");
    }
}

#[test]
fn an_unparseable_open_tool_start_is_skipped_and_the_stall_stands() {
    let now = Utc.with_ymd_and_hms(2026, 6, 1, 12, 0, 0).unwrap();
    assert_eq!(stalled_unless_tool("not a time", now), json!(true));
}
