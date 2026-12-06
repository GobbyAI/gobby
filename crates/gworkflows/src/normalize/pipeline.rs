//! Safety checks for shell stdin consumers, pipeline stages and output markers
//! (`_normalization_pipeline.py`).

use super::commands::CommandInputs;
use super::interpreter_segments::InterpreterSource;
use super::shell::ShellToken;
use crate::seams::{CheckoutReadError, NodeCheckoutBackend};
use std::path::Path;

pub(crate) fn stdin_program_interpreter(
    _interpreters: &mut dyn InterpreterSource,
    _parts: &[String],
) -> Option<String> {
    None
}

pub(crate) fn interpreter_reads_program_from_stdin(
    _interpreters: &mut dyn InterpreterSource,
    _parts: &[String],
) -> bool {
    false
}

/// Whether a pipeline stage only filters stdin: no operands, no mutation, proven read-only.
pub(crate) fn is_read_only_pipeline_stage<B: NodeCheckoutBackend>(
    _tokens: &[ShellToken],
    _parts: &[String],
    _raw_parts: Option<&[String]>,
    _cwd: Option<&str>,
    _base_cwd: Option<&Path>,
    _inputs: &mut CommandInputs<'_, '_, B>,
) -> Result<bool, CheckoutReadError> {
    Ok(false)
}

/// Side-effect-free `echo` segments used as output markers.
pub(crate) fn is_neutral_echo_segment(_tokens: &[ShellToken], _parts: &[String]) -> bool {
    false
}
