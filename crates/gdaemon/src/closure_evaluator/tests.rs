//! Red D41: the worker adapter for gtasks' `ClosureEvaluator` sends the rows the closing
//! transaction holds to one worker op and reads back Python's typed `ClosureDecision`.
//! Every other outcome fails closed: a missed deadline is `TimedOut`, and transport,
//! refusal and decode failures are `Failed` with generic text that carries no worker text.

use std::time::Duration;

use gobby_core::family::{ConfigEpoch, ContextParts, Extensions, FamilyContext, config_channel};
use gobby_core::route_family::RouteFamily;
use gobby_tasks::closure::{
    ClosureDecision, ClosureEvaluationError, ClosureEvaluator, ClosureSnapshot,
};
use gobby_tasks::family::TasksFamily;
use serde_json::{Map, Value, json};
use tokio::sync::watch;
use tokio::time::Instant;

use super::{EVALUATION_BOUND, WorkerClosureEvaluator};
use crate::lifecycle::worker_exchange::INVOKE_DEADLINE;
use crate::lifecycle::worker_ops::tests::{Answer, FakeWorker, Rig, rig};
use crate::lifecycle::worker_ops::{WorkerOpClient, WorkerOps};

const SENTINEL: &str = "private-worker-text-d41";

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("not an object: {other}"),
    }
}

fn snapshot() -> ClosureSnapshot {
    ClosureSnapshot {
        event: "task_close".to_owned(),
        task: object(json!({"id": "d4100000-0000-4000-8000-000000000001"})),
        caller: object(json!({"session_id": "d4100000-0000-4000-8000-000000000002"})),
        reason: "done".to_owned(),
        attestations: Vec::new(),
        facts: object(json!({"synthetic_fact": true})),
    }
}

fn agent() -> Value {
    json!({
        "name": "synthetic-author",
        "prompts": {"agent": "Synthetic."},
        "workflows": {"rule_selectors": {"include": ["tag:synthetic-closure"]}},
    })
}

fn rules() -> Vec<Value> {
    vec![json!({
        "id": "d4100000-0000-4000-8000-000000000003",
        "project_id": null,
        "name": "synthetic-block",
        "description": null,
        "enabled": true,
        "enabled_pinned": false,
        "priority": 10,
        "sources": [],
        "definition_json": {
            "event": "task_close",
            "effects": [{"type": "block", "reason": "synthetic reason"}],
        },
        "source": "installed",
        "tags": ["synthetic-closure"],
        "created_at": "2026-01-01T00:00:00Z",
        "updated_at": "2026-01-01T00:00:00Z",
        "deleted_at": null,
    })]
}

fn attached(rig: &Rig) -> WorkerClosureEvaluator<FakeWorker> {
    WorkerClosureEvaluator(WorkerOps::new(watch::channel(Some(rig.ops.clone())).1))
}

async fn evaluate(
    evaluator: &WorkerClosureEvaluator<FakeWorker>,
) -> Result<ClosureDecision, ClosureEvaluationError> {
    evaluator.evaluate(&snapshot(), &agent(), &rules()).await
}

#[tokio::test(start_paused = true)]
async fn tasks_family_uses_the_worker_evaluator_supplied_at_startup() {
    let rig = rig([Answer::Reply(decision(false, &["first", "second"]))]);
    let family = TasksFamily::new();
    assert!(family.closure_evaluator().is_none());

    let mut extensions = Extensions::new();
    extensions.insert(attached(&rig).family_port());
    let (config_publisher, config) = config_channel(ConfigEpoch::unpublished());
    let unbound = FamilyContext::unconfigured();
    let bound = FamilyContext::new(ContextParts {
        publisher: unbound.publisher(),
        backend: None,
        lease: None,
        budget: None,
        serve_pool: None,
        config,
        home: unbound.home().to_owned(),
        degraded: Default::default(),
        config_publisher,
        startup: None,
        extensions,
    });
    RouteFamily::<()>::start(&family, &bound).await.unwrap();
    let evaluator = family.closure_evaluator().expect("Tasks family evaluator");
    let result = evaluator
        .evaluate(&snapshot(), &agent(), &rules())
        .await
        .unwrap();
    assert!(!result.allowed);
    assert_eq!(result.blockers, ["first", "second"]);
    assert_eq!(rig.worker.frames().len(), 1);

    RouteFamily::<()>::start(&family, &unbound).await.unwrap();
    assert!(family.closure_evaluator().is_none());
}

fn decision(allowed: bool, blockers: &[&str]) -> Value {
    json!({
        "_type": "ClosureDecision",
        "allowed": allowed,
        "blockers": blockers,
        "policy_revision": "synthetic-policy-revision",
        "snapshot_revision": "synthetic-snapshot-revision",
    })
}

