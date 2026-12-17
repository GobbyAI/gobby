#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/lifecycle_fixtures.rs"]
pub mod lifecycle_fixtures;
#[path = "support/lifecycle_rewrite.rs"]
pub mod lifecycle_rewrite;

use std::sync::Arc;

use driver_cases::{Admission, Probe, input};
use gobby_workflows::definitions::StoredRule;
use gobby_workflows::engine::driver::{DriverOutcome, RuleDriver, RuleResult};
use gobby_workflows::engine::eval_context::RuleConfig;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use lifecycle_rewrite::Seams;
use serde_json::{Value, json};
use uuid::Uuid;

const HANDOFF: &str = "_handoff_turn_end_pending";
const INTERRUPT: &str = "turn_interrupt_initiated";
const LATER_EFFECT: &str = "fixture_later_effect";
const FIRST_GATE: &str = "fixture-first-gate";
const SECOND_GATE: &str = "fixture-second-gate";
const FIRST_ACK: &str = "fixture_first_ack";
const SECOND_ACK: &str = "fixture_second_ack";

fn rows(event: &str) -> Vec<StoredRule> {
    let first = json!([{
        "type": "block",
        "reason": "First fixture gate",
        "acknowledge_variable": FIRST_ACK,
        "delivery": "on_receipt"
    }]);
    let second = json!([
        {"type": "set_variable", "variable": LATER_EFFECT, "value": true},
        {
            "type": "block",
            "reason": "Second fixture gate",
            "acknowledge_variable": SECOND_ACK,
            "delivery": "on_receipt"
        }
    ]);
    [(1, FIRST_GATE, first), (2, SECOND_GATE, second)]
        .into_iter()
        .map(|(id, name, effects)| StoredRule {
            id: Uuid::from_u128(id),
            name: name.into(),
            definition: Some(json!({"event": event, "mandatory": true, "effects": effects})),
            ..driver_cases::note_row()
        })
        .collect()
}

async fn replay(
    kind: HookEventType,
    trigger: &str,
    stored: Value,
    data: Value,
) -> (DriverOutcome, Arc<Probe>) {
    let probe = Arc::new(Probe::default());
    *probe.persisted.lock().expect("fixture variables") = lifecycle_rewrite::object(stored);
    let lifecycle = lifecycle_rewrite::subject(Seams::default());
    let driver = driver_cases::subject(rows(trigger), probe.clone(), Arc::new(lifecycle))
        .with_rule_config(|| RuleConfig {
            aggregate_blocks: false,
            ..RuleConfig::default()
        });
    let mut hook = driver_cases::event(SessionSource::Claude);
    hook.event_type = kind;
    hook.data = lifecycle_rewrite::object(data);
    let result = driver
        .evaluate(input(
            &mut hook,
            Some(Uuid::from_u128(911)),
            &ToolClassPolicy::default(),
            &mut Admission(0),
        ))
        .await
        .expect("replay fixture hook");
    (result, probe)
}

fn assert_no_gate_acknowledgments(result: &DriverOutcome, probe: &Probe) {
    assert!(result.staged_effects.session_variables.is_none());
    let vars = probe.variables();
    assert!(!vars.contains_key(FIRST_ACK));
    assert!(!vars.contains_key(SECOND_ACK));
}

#[tokio::test]
async fn handoff_preserves_later_effects_without_aggregation() {
    let (result, probe) = replay(
        HookEventType::Stop,
        "turn_end",
        json!({HANDOFF: true}),
        json!({}),
    )
    .await;
    assert_eq!(result.response.decision, HookDecision::Allow);
    assert_eq!(probe.variables().get(LATER_EFFECT), Some(&json!(true)));
    assert_no_gate_acknowledgments(&result, &probe);
    assert!(probe.block_audit.lock().expect("fixture audit").is_empty());
}

#[tokio::test]
async fn interrupt_suppresses_gate_response_and_preserves_later_effects() {
    let (result, probe) = replay(
        HookEventType::AfterAgent,
        "turn_end",
        json!({INTERRUPT: true}),
        json!({}),
    )
    .await;
    assert_eq!(result.response.decision, HookDecision::Allow);
    assert_eq!(probe.variables().get(LATER_EFFECT), Some(&json!(true)));
    assert_no_gate_acknowledgments(&result, &probe);
    assert!(probe.block_audit.lock().expect("fixture audit").is_empty());
}

#[tokio::test]
async fn suppression_records_would_block_rules_and_prefers_handoff() {
    let (result, _) = replay(
        HookEventType::Stop,
        "turn_end",
        json!({HANDOFF: true, INTERRUPT: true}),
        json!({}),
    )
    .await;
    let blocked: Vec<_> = result
        .audit_records
        .iter()
        .filter(|record| record.result == RuleResult::Block)
        .map(|record| record.rule_name.as_str())
        .collect();
    assert_eq!(blocked, [FIRST_GATE, SECOND_GATE]);
    let allowed: Vec<_> = result
        .audit_records
        .iter()
        .filter(|record| record.result == RuleResult::Allow)
        .map(|record| record.rule_name.as_str())
        .collect();
    assert_eq!(allowed, ["pending-handoff-delivery"]);
}

#[tokio::test]
async fn interrupt_preserves_hardcoded_recovery_block() {
    let (result, probe) = replay(
        HookEventType::Stop,
        "turn_end",
        json!({INTERRUPT: true, "tool_block_pending": true}),
        json!({}),
    )
    .await;
    assert_eq!(result.response.decision, HookDecision::Block);
    assert_eq!(probe.variables().get(LATER_EFFECT), Some(&json!(true)));
    assert_no_gate_acknowledgments(&result, &probe);
    assert!(result.audit_records.iter().any(|record| {
        record.result == RuleResult::Allow && record.rule_name == "interrupt-initiated-turn"
    }));
}

#[tokio::test]
async fn ordinary_stop_halts_at_first_gate() {
    let (result, probe) = replay(HookEventType::Stop, "turn_end", json!({}), json!({})).await;
    assert_eq!(result.response.decision, HookDecision::Block);
    assert!(!probe.variables().contains_key(LATER_EFFECT));
    assert_eq!(
        result.staged_effects.session_variables,
        Some(json!({FIRST_ACK: true}))
    );
}

#[tokio::test]
async fn suppression_uses_trusted_booleans_on_turn_end_only() {
    for (kind, trigger, stored, data) in [
        (
            HookEventType::Stop,
            "turn_end",
            json!({HANDOFF: "true", INTERRUPT: 1}),
            json!({HANDOFF: true, INTERRUPT: true}),
        ),
        (
            HookEventType::BeforeTool,
            "before_tool",
            json!({HANDOFF: true, INTERRUPT: true}),
            json!({"event_type": "stop"}),
        ),
    ] {
        let (result, probe) = replay(kind, trigger, stored, data).await;
        assert_eq!(result.response.decision, HookDecision::Block);
        assert!(!probe.variables().contains_key(LATER_EFFECT));
    }
}
