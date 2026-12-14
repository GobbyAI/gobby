use std::io;

use gobby_workflows::engine::allow_audit::complete;
use gobby_workflows::engine::driver::{DriverOutcome, RuleAuditRecord, RuleResult};
use gobby_workflows::engine::pass::Outcome;
use gobby_workflows::event::HookResponse;
use serde_json::{Map, Value, json};

const SESSION_ID: &str = "00000000-0000-0000-0000-00000000002a";
const TIMESTAMP: &str = "2026-01-02T03:04:05+00:00";

fn record(rule_name: &str, result: RuleResult) -> RuleAuditRecord {
    RuleAuditRecord {
        rule_name: rule_name.into(),
        result,
        event: "stop".into(),
        session_id: SESSION_ID.into(),
        latency_ms: 1.25,
    }
}

fn completed_note(audit_records: Vec<RuleAuditRecord>) -> DriverOutcome {
    DriverOutcome {
        response: HookResponse {
            context: Some("fixture note".into()),
            ..HookResponse::default()
        },
        eager_changes: Map::from_iter([("fixture_seen".into(), json!(true))]),
        staged_effects: Default::default(),
        outcome: Outcome::MatchedAllow,
        audit_records,
        observed_claim_task_id: None,
    }
}

#[test]
fn emits_one_allow_line_with_the_python_fields() {
    let mut lines = Vec::new();
    complete(
        completed_note(vec![
            record("fixture-note", RuleResult::Allow),
            record("fixture-deny", RuleResult::Block),
        ]),
        TIMESTAMP,
        |line| {
            lines.push(line);
            Ok(())
        },
    );

    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].lines().count(), 1);
    let decoded: Value = serde_json::from_str(&lines[0]).expect("audit line is JSON");
    assert_eq!(
        decoded,
        json!({
            "event": "stop",
            "latency_ms": 1.25,
            "result": "allow",
            "rule_name": "fixture-note",
            "session_id": SESSION_ID,
            "timestamp": TIMESTAMP,
        }),
    );
}

#[test]
fn writer_failure_preserves_the_completed_note_and_delta() {
    let mut attempts = 0;
    let completed = complete(
        completed_note(vec![record("fixture-note", RuleResult::Allow)]),
        TIMESTAMP,
        |_| {
            attempts += 1;
            Err(io::Error::other("fixture writer failed"))
        },
    );

    assert_eq!(attempts, 1);
    assert_eq!(completed.outcome, Outcome::MatchedAllow);
    assert_eq!(completed.response.context.as_deref(), Some("fixture note"));
    assert_eq!(
        completed.eager_changes.get("fixture_seen"),
        Some(&json!(true))
    );
}