/// Fails the test unless `outcome` is `Failed` with text that names no worker text.
fn assert_generic_failure(outcome: Result<ClosureDecision, ClosureEvaluationError>, case: &str) {
    match outcome {
        Err(ClosureEvaluationError::Failed(text)) => {
            assert!(
                !text.contains(SENTINEL),
                "{case}: worker text leaked: {text}"
            );
        }
        other => panic!("{case}: expected a generic failure, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn the_op_receives_the_held_rows_and_its_typed_answer_keeps_blocker_order() {
    let rig = rig([Answer::Reply(decision(
        false,
        &["second synthetic blocker", "first synthetic blocker"],
    ))]);
    let answer = evaluate(&attached(&rig)).await;
    assert_eq!(
        answer.expect("a typed answer is a decision"),
        ClosureDecision {
            allowed: false,
            blockers: vec![
                "second synthetic blocker".to_owned(),
                "first synthetic blocker".to_owned(),
            ],
            policy_revision: "synthetic-policy-revision".to_owned(),
            snapshot_revision: "synthetic-snapshot-revision".to_owned(),
        }
    );
    assert_eq!(
        rig.worker.frames(),
        [(
            "evaluate_closure_policy".to_owned(),
            json!({
                "snapshot": serde_json::to_value(snapshot()).unwrap(),
                "agent": agent(),
                "rules": rules(),
            }),
        )],
        "one invoke carries exactly the snapshot, definition and rule rows"
    );
}

#[tokio::test(start_paused = true)]
async fn an_allowing_answer_allows() {
    let rig = rig([Answer::Reply(decision(true, &[]))]);
    let answer = evaluate(&attached(&rig)).await.expect("a typed answer");
    assert!(answer.allowed);
    assert!(answer.blockers.is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_op_times_out_at_the_bound() {
    let rig = rig([Answer::Wedged]);
    let started = Instant::now();
    let answer = evaluate(&attached(&rig)).await;
    assert!(
        matches!(answer, Err(ClosureEvaluationError::TimedOut)),
        "{answer:?}"
    );
    assert_eq!(EVALUATION_BOUND, Duration::from_secs(300));
    assert_eq!(EVALUATION_BOUND, INVOKE_DEADLINE);
    assert_eq!(started.elapsed(), EVALUATION_BOUND);
}

#[tokio::test(start_paused = true)]
async fn transport_and_refusal_failures_fail_closed_with_generic_text() {
    let cases = [
        ("lost channel", Answer::Lost),
        ("malformed frame", Answer::Malformed),
        ("missing result", Answer::MissingResult),
        ("op failed", Answer::Error("op_failed", SENTINEL)),
        (
            "unregistered op",
            Answer::Error("unknown_command", SENTINEL),
        ),
        ("worker not ready", Answer::Error("not_ready", SENTINEL)),
        (
            "worker unusable",
            Answer::Error("worker_unusable", SENTINEL),
        ),
        (
            "invalid request",
            Answer::Error("invalid_request", SENTINEL),
        ),
    ];
    for (case, failure) in cases {
        let rig = rig([failure]);
        assert_generic_failure(evaluate(&attached(&rig)).await, case);
    }
    let unattached = WorkerClosureEvaluator(WorkerOps::new(
        watch::channel(None::<WorkerOpClient<FakeWorker>>).1,
    ));
    assert_generic_failure(evaluate(&unattached).await, "no worker attached");
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_is_not_a_typed_decision_fails_closed() {
    let mut untyped = decision(true, &[]);
    untyped.as_object_mut().unwrap().remove("_type");
    let mut other_type = decision(true, &[]);
    other_type["_type"] = json!("SomethingElse");
    let mut missing_revision = decision(true, &[]);
    missing_revision
        .as_object_mut()
        .unwrap()
        .remove("snapshot_revision");
    let mut textual_allowed = decision(true, &[]);
    textual_allowed["allowed"] = json!("true");
    let mut numeric_blocker = decision(false, &[]);
    numeric_blocker["blockers"] = json!([1]);
    let cases = [
        ("null", Value::Null),
        ("untyped", untyped),
        ("other type", other_type),
        ("missing revision", missing_revision),
        ("textual allowed", textual_allowed),
        ("numeric blocker", numeric_blocker),
        // Python's decision is `allowed = not blockers` (closure_policy.py:86-91).
        ("allowed with a blocker", decision(true, &[SENTINEL])),
        ("refused without a blocker", decision(false, &[])),
        ("worker text", json!(SENTINEL)),
    ];
    for (case, reply) in cases {
        let rig = rig([Answer::Reply(reply)]);
        assert_generic_failure(evaluate(&attached(&rig)).await, case);
    }
}

#[cfg(unix)]
#[path = "tests/production_binding.rs"]
mod production_binding;
