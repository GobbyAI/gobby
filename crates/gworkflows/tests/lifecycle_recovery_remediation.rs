//! Blocked-tool recovery remediation at retry accounting (core.py:427-447;
//! blocked_tool_recovery.py:208-234). A stored recovery condition that holds for the repeated
//! tool resets the retry count and clears the recovery state instead of charging. Conditions see
//! exactly `event` (the tool data) and `variables` (the block scope), with no functions.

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

const FIX: &str = "event['tool_input']['command'] == 'fixture-fix'";

fn before_tool(source: SessionSource, data: Value) -> HookEvent {
    let mut event = hook(HookEventType::BeforeTool);
    event.source = source;
    event.data = object(data);
    event
}

fn bash(source: SessionSource, command: &str) -> HookEvent {
    before_tool(
        source,
        json!({"tool_name": "Bash", "tool_input": {"command": command}}),
    )
}

/// A flat block scope: the last block was Bash, charged `count` times, with `conditions`.
fn blocked(count: i64, conditions: Value) -> Map<String, Value> {
    object(json!({
        "_last_blocked_tool": "Bash",
        "_last_blocked_rule_name": "fixture-rule",
        "_last_blocked_reason": "fixture reason",
        "_last_blocked_recovery_conditions": conditions,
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
    assert_eq!(pass.reads.len(), 1, "policy enforcement still runs");
    pass.reads.remove(0).variables
}

/// The cleared recovery state with the count reset (blocked_tool_recovery.py:208-214).
fn assert_remediated(scope: &Map<String, Value>) {
    for (key, value) in [
        ("consecutive_tool_blocks", json!(0)),
        ("_last_blocked_tool", json!("")),
        ("_last_blocked_rule_name", json!("")),
        ("_last_blocked_reason", json!("")),
        ("_last_blocked_recovery_conditions", json!([])),
        ("_last_blocked_batch_counted", json!(false)),
    ] {
        assert_eq!(scope.get(key), Some(&value), "{key}");
    }
}

fn scope<'a>(variables: &'a Map<String, Value>, agent: &str) -> &'a Map<String, Value> {
    variables["_last_blocked_scopes"][agent]
        .as_object()
        .expect("fixture block scope")
}

#[tokio::test]
async fn a_holding_condition_clears_recovery_instead_of_charging() {
    let seen = pass_variables(
        &bash(SessionSource::Claude, "fixture-fix"),
        &blocked(2, json!([FIX])),
    )
    .await;
    assert_remediated(&seen);
}

#[tokio::test]
async fn conditions_read_flat_variables_without_an_agent_context() {
    let mut variables = blocked(1, json!(["variables['fixture_ready'] == 'yes'"]));
    variables.insert("fixture_ready".into(), json!("yes"));
    let seen = pass_variables(&bash(SessionSource::Codex, "fixture"), &variables).await;
    assert_remediated(&seen);
}

#[tokio::test]
async fn conditions_read_only_the_agent_block_scope() {
    let conditions = json!(["variables['fixture_ready'] == 'yes'"]);
    let data = json!({
        "tool_name": "Bash",
        "tool_input": {"command": "fixture"},
        "agent_id": "fixture-agent",
    });
    let scoped = |flat: &str, own: Option<&str>| {
        let mut scope = blocked(1, conditions.clone());
        if let Some(own) = own {
            scope.insert("fixture_ready".into(), json!(own));
        }
        object(json!({
            "fixture_ready": flat,
            "_last_blocked_scopes": {"fixture-agent": scope},
        }))
    };

    // The session-level value is not the agent's block scope.
    let seen = pass_variables(
        &before_tool(SessionSource::Codex, data.clone()),
        &scoped("yes", None),
    )
    .await;
    let own = scope(&seen, "fixture-agent");
    assert_eq!(own.get("consecutive_tool_blocks"), Some(&json!(2)));
    assert_eq!(own.get("_last_blocked_tool"), Some(&json!("Bash")));

    // The agent's own value holds, whatever the session-level one says.
    let seen = pass_variables(
        &before_tool(SessionSource::Codex, data),
        &scoped("no", Some("yes")),
    )
    .await;
    assert_remediated(scope(&seen, "fixture-agent"));
    assert_eq!(seen.get("fixture_ready"), Some(&json!("no")));
}

#[tokio::test]
async fn malformed_entries_are_skipped_before_a_holding_one() {
    let conditions = json!([
        7,
        null,
        {"when": FIX},
        "event[",
        "event['missing_key'] == 1",
        "variables['missing_key']",
        "fixture_helper() or True",
        "len(event) > 0",
        FIX,
    ]);
    let seen = pass_variables(
        &bash(SessionSource::Codex, "fixture-fix"),
        &blocked(1, conditions),
    )
    .await;
    assert_remediated(&seen);
}

#[tokio::test]
async fn conditions_that_never_hold_keep_the_charge() {
    let shapes = [
        None,
        Some(json!(FIX)),
        Some(json!({"0": FIX})),
        Some(json!([])),
        Some(json!([42, null, ["nested"]])),
        Some(json!(["event["])),
        Some(json!(["event['missing_key'] == 1"])),
        Some(json!(["fixture_helper() or True"])),
        Some(json!(["len(event) > 0"])),
        Some(json!(["event['tool_input']['command'] == 'other'"])),
        Some(json!(["event['tool_name'] == 'Read'"])),
    ];
    for shape in shapes {
        let mut variables = blocked(1, json!([]));
        match &shape {
            Some(conditions) => {
                variables.insert(
                    "_last_blocked_recovery_conditions".into(),
                    conditions.clone(),
                );
            }
            None => {
                variables.remove("_last_blocked_recovery_conditions");
            }
        }
        let seen = pass_variables(&bash(SessionSource::Codex, "fixture-fix"), &variables).await;
        assert_eq!(
            seen.get("consecutive_tool_blocks"),
            Some(&json!(2)),
            "{shape:?}"
        );
        assert_eq!(
            seen.get("_last_blocked_tool"),
            Some(&json!("Bash")),
            "{shape:?}"
        );
    }
}

// Documented difference (lead ruling, #26431): Python checks a function name only when it
// reaches the call, so `True or f()` holds there. Native admission refuses any function call in
// a recovery condition, so the whole condition never holds and the retry is charged. A valid
// entry after it still holds.
#[tokio::test]
async fn any_function_call_refuses_the_whole_condition() {
    let short_circuit = json!(["True or fixture_helper()"]);
    let seen = pass_variables(
        &bash(SessionSource::Codex, "fixture-fix"),
        &blocked(1, short_circuit),
    )
    .await;
    assert_eq!(seen.get("consecutive_tool_blocks"), Some(&json!(2)));
    assert_eq!(seen.get("_last_blocked_tool"), Some(&json!("Bash")));

    let seen = pass_variables(
        &bash(SessionSource::Codex, "fixture-fix"),
        &blocked(1, json!(["True or fixture_helper()", FIX])),
    )
    .await;
    assert_remediated(&seen);
}

#[tokio::test]
async fn a_counted_batch_still_takes_a_remediation() {
    let mut counted = blocked(2, json!([FIX]));
    counted.insert("_last_blocked_batch_counted".into(), json!(true));

    // A sibling denial in the counted batch is not charged again.
    let seen = pass_variables(&bash(SessionSource::Claude, "fixture"), &counted).await;
    assert_eq!(seen.get("consecutive_tool_blocks"), Some(&json!(2)));
    assert_eq!(seen.get("_last_blocked_batch_counted"), Some(&json!(true)));

    // A remediation inside the same batch resets the count and reopens the batch.
    let seen = pass_variables(&bash(SessionSource::Claude, "fixture-fix"), &counted).await;
    assert_remediated(&seen);
}

#[tokio::test]
async fn a_different_tool_only_resets_the_count() {
    let seen = pass_variables(
        &before_tool(
            SessionSource::Claude,
            json!({"tool_name": "Read", "tool_input": {"file_path": "fixture/notes.txt"}}),
        ),
        &blocked(2, json!(["True"])),
    )
    .await;
    assert_eq!(seen.get("consecutive_tool_blocks"), Some(&json!(0)));
    assert_eq!(seen.get("_last_blocked_tool"), Some(&json!("Bash")));
    assert_eq!(
        seen.get("_last_blocked_recovery_conditions"),
        Some(&json!(["True"]))
    );
}
