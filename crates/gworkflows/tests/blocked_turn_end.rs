#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/lifecycle_fixtures.rs"]
pub mod lifecycle_fixtures;
#[path = "support/lifecycle_rewrite.rs"]
pub mod lifecycle_rewrite;

use std::sync::Arc;

use gobby_workflows::event::{HookDecision, HookEventType};
use lifecycle_fixtures::{NoteGate, ScriptedObservers, ScriptedPass, hook, run_case, subject};
use serde_json::{Map, Value, json};

const MARKER: &str = "_blocked_turn_end_pending";

fn gate() -> ScriptedPass {
    ScriptedPass {
        gates: vec![NoteGate {
            name: "fixture-turn-gate".into(),
            reason: "The turn is incomplete".into(),
        }],
        ..Default::default()
    }
}

fn recovery_state() -> Map<String, Value> {
    Map::from_iter([
        ("stop_attempts".into(), json!(3)),
        ("_block_reasons_shown".into(), json!(["fixture"])),
    ])
}

#[tokio::test]
async fn final_stop_block_sets_marker() {
    let lifecycle = subject(Arc::new(ScriptedObservers::default()));
    let result = run_case(
        &lifecycle,
        &hook(HookEventType::Stop),
        &Map::new(),
        &mut gate(),
    )
    .await
    .expect("evaluate Stop");
    assert_eq!(result.response.decision, HookDecision::Block);
    assert_eq!(result.eager_changes.get(MARKER), Some(&json!(true)));
}

#[tokio::test]
async fn after_agent_block_leaves_turn_end_marker_unset() {
    let lifecycle = subject(Arc::new(ScriptedObservers::default()));
    let result = run_case(
        &lifecycle,
        &hook(HookEventType::AfterAgent),
        &Map::new(),
        &mut gate(),
    )
    .await
    .expect("evaluate AfterAgent");
    assert_eq!(result.response.decision, HookDecision::Block);
    assert!(!result.eager_changes.contains_key(MARKER));
}

#[tokio::test]
async fn final_stop_allow_replaces_prior_block_marker() {
    let lifecycle = subject(Arc::new(ScriptedObservers::default()));
    let mut state = recovery_state();
    state.insert(MARKER.into(), json!(true));
    state.insert("force_allow_stop".into(), json!(true));
    let result = run_case(&lifecycle, &hook(HookEventType::Stop), &state, &mut gate())
        .await
        .expect("evaluate forced allow");
    assert_eq!(result.response.decision, HookDecision::Allow);
    assert_eq!(result.eager_changes.get(MARKER), Some(&json!(false)));

    state.extend(result.eager_changes);
    let mut next = ScriptedPass::default();
    run_case(
        &lifecycle,
        &hook(HookEventType::BeforeAgent),
        &state,
        &mut next,
    )
    .await
    .expect("evaluate next turn after allow");
    let seen = &next.reads[0].variables;
    assert!(!seen.contains_key(MARKER));
    assert_eq!(seen.get("stop_attempts"), Some(&json!(0)));
    assert_eq!(seen.get("_block_reasons_shown"), Some(&json!([])));
}

#[tokio::test]
async fn next_turn_after_final_block_keeps_recovery_state() {
    let lifecycle = subject(Arc::new(ScriptedObservers::default()));
    let mut state = recovery_state();
    let result = run_case(&lifecycle, &hook(HookEventType::Stop), &state, &mut gate())
        .await
        .expect("evaluate blocked turn end");
    assert_eq!(result.response.decision, HookDecision::Block);
    state.extend(result.eager_changes);
    let reasons = state["_block_reasons_shown"].clone();

    let mut next = ScriptedPass::default();
    let started = run_case(
        &lifecycle,
        &hook(HookEventType::BeforeAgent),
        &state,
        &mut next,
    )
    .await
    .expect("evaluate next turn after block");
    let seen = &next.reads[0].variables;
    assert!(!seen.contains_key(MARKER));
    assert_eq!(seen.get("stop_attempts"), Some(&json!(3)));
    assert_eq!(seen.get("_block_reasons_shown"), Some(&reasons));
    assert!(!started.eager_changes.contains_key(MARKER));
}

#[tokio::test]
async fn non_turn_end_leaves_prior_marker_alone() {
    let lifecycle = subject(Arc::new(ScriptedObservers::default()));
    let state = Map::from_iter([(MARKER.into(), json!(true))]);
    for event_type in [HookEventType::SessionStart, HookEventType::AfterAgent] {
        let mut pass = ScriptedPass::default();
        let result = run_case(&lifecycle, &hook(event_type), &state, &mut pass)
            .await
            .expect("evaluate non-turn-end event");
        assert_eq!(
            result.response.decision,
            HookDecision::Allow,
            "{event_type:?}"
        );
        assert_eq!(pass.reads[0].variables.get(MARKER), Some(&json!(true)));
        assert!(!result.eager_changes.contains_key(MARKER));
    }
}
