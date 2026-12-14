use serde::Deserialize;
use serde_json::Value;

use super::{CommitScope, parse_commit_scope, parse_fast_forward};

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Case {
    CommitScope {
        name: String,
        command: Value,
        answer: Option<CommitScope>,
    },
    FastForward {
        name: String,
        command: Value,
        answer: Option<(String, Option<String>)>,
    },
}

fn cases() -> impl Iterator<Item = Case> {
    include_str!("../../../tests/fixtures/rule_1h_facts/commit_scope_and_fast_forward.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid commit scope or fast-forward row"))
}

#[test]
fn parse_commit_scope_matches_python() {
    let mut compared = 0;
    for case in cases() {
        if let Case::CommitScope {
            name,
            command,
            answer,
        } = case
        {
            assert_eq!(parse_commit_scope(&command), answer, "{name}");
            compared += 1;
        }
    }
    assert_eq!(compared, 99);
}

#[test]
fn parse_fast_forward_matches_python() {
    let mut compared = 0;
    for case in cases() {
        if let Case::FastForward {
            name,
            command,
            answer,
        } = case
        {
            assert_eq!(parse_fast_forward(&command), answer, "{name}");
            compared += 1;
        }
    }
    assert_eq!(compared, 23);
}
