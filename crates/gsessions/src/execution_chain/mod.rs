use serde_json::{Map, Value};

pub mod cell_shell_reach;
pub mod chain;
mod exec_results;
pub mod literal_shell_calls;
pub mod native_exec_failures;
pub mod pending_execution;
pub mod rollout_prefix;
pub mod runner_outcomes;
mod runner_summary;
mod shell_call_evidence;
mod typed_latch;

pub use exec_results::definitive_exit_code;
pub(crate) use runner_summary::shell_words;
pub(crate) use shell_call_evidence::functions_command;
pub use shell_call_evidence::{functions_exec_shell_input, validate_functions_exec_wrapper};

/// Direct shell tool names (Python `execution_chain.py:25`).
pub const DIRECT_EXEC_NAMES: &[&str] = &["exec_command", "functions.exec_command"];
/// Code-mode cell tool names (Python `execution_chain.py:24`).
pub const FUNCTIONS_EXEC_NAMES: &[&str] = &["exec", "functions.exec"];

pub const WAIT_NAMES: &[&str] = &[];
pub const WRITE_STDIN_NAMES: &[&str] = &[];

pub fn extract_functions_exec_command(_arguments: &Value) -> Option<String> {
    None
}
pub fn extract_functions_write_stdin_session_id(_arguments: &Value) -> Option<String> {
    None
}
pub fn extract_direct_write_stdin_session_id(_arguments: &Value) -> Option<String> {
    None
}
pub fn decoded_exec_results(
    _value: &Value,
    _expects_serialized_result: bool,
) -> Vec<Map<String, Value>> {
    Vec::new()
}
pub fn structured_exec_results(_value: &Value) -> Vec<Map<String, Value>> {
    Vec::new()
}
pub fn exec_session_id(_result: &Map<String, Value>) -> Option<String> {
    None
}
pub fn extract_direct_exec_terminal_result(_value: &Value) -> Option<Map<String, Value>> {
    None
}
pub fn extract_direct_exec_running_session_id(_value: &Value) -> Option<String> {
    None
}
pub fn extract_yielded_cell_id(_data: &Map<String, Value>) -> Option<String> {
    None
}
pub fn extract_wait_cell_id(_data: &Map<String, Value>) -> Option<String> {
    None
}

#[cfg(test)]
mod tests;
