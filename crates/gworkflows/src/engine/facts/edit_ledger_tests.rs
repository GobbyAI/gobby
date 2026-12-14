use std::collections::BTreeSet;

use serde::Deserialize;
use serde_json::{Map, Value};

use super::{session_dirty_file_set, target_task_has_edits, task_edited_file_set};

#[derive(Deserialize)]
struct Case {
    name: String,
    variables: Map<String, Value>,
    task_id: Option<String>,
    task_edited_file_set: BTreeSet<String>,
    target_task_has_edits: bool,
    session_dirty_file_set: BTreeSet<String>,
}

fn cases() -> impl Iterator<Item = Case> {
    include_str!("../../../tests/fixtures/rule_1h_facts/edit_ledgers.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).expect("valid edit ledger row"))
}

#[test]
fn task_edited_file_set_matches_python() {
    // The shared ledger reader uses JSON formatting for nested values and
    // exponent floats. Python's string coercion differs on these three rows.
    let expected_differences = BTreeSet::from(["exponent_float", "nested_list", "nested_object"]);
    let mut skipped = BTreeSet::new();
    let mut compared = 0;
    for case in cases() {
        if expected_differences.contains(case.name.as_str()) {
            skipped.insert(case.name);
        } else {
            assert_eq!(
                task_edited_file_set(&case.variables, case.task_id.as_deref()),
                case.task_edited_file_set,
                "{}",
                case.name
            );
            compared += 1;
        }
    }
    assert_eq!(compared, 13);
    assert_eq!(
        skipped.iter().map(String::as_str).collect::<BTreeSet<_>>(),
        expected_differences
    );
}

#[test]
fn target_task_has_edits_matches_python() {
    assert_eq!(cases().count(), 16);
    for case in cases() {
        assert_eq!(
            target_task_has_edits(&case.variables, case.task_id.as_deref()),
            case.target_task_has_edits,
            "{}",
            case.name
        );
    }
}

#[test]
fn session_dirty_file_set_matches_python() {
    assert_eq!(cases().count(), 16);
    for case in cases() {
        assert_eq!(
            session_dirty_file_set(&case.variables),
            case.session_dirty_file_set,
            "{}",
            case.name
        );
    }
}
