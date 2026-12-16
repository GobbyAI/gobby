use std::sync::Arc;

use gobby_core::route_family::BoxFut;
use gobby_workflows::engine::driver::{
    DriverInput, DriverOutcome, PassProject, RuleDriver, StopAnalysisHost,
};
use gobby_workflows::engine::observers::{ObservationKind, ObserverResult, Observers};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEvent, HookEventType, SessionSource};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::driver_cases::{Admission, Probe, event, input, note_row, subject};
use crate::lifecycle_rewrite::{Seams, object, subject as lifecycle};
use crate::ownership_release::{WaitFixture, fixture_wait_reads};

const SESSION: Uuid = Uuid::from_u128(803);
const WAIT_WITNESS: &str = "fixture_saw_admitted_wait";
const TASK: &str = "fixture-new-claim";

struct ReconcileClaim;

impl Observers for ReconcileClaim {
    fn observe<'a>(
        &'a self,
        kind: ObservationKind,
        _event: &'a HookEvent,
        _variables: &'a Map<String, Value>,
        session_id: Option<Uuid>,
    ) -> BoxFut<'a, ObserverResult> {
        Box::pin(async move {
            if kind == ObservationKind::ClaimedTasks {
                assert_eq!(session_id, Some(SESSION));
                ObserverResult::Changed(object(json!({
                    "task_claimed": true,
                    "claimed_tasks": { (TASK): {} }
                })))
            } else {
                ObserverResult::Unchanged
            }
        })
    }
}

#[tokio::test]
async fn admitted_stop_projects_durable_wait_facts() {
    let outcome = deliver(
        HookEventType::Stop,
        "turn_end",
        Some(SESSION),
        Some(WaitFixture {
            session: Some(SESSION),
            coordination_count: Some(2),
            ..WaitFixture::default()
        }),
        Seams::default(),
        "_has_active_coordination_wait and _active_coordination_wait_count == 2 and not _has_active_agent_wait and _has_durable_stop_wait",
    )
    .await;
    assert_eq!(
        outcome.eager_changes.get(WAIT_WITNESS),
        Some(&json!(true)),
        "the rule must observe the admitted session's durable wait facts"
    );
}

#[tokio::test]
async fn admitted_stop_projects_zero_count_and_agent_wait() {
    let outcome = deliver(
        HookEventType::Stop,
        "turn_end",
        Some(SESSION),
        Some(WaitFixture {
            session: Some(SESSION),
            agent_wait: true,
            ..WaitFixture::default()
        }),
        Seams::default(),
        "not _has_active_coordination_wait and _active_coordination_wait_count == 0 and _has_active_agent_wait and _has_durable_stop_wait",
    )
    .await;
    assert_eq!(outcome.eager_changes.get(WAIT_WITNESS), Some(&json!(true)));
}

#[tokio::test]
async fn after_agent_reads_reconciled_task_wait_and_unavailable_count() {
    let outcome = deliver(
        HookEventType::AfterAgent,
        "turn_end",
        Some(SESSION),
        Some(WaitFixture {
            session: Some(SESSION),
            coordination_count: None,
            task_wait: true,
            expected_task: Some(TASK),
            ..WaitFixture::default()
        }),
        Seams {
            observers: Arc::new(ReconcileClaim),
            ..Seams::default()
        },
        "not _has_active_coordination_wait and _active_coordination_wait_count == None and not _has_active_agent_wait and _has_durable_stop_wait",
    )
    .await;
    assert_eq!(outcome.eager_changes.get(WAIT_WITNESS), Some(&json!(true)));
}

#[tokio::test]
async fn admitted_stop_with_no_wait_projects_false() {
    let outcome = deliver(
        HookEventType::Stop,
        "turn_end",
        Some(SESSION),
        Some(WaitFixture::default()),
        Seams::default(),
        "not _has_active_coordination_wait and _active_coordination_wait_count == 0 and not _has_active_agent_wait and not _has_durable_stop_wait",
    )
    .await;
    assert_eq!(outcome.eager_changes.get(WAIT_WITNESS), Some(&json!(true)));
}

#[tokio::test]
async fn bound_non_turn_end_projects_defaults_without_wait_reads() {
    let outcome = deliver(
        HookEventType::BeforeTool,
        "before_tool",
        Some(SESSION),
        Some(WaitFixture {
            forbid_reads: true,
            ..WaitFixture::default()
        }),
        Seams::default(),
        "not _has_active_coordination_wait and _active_coordination_wait_count == None and not _has_active_agent_wait and not _has_durable_stop_wait",
    )
    .await;
    assert_eq!(outcome.eager_changes.get(WAIT_WITNESS), Some(&json!(true)));
}

#[tokio::test]
async fn stop_without_admitted_session_or_host_leaves_protected_wait_facts_unknown() {
    for (session, fixture) in [
        (
            None,
            Some(WaitFixture {
                forbid_reads: true,
                ..WaitFixture::default()
            }),
        ),
        (Some(SESSION), None),
    ] {
        let outcome = deliver(
            HookEventType::Stop,
            "turn_end",
            session,
            fixture,
            Seams::default(),
            "_active_coordination_wait_count == 0",
        )
        .await;
        assert!(!outcome.eager_changes.contains_key(WAIT_WITNESS));
    }
}

async fn deliver(
    kind: HookEventType,
    trigger: &str,
    session: Option<Uuid>,
    fixture: Option<WaitFixture>,
    seams: Seams,
    condition: &str,
) -> DriverOutcome {
    let probe = Arc::new(Probe::default());
    probe
        .persisted
        .lock()
        .unwrap()
        .insert("_active_coordination_wait_count".into(), json!(0));
    let mut rule = note_row();
    rule.definition = Some(json!({
        "event": trigger,
        "mandatory": true,
        "when": condition,
        "effects": [{"type": "set_variable", "variable": WAIT_WITNESS, "value": true}],
    }));
    let driver = subject(vec![rule], probe, Arc::new(lifecycle(seams)));
    let mut hook = event(SessionSource::Claude);
    hook.event_type = kind;
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut admission = Admission::default();
    let delivery = DriverInput {
        project: PassProject::Project(Uuid::from_u128(804)),
        ..input(&mut hook, session, &classes, &mut admission)
    };
    let outcome = match fixture {
        Some(fixture) => {
            let reads = fixture_wait_reads(fixture);
            driver
                .evaluate_with_stop_analysis(
                    delivery,
                    StopAnalysisHost {
                        reads: &reads,
                        project_path: None,
                        execution_home: None,
                        boot_at: OffsetDateTime::UNIX_EPOCH,
                    },
                )
                .await
        }
        None => driver.evaluate(delivery).await,
    }
    .expect("complete the admitted fixture delivery");
    assert_eq!(admission.0, 1);
    assert_eq!(outcome.response.decision, HookDecision::Allow);
    for fact in [
        "_has_active_coordination_wait",
        "_active_coordination_wait_count",
        "_has_active_agent_wait",
        "_has_durable_stop_wait",
    ] {
        assert!(
            !outcome.eager_changes.contains_key(fact),
            "persisted {fact}"
        );
    }
    outcome
}
