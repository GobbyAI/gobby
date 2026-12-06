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
pub use shell_call_evidence::{functions_exec_shell_input, validate_functions_exec_wrapper};

/// Direct shell tool names (Python `execution_chain.py:25`).
pub const DIRECT_EXEC_NAMES: &[&str] = &["exec_command", "functions.exec_command"];
/// Code-mode cell tool names (Python `execution_chain.py:24`).
pub const FUNCTIONS_EXEC_NAMES: &[&str] = &["exec", "functions.exec"];

#[cfg(test)]
mod tests;
