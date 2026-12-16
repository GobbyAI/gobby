use std::sync::Arc;

use gobby_workflows::engine::driver::{DriverInput, PassProject, StopAnalysisHost};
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

async fn stop_response(kind: HookEventType, session: Option<Uuid>, message: &str) -> HookResponse {
    let probe = Arc::new(Probe::default());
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
    let reads = fixture_fact_reads();
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut admission = Admission::default();
    let outcome = driver
        .evaluate_with_stop_analysis(
            DriverInput {
                project: PassProject::Project(Uuid::from_u128(802)),
                ..input(&mut hook, session, &classes, &mut admission)
            },
            StopAnalysisHost {
                reads: &reads,
                project_path: None,
                execution_home: None,
                boot_at: OffsetDateTime::UNIX_EPOCH,
            },
        )
        .await
        .expect("complete the admitted fixture delivery");
    assert_eq!(admission.0, 1, "the driver releases the admission slot");
    outcome.response
}

#[tokio::test]
async fn admitted_stop_supplies_analysis_to_rule_policy() {
    let session = Some(Uuid::from_u128(801));
    let clean = stop_response(HookEventType::Stop, session, CLEAN_MESSAGE).await;
    assert_eq!(
        clean.decision,
        HookDecision::Allow,
        "the admitted Stop must use the analyzer's false fact for clean text",
    );

    let defect = stop_response(
        HookEventType::Stop,
        session,
        "The build failed. Should I fix it?",
    )
    .await;
    assert_eq!(defect.decision, HookDecision::Block);
    assert_eq!(defect.reason.as_deref(), Some(REASON));
}

#[tokio::test]
async fn stop_analysis_host_leaves_other_events_and_unbound_sessions_unchanged() {
    assert_eq!(
        stop_response(
            HookEventType::BeforeTool,
            Some(Uuid::from_u128(801)),
            CLEAN_MESSAGE
        )
        .await
        .decision,
        HookDecision::Allow,
    );
    assert_eq!(
        stop_response(HookEventType::Stop, None, CLEAN_MESSAGE)
            .await
            .decision,
        HookDecision::Block,
    );
}
