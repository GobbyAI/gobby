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
