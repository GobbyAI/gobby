use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::json;
use serde_json::{Map, Value};

use super::{
    DIRECT_EXEC_NAMES, FUNCTIONS_EXEC_NAMES, functions_exec_shell_input,
    validate_functions_exec_wrapper,
};
use crate::execution_chain as public;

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

// Python execution_chain.py:26–27,72,285,325,403,472,522,534,549,559,570.
// Captured with uv run --no-sync; receipt SHA-256:
// 2759efee787387385e0f22f72a85b1c08b940aa2ad9c662ac2b7fb12970ba580
// (oracle fe920cc8a1c52d545136e015051453036735a9c098cd3a29743ac1cf46d789d2).
// All expectations match that receipt except the D84 i64 bound noted below.
#[test]
fn public_wait_and_stdin_names_match_python() {
    let mut wait = public::WAIT_NAMES.to_vec();
    wait.sort_unstable();
    let mut stdin = public::WRITE_STDIN_NAMES.to_vec();
    stdin.sort_unstable();
    assert_eq!(
        (wait, stdin),
        (
            vec!["functions.wait", "wait"],
            vec!["functions.write_stdin", "write_stdin"]
        )
    );
}

// Python execution_chain.py:72, 285, 325. These are inert argument objects.
#[test]
fn public_argument_extractors_match_python() {
    let command = json!({"cmd":"printf hello"});
    let stdin = json!({"session_id":42});
    assert_eq!(
        (
            public::extract_functions_exec_command(&command),
            public::extract_functions_write_stdin_session_id(&stdin),
            public::extract_direct_write_stdin_session_id(&stdin),
        ),
        (
            Some("printf hello".into()),
            Some("42".into()),
            Some("42".into())
        )
    );
}

// Python execution_chain.py:403, 472, 534.
#[test]
fn public_structured_reader_helpers_match_python() {
    let value = json!({"session_id":42,"output":"hello"});
    let result = value.as_object().expect("fixture object");
    assert_eq!(
        (
            public::decoded_exec_results(&value, false),
            public::structured_exec_results(&value),
            public::exec_session_id(result),
        ),
        (
            vec![result.clone()],
            vec![result.clone()],
            Some("42".into())
        )
    );
}

// Python execution_chain.py:522. Rust's public integer result is bounded to i64 (D84).
#[test]
fn public_definitive_exit_code_matches_representable_integers() {
    for (value, expected) in [
        (json!(0), Some(0)),
        (json!(-3), Some(-3)),
        (json!(u64::MAX), None),
    ] {
        let result = json!({"exit_code":value});
        assert_eq!(
            public::definitive_exit_code(result.as_object().expect("fixture object")),
            expected
        );
    }
}

// Python execution_chain.py:549, 559. Ordinary captured envelope shapes, parsed as text only.
#[test]
fn public_direct_result_extractors_match_python() {
    let terminal = json!(
        "Chunk ID: fixture\nWall time: 1.0 seconds\nProcess exited with code 0\nFinal output:\nhello"
    );
    let running =
        json!("Chunk ID: fixture\nWall time: 1.0 seconds\nProcess running with session ID 42\n");
    let expected = json!({"exit_code":0,"output":"hello"});
    assert_eq!(
        (
            public::extract_direct_exec_terminal_result(&terminal),
            public::extract_direct_exec_running_session_id(&running)
        ),
        (expected.as_object().cloned(), Some("42".into()))
    );
}

// Python execution_chain.py:570 and extract_wait_cell_id immediately following.
#[test]
fn public_cell_id_helpers_match_python() {
    let yielded = json!({"tool_output":"Script running with cell ID fixture-1"});
    let wait = json!({"tool_input":{"cell_id":"fixture-1"}});
    assert_eq!(
        (
            public::extract_yielded_cell_id(yielded.as_object().expect("fixture object")),
            public::extract_wait_cell_id(wait.as_object().expect("fixture object"))
        ),
        (Some("fixture-1".into()), Some("fixture-1".into()))
    );
}
