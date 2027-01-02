//! The Stop-time claimed-task reconcile refusal (workflows/hooks.py:696-712) and the audit
//! provenance of a final source override that wins over rule gates (evaluation.py:357-381).
//!
//! Synthetic rules, observers and session only.

use std::sync::Arc;

use gobby_workflows::definitions::StoredRule;
use gobby_workflows::engine::driver::{DriverError, RuleDriver};
use gobby_workflows::engine::native_driver::HubDriverStore;
use gobby_workflows::engine::observers::{ObservationKind, ObserverResult};
use gobby_workflows::engine::pass::Outcome;
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::driver_cases::{Admission, Probe, event, input, note_row, subject, subject_with_store};
use super::lifecycle_fixtures::{ScriptedObservers, note, subject as lifecycle};
use super::{fixture_pool, fixture_runtime, migrated_database, seed_step_fixture};

const SESSION: Uuid = Uuid::from_u128(42);
const REASON: &str = "Could not reconcile claimed tasks. Try again.";
const OVERRIDE: &str = "Rule enforced by Gobby: [tool-failure-recovery]\n\
                        A tool just failed. Read the error and recover — do not stop.";

/// A turn-end block whose firing shows that the rule pass ran.
fn turn_end_block() -> StoredRule {
    StoredRule {
        id: Uuid::from_u128(2),
        name: "fixture-turn-end-block".into(),
        priority: 20,
        definition: Some(json!({
            "event": "turn_end",
            "mandatory": true,
            "when": "1 == 1",
            "effects": [{"type": "block", "reason": "Synthetic turn end declined"}],
        })),
        ..note_row()
    }
}

/// The stored audit row's columns.
#[derive(Debug, PartialEq)]
struct Row {
    rule_id: String,
    step: String,
    tool_name: String,
    condition: String,
    reason: String,
}

/// What one evaluation left behind.
struct Run {
    decision: HookDecision,
    reason: Option<String>,
    outcome: Outcome,
    eager: Map<String, Value>,
    stored: Value,
    rows: Vec<Row>,
    released: usize,
    observed: Vec<ObservationKind>,
}

/// Evaluate one `event_type` hook against the hub with these rules, observer results and stored
/// variables; `None` without the isolated hub.
fn run(
    event_type: HookEventType,
    rules: Vec<StoredRule>,
    results: Vec<(ObservationKind, ObserverResult)>,
    variables: Value,
) -> Option<Run> {
    let db = migrated_database()?;
    seed_step_fixture(db.url(), SESSION);
    let pool = fixture_pool(db.url());
    let observers = Arc::new(ScriptedObservers::new(results));
    let driver = subject_with_store(
        rules,
        Arc::new(Probe::default()),
        Arc::new(lifecycle(observers.clone())),
        HubDriverStore::new(&pool),
    );
    let id = SESSION.to_string();
    Some(fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        client
            .execute(
                "INSERT INTO session_variables (session_id, variables, updated_at) \
                 VALUES ($1::text::uuid, $2::text::jsonb, CURRENT_TIMESTAMP) \
                 ON CONFLICT (session_id) DO UPDATE SET variables = EXCLUDED.variables",
                &[&id, &variables.to_string()],
            )
            .await
            .expect("seed fixture variables");
        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        let mut hook = event(SessionSource::Codex);
        hook.event_type = event_type;
        let mut admission = Admission(0);
        let outcome = driver
            .evaluate(input(&mut hook, Some(SESSION), &classes, &mut admission))
            .await
            .expect("completed fixture evaluation");
        let stored: String = client
            .query_one(
                "SELECT variables::text FROM session_variables WHERE session_id = $1::text::uuid",
                &[&id],
            )
            .await
            .expect("read fixture variables")
            .get(0);
        let rows = client
            .query(
                "SELECT rule_id, step, tool_name, condition, reason FROM workflow_audit_log \
                 WHERE session_id = $1::text::uuid ORDER BY id",
                &[&id],
            )
            .await
            .expect("read fixture audit rows")
            .iter()
            .map(|row| Row {
                rule_id: row.get(0),
                step: row.get(1),
                tool_name: row.get(2),
                condition: row.get(3),
                reason: row.get(4),
            })
            .collect();
        Run {
            decision: outcome.response.decision,
            reason: outcome.response.reason,
            outcome: outcome.outcome,
            eager: outcome.eager_changes,
            stored: serde_json::from_str(&stored).expect("stored variables are JSON"),
            rows,
            released: admission.0,
            observed: observers
                .reads()
                .into_iter()
                .map(|read| read.kind)
                .collect(),
        }
    }))
}

fn failed_after() -> ObserverResult {
    ObserverResult::FailedAfter(Map::from_iter([(
        "fixture_reconciled".into(),
        json!("partial"),
    )]))
}

