//! External rule effects the native pass produces without executing them
//! (workflows/engine/effects.py:127-254).

use serde_json::{Map, Value, json};

#[path = "support/rule_cases.rs"]
#[allow(dead_code)]
mod rule_cases;
use rule_cases::*;

const OBSERVATIONS: &str = "_observations";

fn variables(pairs: Value) -> Map<String, Value> {
    pairs.as_object().cloned().unwrap_or_default()
}

fn tool_input(tool: &str) -> Map<String, Value> {
    Map::from_iter([("tool_name".into(), json!(tool))])
}

fn mcp_calls(result: &PassResult) -> Option<&Value> {
    result.response.metadata.get("mcp_calls")
}

#[tokio::test]
async fn deferred_mcp_calls_render_top_level_arguments_in_rule_and_effect_order() {
    let first = row(
        1,
        "fixture-first",
        10,
        None,
        json!({"event": "before_tool", "effects": [
            {"type": "mcp_call", "server": "fixture-server", "tool": "fixture-alpha",
             "arguments": {
                 "query": "seen {{ variables.fixture_value }}",
                 "limit": 3,
                 "nested": {"keep": "{{ variables.fixture_value }}"}
             },
             "inject_result": true, "block_on_failure": true, "timeout_seconds": 2.5},
            {"type": "mcp_call", "server": "fixture-server", "tool": "fixture-skipped",
             "when": "False"},
            {"type": "mcp_call", "server": "fixture-server", "tool": "fixture-other-tool",
             "tools": ["fixture-other"]},
            {"type": "mcp_call", "server": "fixture-server", "tool": "fixture-beta",
             "background": true, "block_on_success": true}
        ]}),
    );
    let second = row(
        2,
        "fixture-second",
        20,
        None,
        json!({"event": "before_tool", "effects": [
            {"type": "mcp_call", "server": "fixture-later", "tool": "fixture-gamma"}
        ]}),
    );
    let mut repo = Repository::new(vec![second, first]);
    let input = PassInput {
        data: tool_input("fixture-tool"),
        variables: variables(json!({"fixture_value": "alpha"})),
        ..PassInput::default()
    };
    let result = subject().evaluate(&mut repo, &input).await.unwrap();

    assert_eq!(
        mcp_calls(&result),
        Some(&json!([
            {"server": "fixture-server", "tool": "fixture-alpha",
             "arguments": {
                 "query": "seen alpha",
                 "limit": 3,
                 "nested": {"keep": "{{ variables.fixture_value }}"}
             },
             "background": false, "inject_result": true,
             "block_on_failure": true, "block_on_success": false,
             "timeout_seconds": 2.5},
            {"server": "fixture-server", "tool": "fixture-beta", "arguments": {},
             "background": true, "inject_result": false,
             "block_on_failure": false, "block_on_success": true},
            {"server": "fixture-later", "tool": "fixture-gamma", "arguments": {},
             "background": false, "inject_result": false,
             "block_on_failure": false, "block_on_success": false}
        ]))
    );
    assert!(result.eager_changes.is_empty());
    assert!(result.response.context.is_none());
}

#[tokio::test]
async fn deferred_mcp_calls_survive_a_block_and_later_rules_add_none() {
    let blocking = row(
        1,
        "fixture-blocking",
        10,
        None,
        json!({"event": "before_tool", "effects": [
            {"type": "block", "reason": "Fixture denial"},
            {"type": "mcp_call", "server": "fixture-server", "tool": "fixture-sibling"}
        ]}),
    );
    let later = row(
        2,
        "fixture-later",
        20,
        None,
        json!({"event": "before_tool", "effects": [
            {"type": "mcp_call", "server": "fixture-server", "tool": "fixture-suppressed"},
            {"type": "observe", "message": "suppressed"}
        ]}),
    );
    let mut repo = Repository::new(vec![blocking, later]);
    let result = subject()
        .evaluate(&mut repo, &PassInput::default())
        .await
        .unwrap();

    assert_eq!(result.outcome, Outcome::Block);
    assert_eq!(
        mcp_calls(&result),
        Some(&json!([
            {"server": "fixture-server", "tool": "fixture-sibling", "arguments": {},
             "background": false, "inject_result": false,
             "block_on_failure": false, "block_on_success": false}
        ]))
    );
    assert!(!result.eager_changes.contains_key(OBSERVATIONS));
}

#[tokio::test]
async fn observe_appends_rendered_entries_and_keeps_the_newest_twenty() {
    let earlier: Vec<Value> = (0..20)
        .map(|index| json!({"category": "fixture-old", "message": format!("old {index}")}))
        .collect();
    let mut repo = Repository::new(vec![row(
        1,
        "fixture-observer",
        10,
        None,
        json!({"event": "before_tool", "effects": [
            {"type": "observe", "category": "fixture-category",
             "message": "seen {{ variables.fixture_value }}"},
            {"type": "observe", "when": "False", "message": "skipped"},
            {"type": "observe"}
        ]}),
    )]);
    let input = PassInput {
        variables: variables(json!({"fixture_value": "alpha", OBSERVATIONS: earlier})),
        ..PassInput::default()
    };
    let before = chrono::Utc::now();
    let result = subject().evaluate(&mut repo, &input).await.unwrap();
    let after = chrono::Utc::now();

    let log = result
        .eager_changes
        .get(OBSERVATIONS)
        .and_then(Value::as_array)
        .expect("the observations log is written");
    assert_eq!(log.len(), 20);
    assert_eq!(log[0], earlier[2]);
    assert_eq!(log[17], earlier[19]);
    for (entry, category, message) in [
        (&log[18], "fixture-category", "seen alpha"),
        (&log[19], "general", ""),
    ] {
        assert_eq!(entry["category"], json!(category));
        assert_eq!(entry["message"], json!(message));
        assert_eq!(entry["rule"], json!("fixture-observer"));
        let stamp = entry["timestamp"].as_str().expect("an ISO timestamp");
        let stamp = chrono::DateTime::parse_from_rfc3339(stamp).expect("an RFC 3339 timestamp");
        assert!(stamp.offset().local_minus_utc() == 0, "{stamp} is UTC");
        assert!(
            before <= stamp && stamp <= after,
            "{stamp} is the pass time"
        );
    }
    assert!(mcp_calls(&result).is_none());
}

#[tokio::test]
async fn observe_starts_a_fresh_log_over_a_malformed_value() {
    let mut repo = Repository::new(vec![row(
        1,
        "fixture-observer",
        10,
        None,
        json!({"event": "before_tool", "effects": [
            {"type": "observe", "category": "fixture-category", "message": "first"}
        ]}),
    )]);
    let input = PassInput {
        variables: variables(json!({OBSERVATIONS: "not a log"})),
        ..PassInput::default()
    };
    let result = subject().evaluate(&mut repo, &input).await.unwrap();

    let log = result
        .eager_changes
        .get(OBSERVATIONS)
        .and_then(Value::as_array)
        .expect("the observations log is written");
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["message"], json!("first"));
    assert_eq!(log[0]["category"], json!("fixture-category"));
}
