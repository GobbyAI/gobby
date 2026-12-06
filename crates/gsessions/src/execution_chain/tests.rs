use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::{Map, Value};

use super::{
    DIRECT_EXEC_NAMES, FUNCTIONS_EXEC_NAMES, functions_exec_shell_input,
    validate_functions_exec_wrapper,
};

// Python execution_chain.py:24–25,181–206,243–256, captured with uv run --no-sync.
// Receipt SHA-256: af379650e75103c0a843fb4ba67d2678958f34fd89449716a5ca4110597cb1fd
// (oracle eaa48964a77a8679733105e7da4b5dc5ba98a73f01581d809831188290eb4baf); green 4b
// appended two relative-workdir cases to the red 4a receipt 2590b19d.
static RECEIPT: LazyLock<Receipt> = LazyLock::new(|| {
    serde_json::from_str(include_str!("hook_adapter_receipt.json")).expect("Python receipt")
});

#[derive(Deserialize)]
struct Receipt {
    direct_exec_names: Vec<String>,
    functions_exec_names: Vec<String>,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    arguments: Value,
    wrapper_error: Option<String>,
    shell_input: Option<Map<String, Value>>,
}

#[test]
fn direct_exec_names_match_python() {
    let mut names = DIRECT_EXEC_NAMES.to_vec();
    names.sort_unstable();
    assert_eq!(names, RECEIPT.direct_exec_names);
}

#[test]
fn functions_exec_names_match_python() {
    let mut names = FUNCTIONS_EXEC_NAMES.to_vec();
    names.sort_unstable();
    assert_eq!(names, RECEIPT.functions_exec_names);
}

#[test]
fn functions_exec_wrapper_messages_match_python() {
    let actual: Vec<_> = RECEIPT
        .cases
        .iter()
        .map(|case| (&case.name, validate_functions_exec_wrapper(&case.arguments)))
        .collect();
    let expected: Vec<_> = RECEIPT
        .cases
        .iter()
        .map(|case| (&case.name, case.wrapper_error.clone()))
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn functions_exec_shell_input_matches_python() {
    let actual: Vec<_> = RECEIPT
        .cases
        .iter()
        .map(|case| (&case.name, functions_exec_shell_input(&case.arguments)))
        .collect();
    let expected: Vec<_> = RECEIPT
        .cases
        .iter()
        .map(|case| (&case.name, case.shell_input.clone()))
        .collect();
    assert_eq!(actual, expected);
}
