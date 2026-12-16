#[path = "support/closure_vectors.rs"]
mod closure_vectors;

use closure_vectors::{Decision, Subject, Vector, manifest, subject, vector};
use gobby_workflows::condition::value::Value;
use gobby_workflows::condition::{
    Args, Condition, ConditionError, HelperError, HelperFuture, Scope,
};
use serde_json::json;
use std::collections::BTreeSet;

#[tokio::test]
async fn missing_subscript_key_is_redacted_in_default_scope() {
    struct DefaultScope;

    impl Scope for DefaultScope {
        fn variable(&self, _: &str) -> Option<Value> {
            None
        }

        fn has_function(&self, _: &str) -> bool {
            false
        }

        fn call<'a>(&'a mut self, _: &'a str, _: Args) -> HelperFuture<'a> {
            Box::pin(std::future::ready(Err(HelperError::Exception)))
        }
    }

    let condition = Condition::prepare("{}['synthetic-sensitive-key']", &|_: &str| false)
        .expect("valid subscript");
    let result = condition.evaluate(&mut DefaultScope).await;
    assert!(matches!(result, Err(ConditionError::Deterministic(error))
        if error.reason == "dictionary key is absent"));
    assert!(!format!("{result:?}").contains("synthetic-sensitive-key"));
}

fn assert_replay(policy: &impl Subject, case: &Vector) {
    let actual = policy.evaluate(&case.snapshot, &case.agent, &case.rules);
    let expected = &case.expected;
    let id = &case.case_id;
    assert_eq!(actual.blockers, expected.blockers, "{id}: ordered blockers");
    assert_eq!(actual.allowed, expected.allowed, "{id}: allowed");
    assert_eq!(
        actual.policy_revision, expected.policy_revision,
        "{id}: policy digest"
    );
    assert_eq!(
        actual.snapshot_revision, expected.snapshot_revision,
        "{id}: snapshot digest"
    );
}

#[test]
fn rec_pilot_close_and_land_decisions_replay() {
    let manifest = manifest();
    assert_eq!(manifest.cases.len(), 92, "recorded cases");
    assert_eq!(manifest.excluded.len(), 5, "upstream exclusions");
    let mut cases: Vec<_> = manifest
        .cases
        .iter()
        .map(|entry| vector(&entry.case_id))
        .collect();
    let ids: BTreeSet<_> = cases.iter().map(|case| case.case_id.as_str()).collect();
    assert_eq!(ids.len(), cases.len(), "unique recorded cases");
    assert!(
        manifest
            .excluded
            .iter()
            .all(|id| !ids.contains(id.as_str()))
    );
    let events: BTreeSet<_> = cases
        .iter()
        .map(|case| case.snapshot["event"].as_str())
        .collect();
    assert_eq!(
        events,
        BTreeSet::from([Some("task_close"), Some("task_land")])
    );

    // Pin the RED to the first captured refusal's ordered blockers.
    cases.sort_by_key(|case| case.expected.blockers.is_empty());
    let policy = subject();
    for case in &cases {
        assert_replay(&policy, case);
    }
}

#[test]
fn closure_bad_policy_fails_closed_and_runs_no_effects() {
    let policy = subject();
    assert_replay(&policy, &vector("closure_when_exception_blocked"));

    let case = vector("closure_block_effect_allowed");
    assert_replay(&policy, &case);
    let mut rule = case
        .rules
        .iter()
        .find(|row| row["name"] == "synthetic-closure-block_effect")
        .expect("captured selected rule")
        .clone();
    rule["definition_json"]["when"] = json!("False");
    assert!(
        policy
            .evaluate(&case.snapshot, &case.agent, &[rule.clone()])
            .allowed
    );

    rule["definition_json"]["effects"] =
        json!([{"type":"set_variable","variable":"synthetic","value":true}]);
    let denied = policy.evaluate(&case.snapshot, &case.agent, &[rule]);
    assert!(!denied.allowed);
    assert_eq!(
        denied.blockers,
        [
            "Invalid closure rule synthetic-closure-block_effect: task_close effects allow only block, reason and when"
        ]
    );
}

fn expect_policy_change(original: &Decision, changed: Decision, field: &str) {
    assert_ne!(
        original.policy_revision, changed.policy_revision,
        "{field}: policy digest"
    );
    assert_ne!(
        original.snapshot_revision, changed.snapshot_revision,
        "{field}: snapshot digest"
    );
}

#[test]
fn closure_masks_superseded_records_and_preserves_digest_bytes() {
    let policy = subject();
    for family in [
        "root_all_attestations",
        "root_attestations",
        "helper_latest_attestation",
        "helper_holds_capability",
        "helper_paths_match",
    ] {
        for outcome in ["allowed", "blocked"] {
            assert_replay(&policy, &vector(&format!("closure_{family}_{outcome}")));
        }
    }
    let manifest = manifest();
    assert_eq!(manifest.derived.len(), 1, "derived vector count");
    let case = vector(&manifest.derived[0].case_id);
    assert!(
        case.expected.blockers.len() > 1,
        "ordered multi-blocker digest vector"
    );
    assert_replay(&policy, &case);

    let mut agent = case.agent.clone();
    agent["description"] = json!("Changed synthetic agent");
    expect_policy_change(
        &case.expected,
        policy.evaluate(&case.snapshot, &agent, &case.rules),
        "agent",
    );

    let row = case
        .rules
        .iter()
        .position(|row| row["name"] == "synthetic-closure-block_effect")
        .expect("captured selected rule");
    for (field, value) in [
        ("id", json!("00000000-0000-4000-8000-000000000999")),
        ("name", json!("synthetic-closure-renamed")),
        ("priority", json!(999)),
        (
            "definition_json",
            json!({"event":"task_close", "effects":[{"type":"block","reason":"changed"}]}),
        ),
    ] {
        let mut rules = case.rules.clone();
        rules[row][field] = value;
        expect_policy_change(
            &case.expected,
            policy.evaluate(&case.snapshot, &case.agent, &rules),
            field,
        );
    }
    let mut rules = case.rules.clone();
    rules.swap(0, row);
    let reordered = policy.evaluate(&case.snapshot, &case.agent, &rules);
    assert_eq!(
        case.expected.blockers, reordered.blockers,
        "selection canonicalizes input order"
    );
    assert_eq!(
        case.expected.policy_revision, reordered.policy_revision,
        "canonical selected row order"
    );
    assert_eq!(
        case.expected.snapshot_revision, reordered.snapshot_revision,
        "canonical snapshot digest"
    );

    let mut snapshot = case.snapshot.clone();
    snapshot["reason"] = json!("Changed synthetic snapshot");
    let changed = policy.evaluate(&snapshot, &case.agent, &case.rules);
    assert_eq!(
        case.expected.policy_revision, changed.policy_revision,
        "snapshot-only policy digest"
    );
    assert_ne!(
        case.expected.snapshot_revision, changed.snapshot_revision,
        "snapshot-only snapshot digest"
    );
}
