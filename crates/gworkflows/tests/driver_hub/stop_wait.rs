use std::sync::Arc;

use gobby_workflows::engine::driver::{DriverInput, PassProject, StopAnalysisHost};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use gobby_workflows::event::{HookDecision, SessionSource};
use serde_json::json;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::driver_cases::{Admission, Probe, event, input, note_row, subject};
use crate::lifecycle_rewrite::{Seams, subject as lifecycle};
use crate::ownership_release::{WaitFixture, fixture_wait_reads};

const SESSION: Uuid = Uuid::from_u128(803);
const WAIT_WITNESS: &str = "fixture_saw_admitted_wait";

#[tokio::test]
async fn admitted_stop_projects_durable_wait_facts() {
    let probe = Arc::new(Probe::default());
    probe
        .persisted
        .lock()
        .unwrap()
        .insert("_active_coordination_wait_count".into(), json!(0));
    let mut rule = note_row();
    rule.definition = Some(json!({
        "event": "turn_end",
        "mandatory": true,
        "when": "_has_active_coordination_wait and _active_coordination_wait_count == 2 and not _has_active_agent_wait and _has_durable_stop_wait",
        "effects": [{"type": "set_variable", "variable": WAIT_WITNESS, "value": true}],
    }));
    let driver = subject(vec![rule], probe, Arc::new(lifecycle(Seams::default())));
    let reads = fixture_wait_reads(WaitFixture {
        session: Some(SESSION),
        coordination_count: Some(2),
        ..WaitFixture::default()
    });
    let mut hook = event(SessionSource::Claude);
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut admission = Admission::default();
    let outcome = driver
        .evaluate_with_stop_analysis(
            DriverInput {
                project: PassProject::Project(Uuid::from_u128(804)),
                ..input(&mut hook, Some(SESSION), &classes, &mut admission)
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
    assert_eq!(admission.0, 1);
    assert_eq!(outcome.response.decision, HookDecision::Allow);
    assert_eq!(
        outcome.eager_changes.get(WAIT_WITNESS),
        Some(&json!(true)),
        "the rule must observe the admitted session's durable wait facts"
    );
    assert!(
        !outcome
            .eager_changes
            .contains_key("_active_coordination_wait_count")
    );
}
