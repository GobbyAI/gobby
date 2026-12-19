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

/// Code-mode wait tool names (Python `execution_chain.py:26`).
pub const WAIT_NAMES: &[&str] = &["wait", "functions.wait"];
/// Direct stdin tool names (Python `execution_chain.py:27`).
pub const WRITE_STDIN_NAMES: &[&str] = &["write_stdin", "functions.write_stdin"];

pub fn extract_functions_exec_command(arguments: &Value) -> Option<String> {
    shell_call_evidence::functions_command(arguments)
}
pub fn extract_functions_write_stdin_session_id(arguments: &Value) -> Option<String> {
    shell_call_evidence::functions_session(arguments)
}
pub fn extract_direct_write_stdin_session_id(arguments: &Value) -> Option<String> {
    shell_call_evidence::session_id(
        shell_call_evidence::object_arguments(arguments)?.get("session_id")?,
    )
}
pub fn decoded_exec_results(
    value: &Value,
    expects_serialized_result: bool,
) -> Vec<Map<String, Value>> {
    exec_results::decoded_results(value, expects_serialized_result)
}
/// Read structured result objects without interpreting output text as receipts.
pub fn structured_exec_results(value: &Value) -> Vec<Map<String, Value>> {
    exec_results::structured_results(value)
}
pub fn exec_session_id(result: &Map<String, Value>) -> Option<String> {
    exec_results::result_session_id(result)
}
/// Python `execution_chain.py:210`.
pub fn extract_direct_exec_command(_arguments: &Value) -> Option<String> {
    None
}
/// Python `execution_chain.py:224`.
pub fn extract_direct_exec_workdir(_arguments: &Value) -> Option<String> {
    None
}
/// The native exec completion envelope of one text (Python `execution_chain.py:29`).
pub fn direct_exec_terminal_in_text(_text: &str) -> Option<Map<String, Value>> {
    None
}
pub fn extract_direct_exec_terminal_result(value: &Value) -> Option<Map<String, Value>> {
    exec_results::direct_terminal(value)
}
pub fn extract_direct_exec_running_session_id(value: &Value) -> Option<String> {
    exec_results::direct_running(value)
}
pub fn extract_yielded_cell_id(data: &Map<String, Value>) -> Option<String> {
    exec_results::yielded_cell(
        data.get("tool_output")
            .or_else(|| data.get("tool_response"))?,
    )
}
pub fn extract_wait_cell_id(data: &Map<String, Value>) -> Option<String> {
    shell_call_evidence::session_id(data.get("tool_input")?.as_object()?.get("cell_id")?)
}

#[cfg(test)]
mod cell_template_cases;
#[cfg(test)]
mod tests;
