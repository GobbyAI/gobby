#[path = "support/driver_cases.rs"]
pub mod driver_cases;
#[path = "support/observer_reads.rs"]
pub mod observer_reads;

use std::collections::BTreeSet;
use std::sync::Mutex;

use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use observer_reads::{FIXTURE_SESSION, Read, ReadCall, ScriptedReads};
use serde_json::{Value, json};

mod lifecycle_fixtures {
    pub use gobby_workflows::engine::observers::{ObservationKind, ObserverResult, Observers};
    use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};

    pub fn hook(kind: HookEventType) -> HookEvent {
        let mut event = crate::driver_cases::event(SessionSource::Codex);
        event.event_type = kind;
        event
    }
}

mod subject {
    use gobby_workflows::engine::observers::task_bindings::{
        pending_native_failure_candidates, retire_native_failures,
    };

    use super::{BTreeSet, FIXTURE_SESSION, HookEvent, Read, ScriptedReads};

    pub async fn candidates(reads: &ScriptedReads, event: &HookEvent) -> Read<BTreeSet<String>> {
        pending_native_failure_candidates(reads, FIXTURE_SESSION, event).await
    }

    pub async fn retire(
        reads: &ScriptedReads,
        event: &HookEvent,
        failed: &BTreeSet<String>,
    ) -> Read<()> {
        retire_native_failures(reads, FIXTURE_SESSION, event, failed).await
    }
}

fn ids(values: &[&str]) -> BTreeSet<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn admitted() -> HookEvent {
    let mut hook = observer_reads::event(
        HookEventType::BeforeTool,
        SessionSource::Codex,
        json!({
            "verification_execution_id": "current",
            "transcript_path": "/fixture/transcript.jsonl"
        }),
    );
    hook.metadata
        .insert("_native_hook_type".into(), json!("PreToolUse"));
    hook.metadata
        .insert("_native_shell_outer_call_id".into(), json!("outer-current"));
    hook.session_id = FIXTURE_SESSION.to_string();
    hook
}

fn fixture() -> ScriptedReads {
    let stored = json!({
        "task_tool_bindings": {
            "codex:retire": {"pending":true,"native_outer_call_id":"outer-retire"},
            "codex:current": {"pending":true,"native_outer_call_id":"outer-current"},
            "codex:background": {"pending":true,"background":true,"native_outer_call_id":"outer-background"},
            "codex:alias": {"pending":true,"aliases":["codex:session:hold"],"native_outer_call_id":"outer-alias"},
            "codex:duplicate": {"pending":true,"native_outer_call_id":"outer-duplicate"},
            "codex:duplicate-settled": {"pending":false,"native_outer_call_id":"outer-duplicate"},
            "codex:changed": {"pending":true,"native_outer_call_id":"outer-changed"},
            "codex:settled": {"pending":false,"native_outer_call_id":"outer-settled"}
        },
        "claimed_shell_snapshots": {"retire":{"proof":1},"current":{"proof":2},"changed":{"proof":3}},
        "worktree_shell_calls": {"retire":{"proof":1},"current":{"proof":2},"changed":{"proof":3}},
        "git_operation_ownership": {
            "/retire": {"pending":true,"call_id":"retire","previous":{"identity":"previous"}},
            "/drop": {"pending":true,"call_id":"retire"},
            "/finished": {"pending":false,"call_id":"retire","identity":"finished"},
            "/current": {"pending":true,"call_id":"current"},
            "/changed": {"pending":true,"call_id":"changed"},
            "/unrelated": {"pending":true,"call_id":"unrelated"}
        },
        "task_edited_files": {"fixture.rs":{"task_id":"fixture-task"}}
    });
    ScriptedReads {
        stored: Mutex::new(stored.as_object().expect("fixture map").clone()),
        ..Default::default()
    }
}

#[tokio::test]
async fn native_failure_candidates_exclude_current_ambiguous_and_ineligible_calls() {
    let reads = fixture();
    let hook = admitted();
    assert_eq!(
        subject::candidates(&reads, &hook).await,
        Read::Available(ids(&["outer-retire", "outer-changed"]))
    );
    assert!(matches!(
        reads.calls().as_slice(),
        [ReadCall::Subset { .. }]
    ));
    assert_eq!(reads.asked_ids(), [FIXTURE_SESSION]);
}

#[tokio::test]
async fn proven_native_failure_retires_only_eligible_calls_in_one_locked_mutation() {
    let reads = fixture();
    let hook = admitted();
    let mut expected = Value::Object(reads.stored.lock().expect("fixture store").clone());
    expected["task_tool_bindings"]["codex:changed"]["background"] = json!(true);
    *reads.stored.lock().expect("fixture store") =
        expected.as_object().expect("fixture map").clone();

    let failed = ids(&[
        "outer-retire",
        "outer-current",
        "outer-background",
        "outer-alias",
        "outer-duplicate",
        "outer-changed",
        "missing",
    ]);
    assert_eq!(
        subject::retire(&reads, &hook, &failed).await,
        Read::Available(())
    );
    expected["task_tool_bindings"]["codex:retire"]["pending"] = json!(false);
    expected["task_tool_bindings"]["codex:retire"]["abandoned"] = json!(true);
    for key in ["claimed_shell_snapshots", "worktree_shell_calls"] {
        expected[key]
            .as_object_mut()
            .expect("fixture snapshots")
            .remove("retire");
    }
    expected["git_operation_ownership"]["/retire"] = json!({"identity":"previous"});
    expected["git_operation_ownership"]
        .as_object_mut()
        .expect("fixture operations")
        .remove("/drop");
    assert_eq!(
        Value::Object(reads.stored.lock().expect("fixture store").clone()),
        expected
    );
    assert!(
        matches!(reads.calls().as_slice(), [ReadCall::Mutate { keys }] if keys == &[
            "task_tool_bindings", "claimed_shell_snapshots", "worktree_shell_calls",
            "git_operation_ownership", "task_selection_history"
        ])
    );
    assert_eq!(reads.asked_ids(), [FIXTURE_SESSION]);

    assert_eq!(
        subject::retire(&reads, &hook, &failed).await,
        Read::Available(())
    );
    assert_eq!(
        Value::Object(reads.stored.lock().expect("fixture store").clone()),
        expected,
        "retry is idempotent"
    );
}

#[tokio::test]
async fn native_failure_retirement_propagates_store_refusal_without_partial_changes() {
    let reads = ScriptedReads {
        mutate: Read::Deadline,
        ..fixture()
    };
    let original = reads.stored.lock().expect("fixture store").clone();
    assert_eq!(
        subject::retire(&reads, &admitted(), &ids(&["outer-retire"])).await,
        Read::Deadline
    );
    assert_eq!(*reads.stored.lock().expect("fixture store"), original);
}
