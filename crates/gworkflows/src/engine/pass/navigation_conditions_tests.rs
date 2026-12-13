use std::collections::BTreeMap;
use std::fs;
use std::process::Command;

use serde_json::{Map, Value as Json, json};

use super::tool_outcomes_tests::evaluate;
use crate::condition::value::Value;
use crate::condition::{Cause, ConditionError, Deterministic};

const ACTION: &str = "canonical_code_navigation_action";
const BROAD: &str = "canonical_code_navigation_broad";
const PATHS: &str = "canonical_file_paths";
const SEGMENTS: &str = "canonical_code_navigation_segments";
const CANDIDATES: &str = "canonical_code_navigation_ignore_candidates";
const CALL: &str = "navigation_requires_index(variables.fixture_data)";

#[derive(serde::Deserialize)]
struct OracleRow {
    label: String,
    python: PythonAnswer,
}

#[derive(Debug, PartialEq, serde::Deserialize)]
#[serde(untagged)]
enum PythonAnswer {
    Value { value: bool },
    Error { error: PythonError },
}

#[derive(Debug, PartialEq, serde::Deserialize)]
enum PythonError {
    AttributeError,
    TypeError,
}

fn with(mut data: Json, key: &str, value: Json) -> Json {
    data[key] = value;
    data
}

