use std::sync::Arc;

use gobby_workflows::definitions::{RuleDefinitionBody, StoredRule};
use gobby_workflows::engine::driver::{DriverOutcome, RuleDriver};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{driver_cases, lifecycle_fixtures};

const SESSION: Uuid = Uuid::from_u128(609);
const RECORDING: &str = include_str!("../../../../tests/contracts/rules/cases/delivery.json");

fn recorded(id: &str) -> Value {
    let recording: Value = serde_json::from_str(RECORDING).expect("delivery recording");
    recording["cases"]
        .as_array()
        .expect("recorded cases")
        .iter()
        .find(|case| case["id"] == id)
        .expect("recorded delivery case")
        .clone()
}

async fn run(
    case: &Value,
    mut definition: Value,
    kind: HookEventType,
    before: Map<String, Value>,
) -> (DriverOutcome, Map<String, Value>) {
    let probe = Arc::new(driver_cases::Probe::default());
    *probe.persisted.lock().expect("fixture variables") = before;
    // The Python recorder seeds the name on the row and validates only its body.
    let name = definition
        .as_object_mut()
        .expect("recorded rule object")
        .remove("name")
        .expect("recorded row name");
    RuleDefinitionBody::parse(&definition).expect("valid recorded rule body");
    let row = StoredRule {
        name: name.as_str().expect("recorded name string").into(),
        definition: Some(definition),
        // Admit the synthetic row through the unbound session's baseline selection.
        tags: vec!["default".into()],
        source: "user".into(),
        ..driver_cases::note_row()
    };
    let lifecycle =
        lifecycle_fixtures::subject(Arc::new(lifecycle_fixtures::ScriptedObservers::default()));
    let driver = driver_cases::subject(vec![row], probe.clone(), Arc::new(lifecycle));
    let mut event = lifecycle_fixtures::hook(kind);
    event.source = case["event"]["source"]
        .as_str()
        .and_then(SessionSource::from_wire)
        .expect("recorded source");
    event.data =
        serde_json::from_value(case["event"]["data"].clone()).expect("recorded event data");
    let outcome = driver
        .evaluate(driver_cases::input(
            &mut event,
            Some(SESSION),
            &ToolClassPolicy::default(),
            &mut driver_cases::Admission::default(),
        ))
        .await
        .expect("completed native delivery");
    (outcome, probe.variables())
}

fn assert_recorded_payload(outcome: &DriverOutcome, case: &Value) {
    let mut expected = case["expect"]["on_receipt_payload"].clone();
    assert_eq!(expected["session_id"], "<uuid>");
    expected["session_id"] = json!(SESSION);
    assert_eq!(
        serde_json::to_value(&outcome.staged_effects).unwrap(),
        expected
    );
}

#[tokio::test]
async fn recorded_set_is_visible_to_the_pass_and_staged_for_receipt() {
    let case = recorded("synthetic-onreceipt-stage");
    let mut definition = case["rules"][0].clone();
    definition["effects"].as_array_mut().unwrap().push(json!({
        "type": "inject_context",
        "when": "variables.get('synthetic_staged') == 1",
        "template": "Saw the receipt-local value"
    }));
    let (outcome, persisted) = run(&case, definition, HookEventType::BeforeTool, Map::new()).await;
    assert_eq!(outcome.response.decision, HookDecision::Allow);
    assert_eq!(
        outcome.response.context.as_deref(),
        Some("Saw the receipt-local value")
    );
    assert_recorded_payload(&outcome, &case);
    assert!(!persisted.contains_key("synthetic_staged"));
}

#[tokio::test]
async fn recorded_block_acknowledgement_is_staged_for_receipt() {
    let case = recorded("synthetic-ack-receipt");
    let (outcome, persisted) = run(
        &case,
        case["rules"][0].clone(),
        HookEventType::BeforeTool,
        Map::new(),
    )
    .await;
    assert_eq!(outcome.response.decision, HookDecision::Block);
    assert_recorded_payload(&outcome, &case);
    assert!(!persisted.contains_key("synthetic_ack"));
}

