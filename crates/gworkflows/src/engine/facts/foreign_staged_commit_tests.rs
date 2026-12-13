use std::collections::VecDeque;
use std::sync::Mutex;

use serde::Deserialize;
use serde_json::{Map, Value};

use super::{StagedCommitConflict, StagedCommitInput, foreign_staged_commit_conflict};
use crate::engine::facts::foreign_dirty_edit::ownership_oracle_tests::{FakeReads, Step};

#[derive(Deserialize)]
struct Case {
    name: String,
    input: Input,
    steps: VecDeque<Step>,
    answer: StagedCommitConflict,
}

#[derive(Deserialize)]
struct Input {
    shell_tool: bool,
    undecodable_input: bool,
    command: String,
    cwd: Option<String>,
    project_path: String,
    session_id: String,
    variables: Option<Map<String, Value>>,
}

impl Input {
    fn borrowed(&self) -> StagedCommitInput<'_> {
        StagedCommitInput {
            shell_tool: self.shell_tool,
            undecodable_input: self.undecodable_input,
            command: &self.command,
            cwd: self.cwd.as_deref(),
            project_path: &self.project_path,
            session_id: &self.session_id,
            variables: self.variables.as_ref(),
        }
    }
}

#[tokio::test]
async fn foreign_staged_commit_matches_python() {
    let fixture = include_str!("../../../tests/fixtures/rule_1h_facts/foreign_staged_commit.jsonl");
    let mut compared = 0;
    for line in fixture.lines() {
        let case: Case = serde_json::from_str(line).expect("valid staged-commit ownership row");
        let reads = FakeReads {
            name: &case.name,
            steps: Mutex::new(case.steps),
        };
        let result = foreign_staged_commit_conflict(&reads, case.input.borrowed()).await;
        assert_eq!(result, case.answer, "{}", case.name);
        let unread = reads.steps.into_inner().unwrap();
        assert!(
            unread.is_empty(),
            "{}: first unread call was {}",
            case.name,
            unread.front().unwrap().call
        );
        compared += 1;
    }
    assert_eq!(compared, 54);
}
