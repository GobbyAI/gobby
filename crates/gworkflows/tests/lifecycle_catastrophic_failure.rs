//! The Python AfterTool catastrophic failure latch and its existing Stop consumer.

#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/lifecycle_fixtures.rs"]
pub mod lifecycle_fixtures;
#[path = "support/lifecycle_rewrite.rs"]
pub mod lifecycle_rewrite;

use gobby_workflows::engine::driver::DriverOutcome;
use gobby_workflows::event::{HookDecision, HookEventType};
use lifecycle_fixtures::{NoteGate, ScriptedPass, hook, run_case};
use lifecycle_rewrite::{Seams, object, subject};
use serde_json::{Map, Value, json};

const FORCE_ALLOW_STOP: &str = "force_allow_stop";
const CLAIM_REASON: &str = "Fixture task policy still requires work";

async fn after_tool(failed: Option<bool>, output: Value) -> DriverOutcome {
    let mut event = hook(HookEventType::AfterTool);
    event.data = object(json!({"tool_name": "FixtureTool", "tool_output": output}));
    if let Some(failed) = failed {
        event.metadata.insert("is_failure".into(), json!(failed));
    }
    run_case(
        &subject(Seams::default()),
        &event,
        &Map::new(),
        &mut ScriptedPass::default(),
    )
    .await
    .expect("evaluate AfterTool fixture")
}

async fn stop(variables: &Map<String, Value>) -> DriverOutcome {
    let mut pass = ScriptedPass {
        gates: vec![NoteGate {
            name: "fixture-task-policy".into(),
            reason: CLAIM_REASON.into(),
        }],
        ..Default::default()
    };
    run_case(
        &subject(Seams::default()),
        &hook(HookEventType::Stop),
        variables,
        &mut pass,
    )
    .await
    .expect("evaluate Stop fixture")
}

#[tokio::test]
async fn failed_after_tool_arms_stop_recovery_for_python_phrases() {
    let outputs = [
        json!("Out of usage for this fixture"),
        json!("fixture RATE LIMIT reached"),
        json!("fixture quota exceeded"),
        json!("fixture billing error"),
        json!({"fixture": ["ACCOUNT SUSPENDED"]}),
    ];
    for output in outputs {
        let result = after_tool(Some(true), output).await;
        assert_eq!(result.response.decision, HookDecision::Allow);
        assert_eq!(
            result.eager_changes.get("tool_block_pending"),
            Some(&json!(true))
        );
        assert_eq!(
            result.eager_changes.get(FORCE_ALLOW_STOP),
            Some(&json!(true))
        );
    }
}

#[tokio::test]
async fn unclaimed_stop_consumes_after_tool_recovery_once() {
    let failure = after_tool(Some(true), json!("fixture quota exceeded")).await;
    let mut variables = failure.eager_changes;
    let first_stop = stop(&variables).await;

    assert_eq!(first_stop.response.decision, HookDecision::Allow);
    assert_eq!(first_stop.response.reason, None);
    assert_eq!(
        first_stop.eager_changes.get(FORCE_ALLOW_STOP),
        Some(&json!(false))
    );

    variables.extend(first_stop.eager_changes);
    let second_stop = stop(&variables).await;
    assert_eq!(second_stop.response.decision, HookDecision::Block);
}

#[tokio::test]
async fn succeeded_unknown_and_ordinary_failures_do_not_arm_recovery() {
    let cases = [
        (Some(false), "fixture quota exceeded", false),
        (None, "fixture quota exceeded", false),
        (Some(true), "fixture operation failed", true),
    ];
    for (failed, message, pending) in cases {
        let result = after_tool(failed, json!(message)).await;
        assert_eq!(
            result.eager_changes.get("tool_block_pending"),
            Some(&json!(pending))
        );
        assert_eq!(
            result.eager_changes.get(FORCE_ALLOW_STOP),
            None,
            "{failed:?}: {message}"
        );
    }
}

#[tokio::test]
async fn claimed_stop_consumes_recovery_and_defers_to_task_rules() {
    let variables = object(json!({"force_allow_stop": true, "task_claimed": true}));
    let result = stop(&variables).await;
    assert_eq!(result.response.decision, HookDecision::Block);
    assert_eq!(
        result.eager_changes.get(FORCE_ALLOW_STOP),
        Some(&json!(false))
    );
    assert!(
        result
            .response
            .reason
            .as_deref()
            .is_some_and(|reason| reason.contains(CLAIM_REASON))
    );
}