#[tokio::test]
async fn recorded_eager_acknowledgement_is_persisted_without_a_receipt_payload() {
    let case = recorded("synthetic-ack-eager");
    let (outcome, persisted) = run(
        &case,
        case["rules"][0].clone(),
        HookEventType::BeforeTool,
        Map::new(),
    )
    .await;
    assert_eq!(outcome.response.decision, HookDecision::Block);
    assert_eq!(
        serde_json::to_value(&outcome.staged_effects).unwrap(),
        json!({})
    );
    assert_eq!(
        persisted.get("synthetic_ack"),
        case["expect"]["eager_variable_delta"].get("synthetic_ack")
    );
}

#[tokio::test]
async fn handoff_override_does_not_acknowledge_the_rule_gate() {
    let case = recorded("synthetic-ack-receipt");
    let mut definition = case["rules"][0].clone();
    definition["event"] = json!("turn_end");
    definition["effects"].as_array_mut().unwrap().push(json!({
        "type": "inject_context",
        "template": "The fixture rule ran"
    }));
    let before = Map::from_iter([("_handoff_turn_end_pending".into(), json!(true))]);
    let (outcome, persisted) = run(&case, definition, HookEventType::Stop, before).await;
    assert_eq!(outcome.response.decision, HookDecision::Allow);
    assert_eq!(
        outcome.response.context.as_deref(),
        Some("The fixture rule ran")
    );
    assert_eq!(
        serde_json::to_value(&outcome.staged_effects).unwrap(),
        json!({})
    );
    assert!(!persisted.contains_key("synthetic_ack"));
}

#[tokio::test]
async fn user_rule_cannot_acknowledge_into_runtime_managed_state() {
    let case = recorded("synthetic-ack-receipt");
    let mut definition = case["rules"][0].clone();
    definition["effects"][0]["acknowledge_variable"] = json!("project_policy");
    let before = Map::from_iter([("project_policy".into(), json!({"fixture": true}))]);
    let (outcome, persisted) = run(&case, definition, HookEventType::BeforeTool, before).await;
    assert_eq!(outcome.response.decision, HookDecision::Block);
    assert_eq!(
        serde_json::to_value(&outcome.staged_effects).unwrap(),
        json!({})
    );
    assert_eq!(persisted["project_policy"], json!({"fixture": true}));
}

async fn run_load_skill(when: &str) -> DriverOutcome {
    let case = recorded("synthetic-onreceipt-stage");
    let mut definition = case["rules"][0].clone();
    definition["effects"].as_array_mut().unwrap().extend([
        json!({"type": "inject_context", "template": "Keep this context"}),
        json!({"type": "load_skill", "skill": "sample-skill", "when": when}),
    ]);
    let (outcome, persisted) = run(&case, definition, HookEventType::BeforeTool, Map::new()).await;
    assert_eq!(outcome.response.decision, HookDecision::Allow);
    assert_recorded_payload(&outcome, &case);
    assert!(!persisted.contains_key("synthetic_staged"));
    outcome
}

#[tokio::test]
async fn load_skill_attributes_the_exact_directive_alongside_context_and_receipt() {
    let outcome = run_load_skill("variables.get('synthetic_staged') == 1").await;
    let directive = concat!(
        r#"Load and fully read the skill in its own outer tool result: call_tool("gobby-skills", "#,
        r#""get_skill", {"name":"sample-skill"}). Then continue."#,
    );
    let contributors = outcome.response.context_contributors();
    assert_eq!(
        contributors
            .get(1)
            .map(|(label, text)| (label.as_str(), text.as_str())),
        Some(("skill:sample-skill", directive)),
        "LoadSkill must produce its own exact directive fragment"
    );
    assert_eq!(contributors.len(), 2);
    assert_eq!(contributors[0].1, "Keep this context");
    assert_eq!(
        outcome.response.context.as_deref(),
        Some(format!("Keep this context\n\n{directive}").as_str())
    );
}

#[tokio::test]
async fn load_skill_false_condition_keeps_unrelated_context_and_receipt() {
    let outcome = run_load_skill("variables.get('synthetic_staged') == 2").await;
    assert_eq!(
        outcome.response.context.as_deref(),
        Some("Keep this context")
    );
    assert_eq!(outcome.response.context_contributors().len(), 1);
}
