use std::sync::Arc;

use gobby_workflows::engine::driver::{
    DriverInput, DriverOutcome, PassProject, RuleDriver, StopAnalysisHost,
};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::driver_cases::{Admission, Probe, event, input, note_row, subject};
use crate::lifecycle_rewrite::{Seams, subject as lifecycle};
use crate::ownership_release::{WaitFixture, fixture_wait_reads};

#[tokio::test]
async fn ordinary_stop_charges_one_attempt_before_rules() {
    let outcome = deliver(
        HookEventType::Stop,
        Some(SESSION),
        Some(WaitFixture::default()),
        &[("stop_attempts", json!(2))],
    )
    .await;
    assert_eq!(outcome.response.decision, HookDecision::Allow);
    assert_eq!(outcome.eager_changes.get("stop_attempts"), Some(&json!(3)));
    assert_eq!(
        outcome.eager_changes.get("fixture_saw_updated_attempt"),
        Some(&json!(true)),
        "the first rule pass must see the updated attempt count"
    );
}

#[tokio::test]
async fn waits_preserve_attempts_and_initialize_an_absent_counter() {
    let coordination = deliver(
        HookEventType::Stop,
        Some(SESSION),
        Some(WaitFixture {
            coordination_count: Some(2),
            ..WaitFixture::default()
        }),
        &[("stop_attempts", json!(2))],
    )
    .await;
    assert!(!coordination.eager_changes.contains_key("stop_attempts"));
    assert!(
        !coordination
            .eager_changes
            .contains_key("fixture_saw_updated_attempt")
    );

    for (agent_wait, expected) in [(true, 0), (false, 1)] {
        let agent = deliver(
            HookEventType::AfterAgent,
            Some(SESSION),
            Some(WaitFixture {
                coordination_count: None,
                agent_wait,
                ..WaitFixture::default()
            }),
            &[],
        )
        .await;
        assert_eq!(
            agent.eager_changes.get("stop_attempts"),
            Some(&json!(expected))
        );
    }
}

#[tokio::test]
async fn stops_without_bound_wait_evidence_or_effective_turn_end_do_not_charge() {
    let no_reads = || WaitFixture {
        forbid_reads: true,
        ..WaitFixture::default()
    };
    for (kind, session, fixture, vars) in [
        (HookEventType::Stop, None, Some(no_reads()), vec![]),
        (HookEventType::Stop, Some(SESSION), None, vec![]),
        (
            HookEventType::SubagentStop,
            Some(SESSION),
            Some(no_reads()),
            vec![],
        ),
        (
            HookEventType::Stop,
            Some(SESSION),
            Some(no_reads()),
            vec![("_compact_turn_end_bypass_pending", json!(true))],
        ),
    ] {
        let outcome = deliver(kind, session, fixture, &vars).await;
        assert!(
            !outcome.eager_changes.contains_key("stop_attempts"),
            "{kind:?}"
        );
        if !vars.is_empty() {
            assert_eq!(
                outcome
                    .eager_changes
                    .get("_compact_turn_end_bypass_pending"),
                Some(&json!(false))
            );
        }
    }
}

#[tokio::test]
async fn eligible_stop_charges_with_existing_response_overrides() {
    for (variable, decision) in [
        ("force_allow_stop", HookDecision::Allow),
        ("_handoff_turn_end_pending", HookDecision::Allow),
        ("tool_block_pending", HookDecision::Block),
    ] {
        let outcome = deliver(
            HookEventType::Stop,
            Some(SESSION),
            Some(WaitFixture::default()),
            &[(variable, json!(true))],
        )
        .await;
        assert_eq!(outcome.response.decision, decision, "{variable}");
        assert_eq!(outcome.eager_changes.get("stop_attempts"), Some(&json!(1)));
    }
}

const SESSION: Uuid = Uuid::from_u128(805);

async fn deliver(
    kind: HookEventType,
    session: Option<Uuid>,
    fixture: Option<WaitFixture>,
    vars: &[(&str, Value)],
) -> DriverOutcome {
    let probe = Arc::new(Probe::default());
    probe.persisted.lock().unwrap().extend(
        vars.iter()
            .map(|(key, value)| ((*key).into(), value.clone())),
    );
    let mut rule = note_row();
    rule.definition = Some(json!({
        "event": "turn_end",
        "mandatory": true,
        "when": "stop_attempts == 3",
        "effects": [{"type": "set_variable", "variable": "fixture_saw_updated_attempt", "value": true}],
    }));
    let driver = subject(vec![rule], probe, Arc::new(lifecycle(Seams::default())));
    let mut hook = event(SessionSource::Claude);
    hook.event_type = kind;
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut admission = Admission::default();
    let delivery = DriverInput {
        project: PassProject::Project(Uuid::from_u128(806)),
        ..input(&mut hook, session, &classes, &mut admission)
    };
    let outcome = match fixture {
        Some(fixture) => {
            let reads = fixture_wait_reads(WaitFixture { session, ..fixture });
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
    .expect("complete the admitted Stop delivery");

    assert_eq!(admission.0, 1);
    outcome
}
