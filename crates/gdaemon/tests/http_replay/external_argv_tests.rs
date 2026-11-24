//! The `external_argv` side-effect rules of the Rust loader, pinned against the Python loader
//! (`tests/contracts/test_corpus_cli.py`).
//!
//! A cli case may declare an `external_argv` side effect: the argv its run gave the stubbed
//! external tools that its `match.tools` list names. The list holds at least one non-empty tool
//! name. No other case kind may declare one.

use super::corpus::parse_case;
use serde_json::{Value, json};

/// One `external_argv` side effect matching `matcher`.
fn external_argv(matcher: Value) -> Value {
    json!({"channel": "external_argv", "match": matcher})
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
fn a_cli_case_loads_with_an_external_argv_side_effect() {
    let case = cli_case(external_argv(json!({"tools": ["launchctl", "docker"]})));
    assert_eq!(refusal(&case), None);
}

#[test]
fn an_external_argv_side_effect_needs_a_list_of_tool_names() {
    let matchers = [
        ("no-tools", json!({})),
        ("empty-tools", json!({"tools": []})),
        ("empty-name", json!({"tools": [""]})),
        ("a-string", json!({"tools": "launchctl"})),
        ("a-number", json!({"tools": [1]})),
    ];
    for (label, matcher) in matchers {
        let refused = refusal(&cli_case(external_argv(matcher))).unwrap_or_default();
        assert!(
            refused.contains("external_argv") && refused.contains("tools"),
            "the {label} external_argv side effect is not refused for its tools: {refused:?}"
        );
    }
}

#[test]
fn only_a_cli_case_may_declare_an_external_argv_side_effect() {
    let case = http_case(external_argv(json!({"tools": ["launchctl"]})));
    let refused = refusal(&case).unwrap_or_default();
    assert!(
        refused.contains("external_argv") && refused.contains("cli"),
        "an http case with an external_argv side effect is not refused as non-cli: {refused:?}"
    );
}