// hooks.py:696-712: a failed reconcile on Stop ends the event with the exact reason before the
// rule pass, writes one source row with no condition, and returns before the post-evaluation
// merge (:835-851), so the observers' in-memory writes are not persisted.
#[test]
fn isolated_failed_reconcile_refuses_stop_before_the_rule_pass() {
    for failure in [ObserverResult::Failed, failed_after()] {
        let Some(run) = run(
            HookEventType::Stop,
            vec![note_row(), turn_end_block()],
            vec![
                (
                    ObservationKind::Interrupt,
                    note("fixture_interrupt", json!("in memory")),
                ),
                (ObservationKind::ClaimedTasks, failure.clone()),
            ],
            json!({"current_step": "fixture-step", "fixture_label": "kept"}),
        ) else {
            return;
        };
        assert_eq!(run.decision, HookDecision::Block, "{failure:?}");
        assert_eq!(run.reason.as_deref(), Some(REASON), "{failure:?}");
        assert_eq!(run.outcome, Outcome::Block, "{failure:?}");
        assert_eq!(run.eager, Map::new(), "{failure:?}");
        assert_eq!(
            run.stored,
            json!({
                "current_step": "fixture-step",
                "fixture_label": "kept",
                "_variable_defaults_loaded": true,
            }),
            "{failure:?}"
        );
        assert_eq!(
            run.rows,
            vec![Row {
                rule_id: "reconciliation-failure".into(),
                step: "fixture-step".into(),
                tool_name: "-".into(),
                condition: "-".into(),
                reason: REASON.into(),
            }],
            "{failure:?}"
        );
        assert_eq!(run.released, 1, "{failure:?}");
        assert_eq!(
            run.observed,
            vec![
                ObservationKind::Interrupt,
                ObservationKind::TaskBindings,
                ObservationKind::Plan,
                ObservationKind::ClaimedTasks,
            ],
            "{failure:?}"
        );
    }
}

// observer_dispatch.py:81-89 and hooks.py:696-699: only the claimed-task reconcile on Stop
// refuses. The same failure at the other turn end or the hydration boundary, and any other
// observer's failure on Stop, is recorded and the rule pass runs.
#[test]
fn isolated_other_observer_failures_stay_best_effort() {
    let cases = [
        (HookEventType::AfterAgent, ObservationKind::ClaimedTasks),
        (HookEventType::SessionStart, ObservationKind::ClaimedTasks),
        (HookEventType::Stop, ObservationKind::Plan),
        (HookEventType::Stop, ObservationKind::TaskBindings),
    ];
    for (event_type, kind) in cases {
        let mut note = note_row();
        if event_type == HookEventType::AfterAgent {
            note.definition.as_mut().expect("note definition")["event"] = json!("after_agent");
        }
        let Some(run) = run(
            event_type,
            vec![note],
            vec![(kind, ObserverResult::Failed)],
            json!({}),
        ) else {
            return;
        };
        assert_eq!(run.decision, HookDecision::Allow, "{event_type:?} {kind:?}");
        assert!(run.rows.is_empty(), "{event_type:?} {kind:?}");
        let expected = event_type != HookEventType::SessionStart;
        assert_eq!(
            run.stored.get("fixture_seen") == Some(&json!(true)),
            expected,
            "{event_type:?} {kind:?}"
        );
    }
}

// core.py:640-646 and evaluation.py:357-381: a hardcoded Stop override wins over the rule
// gates; the gates keep their rows and the override adds its own, with no condition.
#[test]
fn isolated_stop_override_keeps_gate_provenance() {
    let Some(run) = run(
        HookEventType::Stop,
        vec![turn_end_block()],
        Vec::new(),
        json!({"current_step": "fixture-step", "tool_block_pending": true}),
    ) else {
        return;
    };
    assert_eq!(run.decision, HookDecision::Block);
    assert_eq!(run.reason.as_deref(), Some(OVERRIDE));
    assert_eq!(
        run.rows,
        vec![
            Row {
                rule_id: "fixture-turn-end-block".into(),
                step: "fixture-step".into(),
                tool_name: "-".into(),
                condition: r#""1 == 1""#.into(),
                reason: "Synthetic turn end declined".into(),
            },
            Row {
                rule_id: "tool-failure-recovery".into(),
                step: "fixture-step".into(),
                tool_name: "-".into(),
                condition: "-".into(),
                reason: OVERRIDE.into(),
            },
        ]
    );
}

// observer_dispatch.py:79-80: a deadline in the reconcile is re-raised, never a refusal.
#[test]
fn reconcile_deadline_ends_stop_without_refusal() {
    let probe = Arc::new(Probe::default());
    let observers = Arc::new(ScriptedObservers::new([(
        ObservationKind::ClaimedTasks,
        ObserverResult::Deadline,
    )]));
    let driver = subject(vec![note_row()], probe, Arc::new(lifecycle(observers)));
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut hook = event(SessionSource::Codex);
    let mut admission = Admission(0);
    let result = fixture_runtime().block_on(driver.evaluate(input(
        &mut hook,
        Some(SESSION),
        &classes,
        &mut admission,
    )));
    assert!(matches!(result, Err(DriverError::DeadlineExceeded)));
    assert_eq!(admission.0, 1);
}
