use std::collections::{BTreeSet, VecDeque};
use std::sync::Mutex;

use serde::Deserialize;
use serde_json::Value;

use super::unclaimed_found_work;
use crate::engine::facts::foreign_dirty_edit::ownership_oracle_tests::{FakeReads, Step};

#[derive(Deserialize)]
struct Case {
    name: String,
    input: Input,
    steps: VecDeque<Step>,
    answer: Vec<String>,
}

#[derive(Deserialize)]
struct Input {
    session_id: String,
    armed_at: Value,
    user_prompt: String,
    deferred: BTreeSet<String>,
}

#[tokio::test]
async fn unclaimed_found_work_matches_python() {
    let fixture = include_str!("../../../tests/fixtures/rule_1h_facts/unclaimed_found_work.jsonl");
    let mut compared = 0;
    for line in fixture.lines() {
        let case: Case = serde_json::from_str(line).expect("valid unclaimed found-work row");
        let reads = FakeReads {
            name: &case.name,
            steps: Mutex::new(case.steps),
        };
        let input = &case.input;
        let refs = unclaimed_found_work(
            &reads,
            &input.session_id,
            &input.armed_at,
            &input.user_prompt,
            &input.deferred,
        )
        .await;
        assert_eq!(refs, case.answer, "{}", case.name);
        let unread = reads.steps.into_inner().expect("unpoisoned scripted reads");
        assert!(
            unread.is_empty(),
            "{}: first unread call was {}",
            case.name,
            unread.front().unwrap().call,
        );
        compared += 1;
    }
    assert_eq!(compared, 35);
}
