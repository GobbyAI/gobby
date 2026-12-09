use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Failure {
    Unavailable,
}

type Outcome = Result<Value, Failure>;

// Green injects the fixture at the production reader's disposition boundary.
// No deep input, malformed command text, or resource-intensive pattern is built.
#[path = "rule_1h_support/paths_native.rs"]
mod native;

fn run(input: &Value) -> Outcome {
    match native::run("tool_read_targets", input, None) {
        Some(Ok(value)) => Ok(value),
        Some(Err(gobby_workflows::condition::HelperError::UnavailableReader)) => {
            Err(Failure::Unavailable)
        }
        other => panic!("unbound or unexpected failure {other:?}"),
    }
}

fn input(fixture: Value) -> Value {
    json!({
        "event_data": {"tool_name": "Bash", "cwd": "/synthetic/project"},
        "tool_input": {"command": "cat /synthetic/project/note.md"},
        "read_parse_fixture": fixture,
    })
}

fn check_known(fixture: Value) {
    let actual = run(&input(fixture)).expect("known read disposition");
    let rows = actual.as_array().expect("known targets form a list");
    assert!(rows.contains(&json!(["/synthetic/project/note.md", null])));
}

fn check_unknown(fixture: Value) {
    assert_eq!(run(&input(fixture)), Ok(Value::Null));
}

#[test]
fn read_body_budget_judges_the_last_permitted_body() {
    // Coordinator 68363f40/c37d73c0: injected count before the current body.
    // The 4,096th body is judged; the next one returns unknown.
    check_known(json!({"body_count_before": 4095}));
    check_unknown(json!({"body_count_before": 4096}));
}

#[test]
fn read_depth_budget_refuses_the_first_unpermitted_level() {
    // Coordinator 68363f40/c37d73c0: root depth is zero.
    check_known(json!({"entry_depth": 63}));
    check_unknown(json!({"entry_depth": 64}));
}

#[test]
fn read_parser_and_regex_failures_preserve_unknown_disposition() {
    // Inject the two typed failures directly rather than generating them.
    for failure in ["invalid_scalar", "regex_resource"] {
        check_unknown(json!({"failure": failure}));
    }
}
