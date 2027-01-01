//! Exact result and ordered-read comparison against the Python producer.

use std::collections::VecDeque;

use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::ownership_oracle_tests::{FakeReads, Step};
use super::{DirtyEditConflict, DirtyEditInput, foreign_dirty_edit_conflict};

const FIXTURE: &str =
    include_str!("../../../tests/fixtures/rule_1h_facts/foreign_dirty_edit.jsonl");

#[derive(Deserialize)]
struct Case {
    name: String,
    input: Input,
    steps: VecDeque<Step>,
    answer: DirtyEditConflict,
}

#[derive(Deserialize)]
struct Input {
    cwd: Option<String>,
    session_id: String,
    project_id: String,
    execution_id: Option<String>,
    canonical_tool_kind: String,
    shell_tool: bool,
    paths: Map<String, Value>,
    variables: Option<Map<String, Value>>,
}

impl Input {
    fn borrowed(&self) -> DirtyEditInput<'_> {
        DirtyEditInput {
            write_tool: self.canonical_tool_kind == "write",
            shell_tool: self.shell_tool,
            cwd: self.cwd.as_deref(),
            session_id: &self.session_id,
            project_id: &self.project_id,
            execution_id: self.execution_id.as_deref(),
            paths: &self.paths,
            variables: self.variables.as_ref(),
        }
    }
}

#[tokio::test]
async fn foreign_dirty_edit_matches_python() {
    let mut compared = 0;
    for line in FIXTURE.lines() {
        let case: Case = serde_json::from_str(line).expect("valid dirty-edit ownership row");
        let reads = FakeReads::scripted(&case.name, case.steps);
        let result = foreign_dirty_edit_conflict(&reads, case.input.borrowed()).await;
        assert_eq!(result, case.answer, "{}", case.name);
        let unread = reads.steps.into_inner().unwrap();
        assert!(
            unread.is_empty(),
            "{}: first unread call was {}",
            case.name,
            unread.front().unwrap().call,
        );
        compared += 1;
    }
    assert_eq!(compared, 34);
}

fn epoch_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after the epoch")
        .as_secs_f64()
}

/// The answer of the recorded row `name` when the session's own calls are `calls`.
async fn answer_with_calls(name: &str, calls: Value) -> (DirtyEditConflict, DirtyEditConflict) {
    let mut case = FIXTURE
        .lines()
        .map(|line| serde_json::from_str::<Case>(line).expect("valid dirty-edit ownership row"))
        .find(|case| case.name == name)
        .expect("recorded dirty-edit row");
    case.input
        .variables
        .get_or_insert_default()
        .insert("worktree_shell_calls".into(), calls);
    let reads = FakeReads::scripted(name, case.steps);
    let result = foreign_dirty_edit_conflict(&reads, case.input.borrowed()).await;
    assert!(reads.steps.into_inner().unwrap().is_empty());
    (result, case.answer)
}

#[tokio::test]
async fn an_unowned_path_names_an_earlier_call_that_is_not_settled() {
    const HINT: &str = "An earlier call from this session is still unsettled in this checkout. Edit credit may be pending. Retry once after that call settles. If the edit is still blocked, report the path.\n";
    let now = epoch_now();
    let open = |root: &str| json!({"root": root, "started_at": now - 5.0});
    let stale = json!({"root": "/main", "started_at": now - 900.0});
    let ended = json!({"root": "/main", "started_at": now - 900.0, "completed_at": now});
    for (case, id, call, hinted) in [
        ("open", "edit:earlier:/main", open("/main"), true),
        ("ended, credit due", "shell", ended, true),
        ("other root", "edit:earlier:/other", open("/other"), false),
        ("own edit", "edit:oracle-write:/main", open("/main"), false),
        ("own call", "oracle-write", open("/main"), false),
        ("stale", "edit:earlier:/main", stale, false),
    ] {
        let calls = json!({(id): call});
        let (result, mut expected) = answer_with_calls("dirty_without_owner", calls).await;
        if hinted {
            let at = expected
                .reason
                .find("Unowned paths may come")
                .expect("reporting guidance");
            expected.reason.insert_str(at, HINT);
        }
        assert_eq!(result, expected, "{case}");
    }
}

#[tokio::test]
async fn an_unsettled_call_leaves_the_refusal_of_an_owned_path_unchanged() {
    let now = epoch_now();
    let calls = json!({"shell": {"root": "/main", "started_at": now, "completed_at": now}});
    let (result, expected) = answer_with_calls("foreign_owner", calls).await;
    assert!(expected.reason.contains(" — session "));
    assert!(!expected.reason.contains("no live session owns it"));
    assert_eq!(result, expected);
}

#[tokio::test]
async fn an_unavailable_fingerprint_does_not_grant_dirty_edit_ownership() {
    let mut case = FIXTURE
        .lines()
        .map(|line| serde_json::from_str::<Case>(line).expect("valid dirty-edit ownership row"))
        .find(|case| case.name == "dirty_without_owner")
        .expect("Python's unowned dirty path response");
    case.input.variables = Some(Map::from_iter([
        ("session_dirty_files".into(), json!(["a.rs"])),
        (
            "task_edited_checkout_hashes".into(),
            json!({"task-10": {"/main": {"a.rs": "mine"}}}),
        ),
    ]));
    let owners = case
        .steps
        .iter()
        .position(|step| step.call[0] == "owners")
        .expect("owner lookup follows the caller's fingerprint read");
    let unavailable = serde_json::from_value(json!({
        "call": ["fingerprints", "/main", ["a.rs"]],
        "reply": {"a.rs": {"unavailable": true}},
    }))
    .expect("unavailable fingerprint step");
    case.steps.insert(owners, unavailable);
    let carriers = case.steps.back_mut().expect("claimed-carrier read");
    assert_eq!(carriers.call[0], "carriers");
    *carriers = serde_json::from_value(json!({
        "call": carriers.call,
        "reply": {"task_ids": ["task-10"], "paths": []},
    }))
    .expect("an active claim without matching fingerprints carries no paths");

    let reads = FakeReads::scripted("unavailable ownership fingerprint", case.steps);
    let result = foreign_dirty_edit_conflict(&reads, case.input.borrowed()).await;
    assert_eq!(result, case.answer);
    assert!(reads.steps.into_inner().unwrap().is_empty());
}
