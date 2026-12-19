//! The shared tool-approval policy against Python's `src/gobby/servers/tool_approvals.py`.
//!
//! `fixtures/approval_policy.json` holds 369 outputs captured from that module and
//! `chat_session_helpers._BASH_WRITE_PATTERNS` with literal inputs only (no daemon, database or
//! file). Every case is asserted, and an unknown case fails, so no case can be skipped silently.

use std::collections::BTreeSet;

use gobby_sessions::approval_policy::{
    DEFAULT_GLOBAL_APPROVAL_RULES, GOBBY_EXEMPT_SERVERS, SAFE_MCP_PROXY_TOOLS,
    approval_key_for_tool, global_approval_rules, is_auto_exempt_shell_command,
    is_builtin_auto_exempt, is_gcode_shell_command, is_tool_auto_allowed, matches_allowlist,
    matches_bash_write_pattern, normalize_approved_tool_keys, normalize_stored_approval_key,
    sanitize_approval_rules,
};
use serde_json::{Map, Value, json};

const FIXTURE: &str = include_str!("fixtures/approval_policy.json");
const CASE_COUNT: usize = 369;

fn cases() -> Vec<Value> {
    let fixture: Value = serde_json::from_str(FIXTURE).expect("fixture parses");
    fixture["cases"].as_array().expect("cases array").clone()
}

fn named(function: &str) -> Vec<Value> {
    let rows: Vec<Value> = cases()
        .into_iter()
        .filter(|case| case["fn"] == function)
        .collect();
    assert!(!rows.is_empty(), "no oracle rows for {function}");
    rows
}

fn text(value: &Value) -> &str {
    value.as_str().expect("string argument")
}

fn object(value: &Value) -> &Map<String, Value> {
    value.as_object().expect("object argument")
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .expect("array argument")
        .iter()
        .map(|item| text(item).to_owned())
        .collect()
}

fn constant(name: &str) -> Vec<String> {
    let case = cases()
        .into_iter()
        .find(|case| case["const"] == name)
        .unwrap_or_else(|| panic!("no oracle row for {name}"));
    strings(&case["out"])
}

fn sorted(values: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = values.iter().map(|value| (*value).to_owned()).collect();
    out.sort();
    out
}

#[test]
fn every_oracle_case_is_known() {
    let known = [
        "sanitize_approval_rules",
        "normalize_stored_approval_key",
        "normalize_approved_tool_keys",
        "approval_key_for_tool",
        "is_builtin_auto_exempt",
        "is_gcode_shell_command",
        "is_auto_exempt_shell_command",
        "bash_write_pattern",
        "matches_allowlist",
        "is_tool_auto_allowed",
        "get_global_approval_rules",
    ];
    let constants = [
        "SAFE_MCP_PROXY_TOOLS",
        "GOBBY_EXEMPT_SERVERS",
        "DEFAULT_GLOBAL_APPROVAL_RULES",
    ];
    let all = cases();
    assert_eq!(all.len(), CASE_COUNT);
    for case in &all {
        assert!(case.get("error").is_none(), "Python raised for {case}");
        let function = case["fn"].as_str();
        let name = case["const"].as_str();
        assert!(
            function.is_some_and(|f| known.contains(&f))
                || name.is_some_and(|c| constants.contains(&c)),
            "unknown oracle case {case}"
        );
    }
}

#[test]
fn constants_match_python() {
    assert_eq!(
        sorted(SAFE_MCP_PROXY_TOOLS),
        constant("SAFE_MCP_PROXY_TOOLS")
    );
    assert_eq!(
        sorted(GOBBY_EXEMPT_SERVERS),
        constant("GOBBY_EXEMPT_SERVERS")
    );
    // Order is kept: Python returns the tuple as written.
    let defaults: Vec<String> = DEFAULT_GLOBAL_APPROVAL_RULES
        .iter()
        .map(|rule| (*rule).to_owned())
        .collect();
    assert_eq!(defaults, constant("DEFAULT_GLOBAL_APPROVAL_RULES"));
}

#[test]
fn published_global_rules_replace_the_defaults() {
    for case in named("get_global_approval_rules") {
        let stored = case["args"].as_array().expect("args array").first();
        assert_eq!(
            global_approval_rules(stored),
            strings(&case["out"]),
            "{case}"
        );
    }
}

#[test]
fn sanitize_approval_rules_trims_dedupes_and_keeps_order() {
    for case in named("sanitize_approval_rules") {
        let rules = case["args"][0].as_array().map(Vec::as_slice);
        assert_eq!(
            sanitize_approval_rules(rules),
            strings(&case["out"]),
            "{case}"
        );
    }
}

#[test]
fn normalize_stored_approval_key_matches_python() {
    for case in named("normalize_stored_approval_key") {
        let key = text(&case["args"][0]);
        assert_eq!(
            normalize_stored_approval_key(key),
            text(&case["out"]),
            "{case}"
        );
    }
}

#[test]
fn normalize_approved_tool_keys_matches_python() {
    for case in named("normalize_approved_tool_keys") {
        let keys = case["args"][0]
            .as_array()
            .map(|keys| keys.iter().map(text).collect::<Vec<_>>())
            .unwrap_or_default();
        let expected: BTreeSet<String> = strings(&case["out"]).into_iter().collect();
        assert_eq!(normalize_approved_tool_keys(keys), expected, "{case}");
    }
}

#[test]
fn approval_key_for_tool_matches_python() {
    for case in named("approval_key_for_tool") {
        let key = approval_key_for_tool(text(&case["args"][0]), object(&case["args"][1]));
        assert_eq!(key, text(&case["out"]), "{case}");
    }
}

#[test]
fn bash_write_pattern_matches_python() {
    for case in named("bash_write_pattern") {
        let command = text(&case["args"][0]);
        assert_eq!(
            matches_bash_write_pattern(command),
            case["out"] == json!(true),
            "{case}"
        );
    }
}

#[test]
fn gcode_shell_detection_matches_python() {
    for case in named("is_gcode_shell_command") {
        let input = object(&case["args"][0]);
        assert_eq!(
            is_gcode_shell_command(input),
            case["out"] == json!(true),
            "{case}"
        );
    }
    for case in named("is_auto_exempt_shell_command") {
        let input = object(&case["args"][0]);
        assert_eq!(
            is_auto_exempt_shell_command(input),
            case["out"] == json!(true),
            "{case}"
        );
    }
}

#[test]
fn builtin_exemptions_match_python() {
    for case in named("is_builtin_auto_exempt") {
        let exempt = is_builtin_auto_exempt(text(&case["args"][0]), object(&case["args"][1]));
        assert_eq!(exempt, case["out"] == json!(true), "{case}");
    }
}

#[test]
fn matches_allowlist_follows_posix_fnmatch() {
    for case in named("matches_allowlist") {
        let matched = matches_allowlist(text(&case["args"][0]), &strings(&case["args"][1]));
        assert_eq!(matched, case["out"] == json!(true), "{case}");
    }
}

#[test]
fn is_tool_auto_allowed_resolves_builtin_session_project_then_global() {
    for case in named("is_tool_auto_allowed") {
        let kwargs = &case["kwargs"];
        let allowed = is_tool_auto_allowed(
            text(&case["args"][0]),
            object(&case["args"][1]),
            &strings(&kwargs["session_rules"]),
            &strings(&kwargs["project_rules"]),
            &strings(&kwargs["global_rules"]),
        );
        assert_eq!(allowed, case["out"] == json!(true), "{case}");
    }
}
