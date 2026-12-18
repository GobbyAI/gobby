//! Shared cell cases: `${` is inert outside a template; a for-of iterable runs once.
//! The Python twin is `tests/adapters/test_codex_cell_template_cases.py`.

use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::Value;

use super::cell_shell_reach::{may_reach_shell, sole_typed_session};
use super::extract_functions_exec_command;
use super::literal_shell_calls::literal_exec_calls;

static CASES: LazyLock<Vec<Case>> = LazyLock::new(|| {
    serde_json::from_str::<Cases>(include_str!(
        "../../../../tests/fixtures/codex_cell_template_cases.json"
    ))
    .expect("shared cell cases")
    .cases
});

#[derive(Deserialize)]
struct Cases {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    id: String,
    source: String,
    calls: Option<Vec<String>>,
    command: Option<String>,
    reach: Option<bool>,
    typed: Option<Typed>,
}

#[derive(Deserialize)]
struct Typed {
    session: String,
    sole: Option<String>,
}

#[test]
fn literal_exec_calls_read_only_static_commands() {
    let actual: Vec<_> = CASES
        .iter()
        .map(|case| {
            let calls = literal_exec_calls(&case.source).map(|calls| {
                calls
                    .iter()
                    .map(|call| call.get("cmd").and_then(Value::as_str).map(str::to_owned))
                    .collect::<Option<Vec<_>>>()
            });
            (case.id.as_str(), calls.flatten())
        })
        .collect();
    let expected: Vec<_> = CASES
        .iter()
        .map(|case| (case.id.as_str(), case.calls.clone()))
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn functions_exec_command_reads_one_run_once_literal() {
    let actual: Vec<_> = CASES
        .iter()
        .map(|case| {
            (
                case.id.as_str(),
                extract_functions_exec_command(&Value::from(case.source.as_str())),
            )
        })
        .collect();
    let expected: Vec<_> = CASES
        .iter()
        .map(|case| (case.id.as_str(), case.command.clone()))
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn may_reach_shell_reads_the_source_before_rewriting_polls() {
    let cases: Vec<_> = CASES
        .iter()
        .filter_map(|case| Some((case.id.as_str(), case.reach?, &case.source)))
        .collect();
    assert!(!cases.is_empty());
    let actual: Vec<_> = cases
        .iter()
        .map(|(id, _, source)| (*id, may_reach_shell(&Value::from(source.as_str()))))
        .collect();
    let expected: Vec<_> = cases.iter().map(|(id, reach, _)| (*id, *reach)).collect();
    assert_eq!(actual, expected);
}

#[test]
fn sole_typed_session_reads_the_source_before_rewriting_writes() {
    let cases: Vec<_> = CASES
        .iter()
        .filter_map(|case| Some((case.id.as_str(), case.typed.as_ref()?, &case.source)))
        .collect();
    assert!(!cases.is_empty());
    let actual: Vec<_> = cases
        .iter()
        .map(|(id, typed, source)| {
            (
                *id,
                sole_typed_session(source, &typed.session, None).then(|| typed.session.clone()),
            )
        })
        .collect();
    let expected: Vec<_> = cases
        .iter()
        .map(|(id, typed, _)| (*id, typed.sole.clone()))
        .collect();
    assert_eq!(actual, expected);
}
