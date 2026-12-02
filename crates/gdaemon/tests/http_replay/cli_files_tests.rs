//! The `cli_files_write` side-effect rules of the Rust loader, pinned against the Python loader
//! (`tests/contracts/test_corpus_cli.py`).
//!
//! A cli case may declare a `cli_files_write` side effect: the files its child created, modified
//! or removed under the CLI home or the case's cwd. Its `match.root` is `home` or `cwd` and its
//! `match.glob` is a non-empty relative glob with no `..` segment. No other case kind may declare
//! one.

use super::corpus::parse_case;
use serde_json::{Value, json};

/// One `cli_files_write` side effect matching `matcher`.
fn cli_files(matcher: Value) -> Value {
    json!({"channel": "cli_files_write", "match": matcher})
}

/// A valid schema 3 cli case under `CLI gobby service install` that declares `effect`.
fn cli_case(effect: Value) -> Value {
    json!({
        "schema_version": 3,
        "name": "probe_one",
        "kind": "cli",
        "family": "health",
        "backend": "up",
        "credential": "none",
        "ledger_key": "CLI gobby service install",
        "invocation": {"argv": ["service", "install"], "stdin": null},
        "response": {"exit": 0, "stdout": "", "stderr": ""},
        "side_effects": [effect],
        "mask": []
    })
}

/// A valid schema 3 http case that declares `effect`.
fn http_case(effect: Value) -> Value {
    json!({
        "schema_version": 3,
        "name": "probe_two",
        "kind": "http",
        "family": "health",
        "backend": "up",
        "credential": "none",
        "ledger_key": "HTTP GET /api/probe",
        "request": {"method": "GET", "path": "/api/probe"},
        "response": {"status": 200},
        "side_effects": [effect],
        "mask": []
    })
}

/// The loader's refusal of `value`, or `None` when it loads.
fn refusal(value: &Value) -> Option<String> {
    parse_case(value).err().map(|error| error.to_string())
}

#[test]
fn a_cli_case_loads_with_a_cli_files_write_side_effect() {
    for root in ["home", "cwd"] {
        let case = cli_case(cli_files(
            json!({"root": root, "glob": "Library/LaunchAgents/*.plist"}),
        ));
        assert_eq!(
            refusal(&case),
            None,
            "the {root} cli_files_write case is refused"
        );
    }
}

#[test]
fn a_cli_files_write_side_effect_needs_a_home_or_cwd_root_and_a_relative_glob() {
    let matchers = [
        ("no-root", json!({"glob": "**/*"})),
        ("daemon-root", json!({"root": "files", "glob": "**/*"})),
        ("no-glob", json!({"root": "home"})),
        ("empty-glob", json!({"root": "home", "glob": ""})),
        ("absolute-glob", json!({"root": "home", "glob": "/etc/*"})),
        (
            "escaping-glob",
            json!({"root": "cwd", "glob": "../outside/*"}),
        ),
        ("number", json!({"root": "cwd", "glob": 1})),
    ];
    for (label, matcher) in matchers {
        let refused = refusal(&cli_case(cli_files(matcher))).unwrap_or_default();
        assert!(
            refused.contains("cli_files_write"),
            "the {label} cli_files_write side effect is not refused: {refused:?}"
        );
    }
}

#[test]
fn only_a_cli_case_may_declare_a_cli_files_write_side_effect() {
    let case = http_case(cli_files(json!({"root": "home", "glob": "**/*"})));
    let refused = refusal(&case).unwrap_or_default();
    assert!(
        refused.contains("cli_files_write") && refused.contains("cli"),
        "an http case with a cli_files_write side effect is not refused as non-cli: {refused:?}"
    );
}
