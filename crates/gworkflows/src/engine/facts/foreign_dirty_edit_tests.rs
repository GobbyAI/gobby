//! Exact result and ordered-read comparison against the Python producer.

use std::collections::VecDeque;
use std::sync::Mutex;

use serde::Deserialize;
use serde_json::{Map, Value};

use super::ownership_oracle_tests::{FakeReads, Step};
use super::{DirtyEditConflict, DirtyEditInput, foreign_dirty_edit_conflict};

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
    let fixture = include_str!("../../../tests/fixtures/rule_1h_facts/foreign_dirty_edit.jsonl");
    let mut compared = 0;
    for line in fixture.lines() {
        let case: Case = serde_json::from_str(line).expect("valid dirty-edit ownership row");
        let reads = FakeReads {
            name: &case.name,
            steps: Mutex::new(case.steps),
        };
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
