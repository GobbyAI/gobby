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

pub(crate) use exec_results::definitive_exit_code;
pub(crate) use runner_summary::shell_words;
pub(crate) use shell_call_evidence::functions_command;

pub const DIRECT_EXEC_NAMES: &[&str] = &[];
pub const FUNCTIONS_EXEC_NAMES: &[&str] = &[];

pub fn validate_functions_exec_wrapper(_arguments: &Value) -> Option<String> {
    None
}

pub fn functions_exec_shell_input(_arguments: &Value) -> Option<Map<String, Value>> {
    None
}

#[cfg(test)]
mod tests;
