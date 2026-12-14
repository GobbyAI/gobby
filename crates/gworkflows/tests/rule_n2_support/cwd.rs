use gobby_workflows::normalize::{cwd_directory_segments, cwd_scoped_segments};
use serde_json::Value;

use super::rule_n2_support::Handler;

const HANDLERS: &[(&str, Handler)] = &[
    ("cwd_directory_segments", |input| {
        cwd_directory_segments(input).expect("cwd row")
    }),
    ("cwd_scoped_segments", |input| {
        cwd_scoped_segments(input).expect("cwd row")
    }),
];

fn cwd_vectors(entry: &str, group: &str) -> (Handler, Vec<Value>) {
    let run = HANDLERS
        .iter()
        .find_map(|&(name, run)| (name == entry).then_some(run))
        .unwrap_or_else(|| panic!("missing RULE-N2 handler for {entry}"));
    let mut fixture: Value = serde_json::from_str(include_str!("../fixtures/rule_n2/cwd.json"))
        .expect("valid cwd recording");
    let Value::Array(rows) = fixture[group].take() else {
        panic!("missing cwd fixture group {group}");
    };
    (run, rows)
}

#[test]
fn cwd_vectors_equal() {
    let (run, rows) = cwd_vectors("cwd_scoped_segments", "proved");
    assert_eq!(rows.len(), 3);
    for row in rows {
        assert_eq!(run(&row["input"]), row["expected"], "{}", row["id"]);
    }
}

/// The top-level shell's directory facts alone: subshell re-entry, write paths and
/// scope pair with the canonical driver (coordinator rulings 2c0d61a9 and e5a44bb8).
#[test]
fn cwd_top_level_directories_equal() {
    let (run, rows) = cwd_vectors("cwd_directory_segments", "top_level");
    assert_eq!(rows.len(), 5);
    for row in rows {
        assert_eq!(run(&row["input"]), row["expected"], "{}", row["id"]);
    }
}

#[test]
fn cwd_unknown_has_no_external_write_proof() {
    let (run, rows) = cwd_vectors("cwd_scoped_segments", "unknown_then_reset");
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(run(&row["input"]), row["expected"], "{}", row["id"]);
    }
}
