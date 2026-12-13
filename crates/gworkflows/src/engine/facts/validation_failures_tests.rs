use std::collections::{BTreeSet, VecDeque};
use std::sync::Mutex;

use serde::Deserialize;
use serde_json::Value;

use super::{
    ValidationFailureInput, source_tree, surviving_path_failure, uncovered_failure_commands,
};
use crate::engine::facts::foreign_dirty_edit::ownership_oracle_tests::{FakeReads, Step};
use crate::engine::facts::validation_cover::{ValidationOutcome, ValidationRun, ValidationSegment};
use crate::engine::observers::arm_time;

#[derive(Deserialize)]
struct Case {
    name: String,
    input: Input,
    steps: VecDeque<Step>,
    answer: Vec<String>,
}

#[derive(Deserialize)]
struct Input {
    mode: Mode,
    session_id: String,
    project_path: Option<String>,
    execution_home: Option<String>,
    owner_handoff: bool,
    foreign_paths: BTreeSet<String>,
    runs: Vec<Run>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Uncovered,
    Narrow,
}

#[derive(Deserialize)]
struct Run {
    command: String,
    order: u64,
    outcome: Outcome,
    started_at: Value,
    categories: Vec<String>,
    output: Option<String>,
    #[serde(default)]
    output_truncated: bool,
    exit_code: Option<i32>,
    #[serde(default)]
    validation_segments: Vec<Segment>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Success,
    Failure,
    Unknown,
}

#[derive(Deserialize)]
struct Segment {
    command: String,
    categories: Vec<String>,
}

impl From<Run> for ValidationRun {
    fn from(run: Run) -> Self {
        Self {
            command: run.command,
            order: run.order,
            outcome: match run.outcome {
                Outcome::Success => ValidationOutcome::Success,
                Outcome::Failure => ValidationOutcome::Failure,
                Outcome::Unknown => ValidationOutcome::Unknown,
            },
            started_at: arm_time(&run.started_at).expect("valid scripted failure start"),
            categories: run.categories,
            output: run.output,
            output_truncated: run.output_truncated,
            exit_code: run.exit_code,
            validation_segments: run
                .validation_segments
                .into_iter()
                .map(|segment| ValidationSegment {
                    command: segment.command,
                    categories: segment.categories,
                })
                .collect(),
        }
    }
}

#[tokio::test]
async fn uncovered_validation_matches_python() {
    let fixture = include_str!("../../../tests/fixtures/rule_1h_facts/validation_failures.jsonl");
    let mut compared = 0;
    for line in fixture.lines() {
        let Case {
            name,
            input,
            steps,
            answer,
        } = serde_json::from_str(line).expect("valid validation-failure row");
        let reads = FakeReads {
            name: &name,
            steps: Mutex::new(steps),
        };
        let runs: Vec<_> = input.runs.into_iter().map(ValidationRun::from).collect();
        let scope = ValidationFailureInput {
            session_id: &input.session_id,
            project_path: input.project_path.as_deref(),
            execution_home: input.execution_home.as_deref(),
            owner_handoff: input.owner_handoff,
            foreign_paths: &input.foreign_paths,
        };
        let actual = match input.mode {
            Mode::Uncovered => uncovered_failure_commands(&reads, &runs, &scope).await,
            Mode::Narrow => {
                let tree = source_tree(&runs[0].command, scope.project_path, scope.execution_home);
                surviving_path_failure(&reads, &runs[0], scope.project_path, tree.as_ref())
                    .await
                    .into_iter()
                    .map(|run| run.command)
                    .collect()
            }
        };
        assert_eq!(actual, answer, "{name}");
        let remaining = reads.steps.into_inner().expect("unpoisoned scripted reads");
        if let Some(step) = remaining.front() {
            panic!("{name}: unread call {}", step.call);
        }
        compared += 1;
    }
    assert_eq!(compared, 61);
}