#[tokio::test]
async fn navigation_conditions_match_python_in_the_rule_pass() {
    let oracle: Vec<OracleRow> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/rule_1h/navigation_conditions.json"
    )))
    .expect("Python navigation condition oracle");
    let mut expected: BTreeMap<_, _> = oracle
        .into_iter()
        .map(|row| (row.label, row.python))
        .collect();
    // The condition value language has no custom Python object with a .get method.
    assert_eq!(
        expected.remove("data_object_with_get"),
        Some(PythonAnswer::Value { value: true })
    );
    // The integration test exercises the effect between these two queries.
    assert_eq!(
        expected.remove("before_earlier_rule_effect"),
        Some(PythonAnswer::Value { value: true })
    );
    assert_eq!(
        expected.remove("after_earlier_rule_effect"),
        Some(PythonAnswer::Value { value: false })
    );

    let dir = tempfile::tempdir().expect("temporary checkout");
    let root = dir.path().canonicalize().expect("absolute checkout root");
    let status = Command::new("git")
        .args(["init", "--quiet", "--template="])
        .env_clear()
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", root.join("gitconfig"))
        .current_dir(&root)
        .status()
        .expect("fixture git init starts");
    assert!(status.success(), "fixture git init succeeds");
    fs::write(root.join(".gitignore"), "/ignored.rs\n").expect("fixture ignore file");
    let source = root.join("source.rs");
    let ignored = root.join("ignored.rs");
    fs::write(&source, "fn fixture() {}\n").expect("fixture source file");
    fs::write(&ignored, "fn ignored_fixture() {}\n").expect("fixture ignored source file");

    let read = json!({(ACTION): "read", (PATHS): [source], "cwd": root, "project_path": root});
    let narrow = with(
        with(read.clone(), BROAD, json!(false)),
        "canonical_source_read_scope",
        json!("line_range"),
    );
    let wide = with(read.clone(), BROAD, json!(true));
    let search = json!({(ACTION): "search", (PATHS): [source]});
    let index = with(read.clone(), "canonical_code_index_navigation", json!(true));
    let ignored_read = with(
        with(wide.clone(), PATHS, json!([ignored])),
        CANDIDATES,
        json!([ignored]),
    );
    let unignored_read = with(wide.clone(), CANDIDATES, json!([source]));
    let started = json!({"action": "read", "paths": [source]});
    let written = json!({"turn_written_paths": ["source.rs"]});
    let bare_path = json!({(ACTION): "read", (PATHS): [source]});
    let no_vars = Json::Null;
    let deep = format!(
        "{}b'ignored'{}",
        "[".repeat(gobby_core::json::MAX_DEPTH + 1),
        "]".repeat(gobby_core::json::MAX_DEPTH + 1)
    );
    let deep_event = format!("navigation_requires_index({{'{ACTION}':'read','unused':{deep}}})");
    let deep_segment = format!(
        "navigation_requires_index({{'{SEGMENTS}':[{{'{ACTION}':'read','unused':{deep}}}]}})"
    );
    let tuple_segments = format!(
        "navigation_requires_index({{'{ACTION}':'read','{SEGMENTS}':(variables.fixture_data,)}})"
    );

    let cases = [
        ("bare_read", read.clone(), CALL, no_vars.clone()),
        ("no_action", json!({}), CALL, no_vars.clone()),
        (
            "null_operation_no_action",
            with(read.clone(), ACTION, Json::Null),
            CALL,
            no_vars.clone(),
        ),
        (
            "data_bad_even_with_filters",
            json!([]),
            "navigation_requires_index(variables.fixture_data, 'search', True)",
            no_vars.clone(),
        ),
        ("data_null", Json::Null, CALL, no_vars.clone()),
        (
            "empty_segments_use_data",
            with(wide.clone(), SEGMENTS, json!([])),
            CALL,
            no_vars.clone(),
        ),
        (
            "broad_positional_accepts_wide",
            wide.clone(),
            "navigation_requires_index(variables.fixture_data, 'read', True)",
            no_vars.clone(),
        ),
        (
            "broad_keyword_excludes_narrow",
            narrow.clone(),
            "navigation_requires_index(variables.fixture_data, broad_only=True)",
            no_vars.clone(),
        ),
        (
            "broad_keyword_uses_truthiness",
            narrow.clone(),
            "navigation_requires_index(variables.fixture_data, broad_only=[1])",
            no_vars.clone(),
        ),
        (
            "action_mismatch",
            search.clone(),
            "navigation_requires_index(data=variables.fixture_data, action='read')",
            no_vars.clone(),
        ),
        (
            "action_nontext_misses",
            read.clone(),
            "navigation_requires_index(variables.fixture_data, action=1)",
            no_vars.clone(),
        ),
        (
            "nontext_operation_equal_action",
            with(read.clone(), ACTION, json!(1)),
            "navigation_requires_index(variables.fixture_data, action=1)",
            no_vars.clone(),
        ),
        (
            "nontext_operation_unequal_action",
            with(read.clone(), ACTION, json!(1)),
            "navigation_requires_index(variables.fixture_data, action=2)",
            no_vars.clone(),
        ),
        (
            "one_segment_requires_index",
            with(read.clone(), SEGMENTS, json!([index, search])),
            CALL,
            no_vars.clone(),
        ),
        (
            "all_segments_exempt",
            with(read.clone(), SEGMENTS, json!([index, index])),
            CALL,
            no_vars.clone(),
        ),
        ("written_path", read.clone(), CALL, written.clone()),
        (
            "written_path_does_not_cover_sibling",
            with(read.clone(), PATHS, json!([source, ignored])),
            CALL,
            written.clone(),
        ),
        (
            "recover_exact_read",
            read.clone(),
            CALL,
            json!({"code_index_recoveries": [started]}),
        ),
        (
            "unverified_attempt_opens_read",
            read.clone(),
            CALL,
            json!({"code_index_attempts": [started]}),
        ),
        (
            "verified_attempt_does_not_open_read",
            read.clone(),
            CALL,
            json!({"code_index_attempts": [started], "code_index_verified": [started]}),
        ),
        (
            "line_range_after_index_navigation",
            narrow,
            CALL,
            json!({"code_index_navigation_used_this_turn": true}),
        ),
        ("git_ignored_candidate", ignored_read, CALL, no_vars.clone()),
        (
            "tracked_by_index_candidate",
            unignored_read.clone(),
            CALL,
            no_vars.clone(),
        ),
        (
            "unrelated_deep_field",
            Json::Null,
            &deep_event,
            no_vars.clone(),
        ),
        (
            "unrelated_deep_segment_field",
            Json::Null,
            &deep_segment,
            no_vars.clone(),
        ),
        (
            "script_execution_exempt",
            with(
                read.clone(),
                "canonical_code_navigation_script_execution",
                json!(true),
            ),
            CALL,
            no_vars.clone(),
        ),
        (
            "repo_outside_exempt",
            with(
                read.clone(),
                "canonical_code_navigation_repo_scope",
                json!(false),
            ),
            CALL,
            no_vars.clone(),
        ),
        (
            "repo_zero_is_not_false",
            with(
                read.clone(),
                "canonical_code_navigation_repo_scope",
                json!(0),
            ),
            CALL,
            no_vars.clone(),
        ),
        (
            "checkout_outside_exempt",
            with(
                read.clone(),
                "canonical_code_navigation_checkout_scope",
                json!(false),
            ),
            CALL,
            no_vars.clone(),
        ),
        (
            "revision_scoped_exempt",
            with(search, "canonical_search_revision_scoped", json!(true)),
            CALL,
            no_vars.clone(),
        ),
        (
            "enumerate_without_gcode",
            with(read.clone(), ACTION, json!("enumerate")),
            CALL,
            no_vars.clone(),
        ),
        (
            "enumerate_with_gcode",
            with(
                with(read.clone(), ACTION, json!("enumerate")),
                "canonical_code_navigation_gcode_supported",
                json!(true),
            ),
            CALL,
            no_vars.clone(),
        ),
        (
            "ignore_candidates_empty",
            with(wide.clone(), CANDIDATES, json!([])),
            CALL,
            no_vars.clone(),
        ),
        (
            "ignore_candidates_absent",
            wide.clone(),
            CALL,
            no_vars.clone(),
        ),
        (
            "written_uses_event_cwd",
            with(bare_path.clone(), "cwd", json!(root)),
            CALL,
            written.clone(),
        ),
        (
            "written_uses_tool_cwd",
            with(bare_path.clone(), "tool_input", json!({"cwd":root})),
            CALL,
            written.clone(),
        ),
        (
            "written_uses_tool_workdir",
            with(bare_path, "tool_input", json!({"workdir":root})),
            CALL,
            written,
        ),
        (
            "malformed_segment",
            with(read.clone(), SEGMENTS, json!([7])),
            CALL,
            no_vars.clone(),
        ),
        (
            "segments_tuple",
            index.clone(),
            &tuple_segments,
            no_vars.clone(),
        ),
        (
            "exempt_then_malformed_segment",
            with(read.clone(), SEGMENTS, json!([index, 7])),
            CALL,
            no_vars.clone(),
        ),
        (
            "enforced_then_malformed_segment",
            with(read.clone(), SEGMENTS, json!([wide, 7])),
            CALL,
            no_vars.clone(),
        ),
        (
            "ignore_scan_reaches_malformed_tail",
            with(read.clone(), SEGMENTS, json!([unignored_read, 7])),
            CALL,
            no_vars.clone(),
        ),
        (
            "arity_missing",
            read.clone(),
            "navigation_requires_index()",
            no_vars.clone(),
        ),
        (
            "arity_extra",
            read.clone(),
            "navigation_requires_index(variables.fixture_data, None, False, False)",
            no_vars.clone(),
        ),
        (
            "unknown_keyword",
            read.clone(),
            "navigation_requires_index(variables.fixture_data, broad=True)",
            no_vars.clone(),
        ),
        (
            "duplicate_data",
            read,
            "navigation_requires_index(variables.fixture_data, data=variables.fixture_data)",
            no_vars,
        ),
    ];

    let mut mismatches = Vec::new();
    for (label, data, expression, variables) in cases {
        let mut variables = variables.as_object().cloned().unwrap_or_default();
        variables.insert("fixture_data".to_owned(), data);
        let python = expected
            .remove(label)
            .expect("case present in Python oracle");
        let actual = evaluate(expression, &Map::new(), &Map::new(), &variables).await;
        let helper_raised = matches!(
            &actual,
            Err(ConditionError::Deterministic(Deterministic {
                cause: Cause::Helper,
                reason: "helper raised"
            }))
        );
        // Ruling 145 requires a typed error for these nontext operations.
        let agrees = match (label, &python) {
            ("nontext_operation_equal_action", PythonAnswer::Value { value: true })
            | ("nontext_operation_unequal_action", PythonAnswer::Value { value: false }) => {
                helper_raised
            }
            ("nontext_operation_equal_action" | "nontext_operation_unequal_action", _) => false,
            (_, PythonAnswer::Value { value }) => {
                matches!(&actual, Ok(Value::Bool(answer)) if answer == value)
            }
            (_, PythonAnswer::Error { .. }) => helper_raised,
        };
        if !agrees {
            mismatches.push((label, python, actual));
        }
    }
    assert!(expected.is_empty(), "missing oracle cases: {expected:?}");
    assert!(mismatches.is_empty(), "{mismatches:#?}");
}
