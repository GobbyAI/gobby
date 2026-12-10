#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/lifecycle_fixtures.rs"]
pub mod lifecycle_fixtures;

use std::sync::Arc;

use gobby_workflows::definitions::RuleTriggerEvent;
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::event::{HookDecision, HookEventType};
use lifecycle_fixtures::{
    NoteGate, ObservationKind as Kind, ObserverResult, ScriptedObservers, ScriptedPass, hook, note,
    run_case, subject,
};
use serde_json::{Map, json};

#[tokio::test]
async fn aggregate_benign_denials_are_ordered() {
    let lifecycle = subject(Arc::new(ScriptedObservers::default()));
    let mut pass = ScriptedPass {
        gates: vec![
            NoteGate {
                name: "fixture-first".into(),
                reason: "First observation declined".into(),
            },
            NoteGate {
                name: "fixture-second".into(),
                reason: "Second observation declined".into(),
            },
        ],
        ..Default::default()
    };
    let result = run_case(
        &lifecycle,
        &hook(HookEventType::Stop),
        &Map::new(),
        &mut pass,
    )
    .await
    .expect("completed fixture observation");
    assert_eq!(result.response.decision, HookDecision::Block);
    assert_eq!(
        result.response.reason.as_deref(),
        Some(
            "Rule enforced by Gobby: [aggregated:2-gates]\n1. [fixture-first] First observation declined\n2. [fixture-second] Second observation declined"
        )
    );
    assert_eq!(pass.reads.len(), 1);
    assert_eq!(
        pass.reads[0].triggers,
        vec![RuleTriggerEvent::TurnEnd, RuleTriggerEvent::Stop]
    );
}

#[tokio::test]
async fn repeat_observation_keeps_response_feedback() {
    let observers = Arc::new(ScriptedObservers::new([(
        Kind::Plan,
        note("fixture_note", json!("observed note")),
    )]));
    let lifecycle = subject(observers.clone());
    let mut pass = ScriptedPass {
        feedback_key: Some("fixture_note".into()),
        ..Default::default()
    };
    pass.response
        .add_context([("fixture-base".into(), "initial feedback".into())], false);
    let event = hook(HookEventType::BeforeAgent);
    for _ in 0..2 {
        let result = run_case(&lifecycle, &event, &Map::new(), &mut pass)
            .await
            .expect("completed fixture observation");
        assert_eq!(
            result.response.context_parts,
            vec![
                ("fixture-base".to_owned(), "initial feedback".to_owned()),
                ("fixture-observation".to_owned(), "observed note".to_owned())
            ]
        );
    }
    assert_eq!(pass.reads.len(), 2);
    assert_eq!(
        observers
            .reads()
            .iter()
            .filter(|read| read.kind == Kind::Plan)
            .count(),
        2
    );
}

#[tokio::test]
async fn recovery_updates_only_its_observation_scope() {
    let observers = Arc::new(ScriptedObservers::new([(
        Kind::Context,
        note("fixture_observation", json!("new")),
    )]));
    let lifecycle = subject(observers);
    let snapshot = Map::from_iter([
        ("fixture_observation".into(), json!("old")),
        ("fixture_sibling".into(), json!("unchanged")),
    ]);
    let mut pass = ScriptedPass::default();
    let result = run_case(
        &lifecycle,
        &hook(HookEventType::BeforeAgent),
        &snapshot,
        &mut pass,
    )
    .await
    .expect("completed fixture observation");
    assert_eq!(
        result.eager_changes,
        Map::from_iter([("fixture_observation".into(), json!("new"))])
    );
    assert_eq!(
        pass.reads[0].variables.get("fixture_sibling"),
        Some(&json!("unchanged"))
    );
    assert_eq!(snapshot.get("fixture_observation"), Some(&json!("old")));
    assert_eq!(snapshot.get("fixture_sibling"), Some(&json!("unchanged")));
}

#[tokio::test]
async fn after_tool_observation_keeps_event_kind_distinct() {
    let observers = Arc::new(ScriptedObservers::default());
    let lifecycle = subject(observers.clone());
    let mut pass = ScriptedPass::default();
    for kind in [HookEventType::BeforeTool, HookEventType::AfterTool] {
        assert!(
            run_case(&lifecycle, &hook(kind), &Map::new(), &mut pass)
                .await
                .is_ok()
        );
    }
    let reads: Vec<_> = observers
        .reads()
        .into_iter()
        .map(|read| (read.event, read.kind))
        .collect();
    assert_eq!(
        reads,
        vec![
            (HookEventType::BeforeTool, Kind::Interrupt),
            (HookEventType::BeforeTool, Kind::Plan),
            (HookEventType::AfterTool, Kind::Interrupt),
            (HookEventType::AfterTool, Kind::Plan),
            (HookEventType::AfterTool, Kind::Commit),
            (HookEventType::AfterTool, Kind::Mcp),
            (HookEventType::AfterTool, Kind::Context),
        ]
    );
    assert_eq!(pass.reads[0].triggers, vec![RuleTriggerEvent::BeforeTool]);
    assert_eq!(pass.reads[1].triggers, vec![RuleTriggerEvent::AfterTool]);
}

