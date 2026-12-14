//! The stuck detector's tool-loop verdict, mirroring `tests/autonomous/test_autonomous.py`.

use chrono::{DateTime, TimeZone, Utc};
use gobby_agents::stuck::{ToolLoop, tool_loop};
use gobby_sessions::progress::{ProgressEvent, classify_tool_call, classify_tool_start};
use serde_json::{Value, json};

fn at() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 14, 9, 0, 0).unwrap()
}

fn call(tool: &str, args: Value) -> ProgressEvent {
    classify_tool_call(tool, &args, &json!({}), at())
}

fn start(tool: &str, args: Value) -> ProgressEvent {
    classify_tool_start(tool, &args, at())
}

/// The events as `recent_events` returns them: newest first.
fn newest_first(mut oldest_first: Vec<ProgressEvent>) -> Vec<ProgressEvent> {
    oldest_first.reverse();
    oldest_first
}

#[test]
fn passive_waits_reaching_threshold_trip_a_passive_loop() {
    let events = newest_first((0..5).map(|_| call("wait", json!({}))).collect());

    assert_eq!(
        tool_loop(&events, 5),
        Some(ToolLoop {
            tool_pattern: "wait".to_owned(),
            call_count: 5,
            threshold: 5,
            passive_wait: true,
        })
    );
}

#[test]
fn active_call_breaks_the_passive_streak() {
    let mut oldest_first: Vec<_> = (0..3).map(|_| call("wait", json!({}))).collect();
    oldest_first.push(call("Read", json!({"file_path": "x"})));
    oldest_first.extend((0..3).map(|_| call("wait", json!({}))));

    assert_eq!(tool_loop(&newest_first(oldest_first), 4), None);
}

#[test]
fn start_and_completion_pair_counts_once() {
    let args = json!({"server_name": "server", "tool_name": "tool"});
    let oldest_first = (0..3)
        .flat_map(|_| {
            [
                start("mcp__gobby__get_tool_schema", args.clone()),
                call("mcp__gobby__get_tool_schema", args.clone()),
            ]
        })
        .collect();

    assert_eq!(tool_loop(&newest_first(oldest_first), 5), None);
}

#[test]
fn five_paired_repeats_report_five_not_ten() {
    let args = json!({"file_path": "/same/file.py"});
    let oldest_first: Vec<_> = (0..5)
        .flat_map(|_| [start("Read", args.clone()), call("Read", args.clone())])
        .collect();
    let fingerprint = oldest_first[0].details["tool_args_fingerprint"]
        .as_str()
        .unwrap()
        .to_owned();

    assert_eq!(
        tool_loop(&newest_first(oldest_first), 5),
        Some(ToolLoop {
            tool_pattern: format!("Read:['file_path']:{fingerprint}"),
            call_count: 5,
            threshold: 5,
            passive_wait: false,
        })
    );
}

#[test]
fn in_flight_starts_without_completion_count_once_each() {
    let args = json!({"command": "echo same"});
    let oldest_first = (0..5).map(|_| start("Bash", args.clone())).collect();

    let found = tool_loop(&newest_first(oldest_first), 5);

    assert_eq!(found.map(|found| found.call_count), Some(5));
}

/// The pattern five identical `Read` calls with the one argument `key` report, and the
/// fingerprint the classifier gave that argument.
fn reported_pattern(key: &str) -> (String, String) {
    let oldest_first: Vec<_> = (0..5).map(|_| call("Read", json!({ key: "v" }))).collect();
    let fingerprint = oldest_first[0].details["tool_args_fingerprint"]
        .as_str()
        .unwrap()
        .to_owned();
    let found = tool_loop(&newest_first(oldest_first), 5).unwrap();
    (found.tool_pattern, fingerprint)
}

#[test]
fn arg_keys_print_as_python_repr_escapes_them() {
    for (key, repr) in [
        ("it's", r#""it's""#),
        (r#"a"b"#, r#"'a"b'"#),
        (r#"a'b"c"#, r#"'a\'b"c'"#),
        (r"a\b", r"'a\\b'"),
        ("a\nb", r"'a\nb'"),
        ("a\u{1}b", r"'a\x01b'"),
    ] {
        let (pattern, fingerprint) = reported_pattern(key);

        assert_eq!(
            pattern,
            format!("Read:[{repr}]:{fingerprint}"),
            "key {key:?}"
        );
    }
}
