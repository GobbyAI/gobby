use serde_json::Value;

use super::rule_n2_support::{Handler, require_handler};

pub(super) const HANDLERS: &[(&str, Handler)] = &[];

fn mismatches(entry: &str, required_rows: &[&str]) -> Vec<String> {
    let run = require_handler(entry);
    let fixture: Value =
        serde_json::from_str(include_str!("../fixtures/rule_n2/interpreters.json"))
            .expect("valid classifier recording");
    let rows: Vec<_> = fixture["rows"]
        .as_array()
        .expect("classifier rows")
        .iter()
        .filter(|row| row["entry"] == entry)
        .collect();
    for id in required_rows {
        assert!(rows.iter().any(|row| row["id"] == *id), "missing row {id}");
    }
    rows.into_iter()
        .filter_map(|row| {
            let actual = run(&row["input"]);
            let expected = &row["expected"];
            (actual != *expected)
                .then(|| format!("{}: expected {expected}, got {actual}", row["id"]))
        })
        .collect()
}

#[test]
fn interpreter_vectors_equal() {
    let failures = mismatches(
        "python_pipeline_evidence",
        &[
            "python-read-only",
            "python-ordered-targets",
            "python-unknown-target",
        ],
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn syntax_errors_keep_classifier_policy() {
    let failures = mismatches(
        "python_syntax_policy",
        &["python-invalid-syntax", "python-valid-control"],
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn inline_node_read_only_mutation_and_opaque() {
    let failures = mismatches(
        "inline_node",
        &["node-read-only", "node-mutation", "node-opaque"],
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn inline_shell_dispatches_body_or_opaque() {
    let failures = mismatches(
        "inline_shell_dispatch",
        &[
            "shell-literal-body",
            "shell-missing-body",
            "shell-stdin",
            "shell-script-operand",
        ],
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
