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

#[tokio::test]
async fn ordinary_stop_charges_one_attempt_before_rules() {
    let session = Uuid::from_u128(805);
    let probe = Arc::new(Probe::default());
    probe
        .persisted
        .lock()
        .unwrap()
        .insert("stop_attempts".into(), json!(2));
    let mut rule = note_row();
    rule.definition = Some(json!({
        "event": "turn_end",
        "mandatory": true,
        "when": "stop_attempts == 3",
        "effects": [{"type": "set_variable", "variable": "fixture_saw_updated_attempt", "value": true}],
    }));
    let driver = subject(vec![rule], probe, Arc::new(lifecycle(Seams::default())));
    let reads = fixture_wait_reads(WaitFixture {
        session: Some(session),
        ..WaitFixture::default()
    });
    let mut hook = event(SessionSource::Claude);
    let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
    let mut admission = Admission::default();
    let outcome = driver
        .evaluate_with_stop_analysis(
            DriverInput {
                project: PassProject::Project(Uuid::from_u128(806)),
                ..input(&mut hook, Some(session), &classes, &mut admission)
            },
            StopAnalysisHost {
                reads: &reads,
                project_path: None,
                execution_home: None,
                boot_at: OffsetDateTime::UNIX_EPOCH,
            },
        )
        .await
        .expect("complete the admitted Stop delivery");

    assert_eq!(admission.0, 1);
    assert_eq!(outcome.response.decision, HookDecision::Allow);
    assert_eq!(
        outcome.eager_changes.get("stop_attempts"),
        Some(&json!(3)),
        "the ordinary Stop must charge exactly one attempt"
    );
    assert_eq!(
        outcome.eager_changes.get("fixture_saw_updated_attempt"),
        Some(&json!(true)),
        "the first rule pass must see the updated attempt count"
    );
}
