//! The pipeline-direct branch of retry accounting (core.py:427-431; event_utils.py:81-87). With a
//! recorded block, a before-tool gobby `call_tool` from a pipeline session resets the retry count
//! and clears the recovery state instead of comparing or charging, whatever tool was blocked. The
//! admitted event source decides; a payload field naming a source does not. Synthetic data only.

#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/lifecycle_fixtures.rs"]
pub mod lifecycle_fixtures;
#[path = "support/lifecycle_rewrite.rs"]
pub mod lifecycle_rewrite;

use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use lifecycle_fixtures::{ScriptedPass, hook, run_case};
use lifecycle_rewrite::{Seams, object, subject};
use serde_json::{Map, Value, json};

const CALL_TOOL_NAMES: [&str; 4] = [
    "mcp__gobby__call_tool",
    "mcp_gobby_call_tool",
    "gobby__call_tool",
    "call_tool",
];

fn before_tool(source: SessionSource, data: Value) -> HookEvent {
    let mut event = hook(HookEventType::BeforeTool);
    event.source = source;
    event.data = object(data);
    event
}

fn tool(source: SessionSource, name: &str) -> HookEvent {
    before_tool(
        source,
        json!({"tool_name": name, "tool_input": {"fixture": "input"}}),
    )
}

/// A flat block scope: the last block was `last`, charged `count` times.
fn blocked(last: &str, count: i64) -> Map<String, Value> {
    object(json!({
        "_last_blocked_tool": last,
        "_last_blocked_rule_name": "fixture-rule",
        "_last_blocked_reason": "fixture reason",
        "_last_blocked_recovery_conditions": ["variables['fixture_never']"],
        "consecutive_tool_blocks": count,
    }))
}

/// The variables the rule pass saw: the pass still runs after retry accounting.
async fn pass_variables(event: &HookEvent, variables: &Map<String, Value>) -> Map<String, Value> {
    let lifecycle = subject(Seams::default());
    let mut pass = ScriptedPass::default();
    run_case(&lifecycle, event, variables, &mut pass)
        .await
        .expect("completed fixture event");
    assert_eq!(pass.reads.len(), 1, "the rule pass still runs");
    pass.reads.remove(0).variables
}

/// The count reset and the cleared recovery state (blocked_tool_recovery.py:208-214).
fn assert_reset(scope: &Map<String, Value>, case: &str) {
    for (key, value) in [
        ("consecutive_tool_blocks", json!(0)),
        ("_last_blocked_tool", json!("")),
        ("_last_blocked_rule_name", json!("")),
        ("_last_blocked_reason", json!("")),
        ("_last_blocked_recovery_conditions", json!([])),
        ("_last_blocked_batch_counted", json!(false)),
    ] {
        assert_eq!(scope.get(key), Some(&value), "{case}: {key}");
    }
}

/// The ordinary charge of a repeat: the count grows and the recorded block stays.
fn assert_charged(seen: &Map<String, Value>, last: &str, count: i64, case: &str) {
    assert_eq!(
        seen.get("consecutive_tool_blocks"),
        Some(&json!(count)),
        "{case}"
    );
    assert_eq!(seen.get("_last_blocked_tool"), Some(&json!(last)), "{case}");
    assert_eq!(
        seen.get("_last_blocked_reason"),
        Some(&json!("fixture reason")),
        "{case}"
    );
}

/// A pipeline call_tool repeating the blocked call_tool is reset, not charged.
#[tokio::test]
async fn a_pipeline_call_tool_repeat_resets_instead_of_charging() {
    for name in CALL_TOOL_NAMES {
        let seen = pass_variables(&tool(SessionSource::Pipeline, name), &blocked(name, 2)).await;
        assert_reset(&seen, name);
    }
}

/// After any other blocked tool, a pipeline call_tool also clears the recorded block, where a
/// different tool would only reset the count.
#[tokio::test]
async fn a_pipeline_call_tool_after_another_block_clears_it() {
    for name in CALL_TOOL_NAMES {
        let seen = pass_variables(&tool(SessionSource::Pipeline, name), &blocked("Bash", 2)).await;
        assert_reset(&seen, name);
    }
}

/// The reset works on the agent's own block scope and leaves the session-level one alone.
#[tokio::test]
async fn the_reset_reads_the_agent_block_scope() {
    let variables = object(json!({
        "consecutive_tool_blocks": 3,
        "_last_blocked_tool": "Bash",
        "_last_blocked_scopes": {"fixture-agent": blocked("mcp__gobby__call_tool", 1)},
    }));
    let event = before_tool(
        SessionSource::Pipeline,
        json!({
            "tool_name": "mcp__gobby__call_tool",
            "tool_input": {"fixture": "input"},
            "agent_id": "fixture-agent",
        }),
    );
    let seen = pass_variables(&event, &variables).await;
    let own = seen["_last_blocked_scopes"]["fixture-agent"]
        .as_object()
        .expect("fixture block scope");
    assert_reset(own, "agent scope");
    assert_eq!(seen.get("consecutive_tool_blocks"), Some(&json!(3)));
    assert_eq!(seen.get("_last_blocked_tool"), Some(&json!("Bash")));
}

/// Control: a pipeline repeat of an ordinary tool is still charged.
#[tokio::test]
async fn a_pipeline_repeat_of_another_tool_is_still_charged() {
    let seen = pass_variables(&tool(SessionSource::Pipeline, "Bash"), &blocked("Bash", 1)).await;
    assert_charged(&seen, "Bash", 2, "pipeline Bash");
}

/// Control: a call_tool repeat from any other source is still charged.
#[tokio::test]
async fn a_call_tool_repeat_from_another_source_is_still_charged() {
    for source in [
        SessionSource::Codex,
        SessionSource::Claude,
        SessionSource::Grok,
    ] {
        let name = "mcp__gobby__call_tool";
        let seen = pass_variables(&tool(source, name), &blocked(name, 1)).await;
        assert_charged(&seen, name, 2, &format!("{source:?}"));
    }
}

/// Control: a payload field naming the pipeline source grants nothing; the admitted source
/// decides.
#[tokio::test]
async fn a_payload_source_claim_is_not_the_event_source() {
    let name = "mcp__gobby__call_tool";
    let event = before_tool(
        SessionSource::Codex,
        json!({
            "tool_name": name,
            "tool_input": {"fixture": "input"},
            "source": "pipeline",
            "session_source": "pipeline",
        }),
    );
    let seen = pass_variables(&event, &blocked(name, 1)).await;
    assert_charged(&seen, name, 2, "payload source claim");
}

/// Control: without a recorded block there is nothing to reset.
#[tokio::test]
async fn no_recorded_block_writes_nothing() {
    let seen = pass_variables(
        &tool(SessionSource::Pipeline, "mcp__gobby__call_tool"),
        &Map::new(),
    )
    .await;
    assert_eq!(seen.get("consecutive_tool_blocks"), None);
    assert_eq!(seen.get("_last_blocked_tool"), None);
}