#[tokio::test]
async fn observers_keep_declared_order_and_deltas() {
    let observers = Arc::new(ScriptedObservers::new([
        (Kind::Interrupt, note("fixture_interrupt", json!("first"))),
        (Kind::Terminal, note("fixture_terminal", json!("terminal"))),
        (Kind::Plan, ObserverResult::Failed),
        (Kind::Commit, note("fixture_commit", json!("commit note"))),
        (Kind::Mcp, note("fixture_mcp", json!("ordinary metadata"))),
        (Kind::Context, note("fixture_context", json!("last"))),
    ]));
    let lifecycle = subject(observers.clone());
    let snapshot = Map::from_iter([("fixture_plan".into(), json!("prior note"))]);
    let mut pass = ScriptedPass::default();
    let first = run_case(
        &lifecycle,
        &hook(HookEventType::BeforeAgent),
        &snapshot,
        &mut pass,
    )
    .await
    .expect("ordinary failure continues");
    let second = run_case(
        &lifecycle,
        &hook(HookEventType::AfterTool),
        &snapshot,
        &mut pass,
    )
    .await
    .expect("ordinary failure continues");
    let reads = observers.reads();
    let order: Vec<_> = reads.iter().map(|read| read.kind).collect();
    assert_eq!(
        order,
        vec![
            Kind::Interrupt,
            Kind::Terminal,
            Kind::Plan,
            Kind::Context,
            Kind::Interrupt,
            Kind::Plan,
            Kind::Commit,
            Kind::Mcp,
            Kind::Context
        ]
    );
    assert_eq!(
        reads[1].variables.get("fixture_interrupt"),
        Some(&json!("first"))
    );
    assert_eq!(
        reads[3].variables.get("fixture_terminal"),
        Some(&json!("terminal"))
    );
    assert_eq!(
        reads[7].variables.get("fixture_commit"),
        Some(&json!("commit note"))
    );
    assert_eq!(
        pass.reads[0].variables.get("fixture_plan"),
        Some(&json!("prior note"))
    );
    assert_eq!(
        pass.reads[1].variables.get("fixture_mcp"),
        Some(&json!("ordinary metadata"))
    );
    assert_eq!(first.response.decision, HookDecision::Allow);
    assert_eq!(second.response.decision, HookDecision::Allow);
    assert_eq!(
        first.eager_changes,
        Map::from_iter([
            ("fixture_interrupt".into(), json!("first")),
            ("fixture_terminal".into(), json!("terminal")),
            ("fixture_context".into(), json!("last"))
        ])
    );
    assert_eq!(
        second.eager_changes,
        Map::from_iter([
            ("fixture_interrupt".into(), json!("first")),
            ("fixture_commit".into(), json!("commit note")),
            ("fixture_mcp".into(), json!("ordinary metadata")),
            ("fixture_context".into(), json!("last"))
        ])
    );
}

#[tokio::test]
async fn observer_deadline_aborts_before_pass() {
    let slow = Arc::new(ScriptedObservers::new([(
        Kind::Plan,
        ObserverResult::Deadline,
    )]));
    let lifecycle = subject(slow.clone());
    let mut pass = ScriptedPass::default();
    let snapshot = Map::new();
    let result = run_case(
        &lifecycle,
        &hook(HookEventType::BeforeAgent),
        &snapshot,
        &mut pass,
    )
    .await;
    assert!(matches!(result, Err(DriverError::DeadlineExceeded)));
    assert!(pass.reads.is_empty());
    assert_eq!(
        slow.reads()
            .iter()
            .map(|read| read.kind)
            .collect::<Vec<_>>(),
        vec![Kind::Interrupt, Kind::Terminal, Kind::Plan]
    );
}

#[tokio::test]
async fn complete_observer_value_is_not_compacted_for_logic() {
    let complete = format!(
        "{}final ordinary note",
        "passive observation text ".repeat(2048)
    );
    let observers = Arc::new(ScriptedObservers::new([(
        Kind::Context,
        note("fixture_complete", json!(complete)),
    )]));
    let lifecycle = subject(observers);
    let mut pass = ScriptedPass::default();
    let result = run_case(
        &lifecycle,
        &hook(HookEventType::BeforeAgent),
        &Map::new(),
        &mut pass,
    )
    .await
    .expect("completed fixture observation");
    assert_eq!(
        pass.reads[0].variables.get("fixture_complete"),
        Some(&json!(complete))
    );
    assert_eq!(
        result.eager_changes.get("fixture_complete"),
        Some(&json!(complete))
    );
    assert_eq!(result.response.decision, HookDecision::Allow);
}
