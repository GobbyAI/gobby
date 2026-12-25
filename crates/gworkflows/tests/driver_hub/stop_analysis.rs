use std::sync::Arc;

use gobby_workflows::engine::driver::{DriverInput, DriverOutcome, PassProject, StopAnalysisHost};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, HookEventType, HookResponse, SessionSource};
use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::driver_cases::{Admission, Probe, event, input, note_row, subject};
use crate::lifecycle_rewrite::{Seams, subject as lifecycle};
use crate::ownership_release::fixture_fact_reads;

const REASON: &str = "Fixture Stop rule saw an unaddressed defect";
const CLEAN_MESSAGE: &str = "The requested update is complete.";
const DEFECT_MESSAGE: &str = "The build failed. Should I fix it?";
const CACHE_KEY: &str = "_found_work_analysis_cache_key";
const SHIRK: &str = "_found_work_shirk";
const SHIRK_CONFIRMED: &str = "_found_work_shirk_confirmed";
const FAILURES: &str = "_found_work_terminal_validation_failures";
const BOUNDARY: &str = "_found_work_transcript_boundary";
const SESSION: Uuid = Uuid::from_u128(801);

async fn stop_response(kind: HookEventType, session: Option<Uuid>, message: &str) -> HookResponse {
    let reads = fixture_fact_reads(None, false);
    deliver(
        kind,
        session,
        message,
        Arc::new(Probe::default()),
        StopAnalysisHost {
            reads: &reads,
            project_path: None,
            execution_home: None,
            boot_at: OffsetDateTime::UNIX_EPOCH,
        },
    )
    .await
    .response
}

async fn deliver(
    kind: HookEventType,
    session: Option<Uuid>,
    message: &str,
    probe: Arc<Probe>,
    host: StopAnalysisHost<'_>,
) -> DriverOutcome {
    let mut rule = note_row();
    rule.definition = Some(json!({
        "event": "turn_end",
        "mandatory": true,
        "when": "found_work_shirk and not found_work_shirk_confirmed",
        "effects": [{ "type": "block", "reason": REASON }]
    }));
    let driver = subject(vec![rule], probe, Arc::new(lifecycle(Seams::default())));
    let mut hook = event(SessionSource::Claude);
    hook.event_type = kind;
    hook.data
        .insert("last_assistant_message".into(), json!(message));
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut admission = Admission::default();
    let outcome = driver
        .evaluate_with_stop_analysis(
            DriverInput {
                project: PassProject::Project(Uuid::from_u128(802)),
                ..input(&mut hook, session, &classes, &mut admission)
            },
            host,
        )
        .await
        .expect("complete the admitted fixture delivery");
    assert_eq!(admission.0, 1, "the driver releases the admission slot");
    outcome
}

#[tokio::test]
async fn admitted_stop_supplies_analysis_to_rule_policy() {
    let session = Some(SESSION);
    let clean = stop_response(HookEventType::Stop, session, CLEAN_MESSAGE).await;
    assert_eq!(
        clean.decision,
        HookDecision::Allow,
        "the admitted Stop must use the analyzer's false fact for clean text",
    );

    let defect = stop_response(HookEventType::Stop, session, DEFECT_MESSAGE).await;
    assert_eq!(defect.decision, HookDecision::Block);
    assert_eq!(
        defect
            .reason
            .as_deref()
            .and_then(|reason| reason.lines().last()),
        Some(REASON)
    );
}

#[tokio::test]
async fn stop_analysis_host_leaves_other_events_and_unbound_sessions_unchanged() {
    assert_eq!(
        stop_response(HookEventType::BeforeTool, Some(SESSION), CLEAN_MESSAGE)
            .await
            .decision,
        HookDecision::Allow,
    );
    assert_eq!(
        stop_response(HookEventType::Stop, None, CLEAN_MESSAGE)
            .await
            .decision,
        HookDecision::Allow,
        "a turn end with no session reads the found-work defaults (hooks.py:747-752)",
    );
}

#[tokio::test]
async fn confirmed_stop_persists_analysis_and_a_retry_uses_the_cache() {
    let probe = Arc::new(Probe::default());
    let reads = fixture_fact_reads(Some(true), false);
    let host = StopAnalysisHost {
        reads: &reads,
        project_path: None,
        execution_home: None,
        boot_at: OffsetDateTime::UNIX_EPOCH,
    };
    let first = deliver(
        HookEventType::Stop,
        Some(SESSION),
        DEFECT_MESSAGE,
        probe.clone(),
        host,
    )
    .await;
    assert_eq!(first.response.decision, HookDecision::Allow);
    assert!(
        first.eager_changes[CACHE_KEY]
            .as_str()
            .is_some_and(|key| !key.is_empty())
    );
    assert_eq!(first.eager_changes[SHIRK], json!(true));
    assert_eq!(first.eager_changes[SHIRK_CONFIRMED], json!(true));
    assert_eq!(first.eager_changes[FAILURES], json!([]));

    // An uncached run would use this missing confirmation and block the same text.
    let no_confirmation = fixture_fact_reads(None, false);
    let retry = deliver(
        HookEventType::Stop,
        Some(SESSION),
        DEFECT_MESSAGE,
        probe.clone(),
        StopAnalysisHost {
            reads: &no_confirmation,
            ..host
        },
    )
    .await;
    assert_eq!(retry.response.decision, HookDecision::Allow);
    assert!(retry.eager_changes.get(CACHE_KEY).is_none());
    assert_eq!(
        probe.persisted.lock().unwrap()[SHIRK_CONFIRMED],
        json!(true)
    );
}

#[tokio::test]
async fn unavailable_stop_analysis_leaves_facts_unknown_and_does_not_cache() {
    let reads = fixture_fact_reads(None, true);
    let outcome = deliver(
        HookEventType::Stop,
        Some(SESSION),
        CLEAN_MESSAGE,
        Arc::new(Probe::default()),
        StopAnalysisHost {
            reads: &reads,
            project_path: Some("/fixture/checkout"),
            execution_home: None,
            boot_at: OffsetDateTime::UNIX_EPOCH,
        },
    )
    .await;
    assert_eq!(outcome.response.decision, HookDecision::Block);
    for key in [CACHE_KEY, SHIRK, SHIRK_CONFIRMED, FAILURES, BOUNDARY] {
        assert!(
            !outcome.eager_changes.contains_key(key),
            "unexpected write to {key}"
        );
    }
}

#[tokio::test]
async fn plan_mode_and_spawned_stop_use_exempt_facts_without_analysis_writes() {
    let reads = fixture_fact_reads(None, false);
    for exempt in ["plan_mode", "is_spawned_agent"] {
        let probe = Arc::new(Probe::default());
        probe
            .persisted
            .lock()
            .unwrap()
            .insert(exempt.into(), json!(true));
        let outcome = deliver(
            HookEventType::Stop,
            Some(SESSION),
            DEFECT_MESSAGE,
            probe,
            StopAnalysisHost {
                reads: &reads,
                project_path: None,
                execution_home: None,
                boot_at: OffsetDateTime::UNIX_EPOCH,
            },
        )
        .await;
        assert_eq!(outcome.response.decision, HookDecision::Allow, "{exempt}");
        assert!(!outcome.eager_changes.contains_key(CACHE_KEY), "{exempt}");
    }
}
