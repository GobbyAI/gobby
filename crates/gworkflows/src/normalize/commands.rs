//! Classify plain shell commands independently of recursive shell execution
//! (`_normalization_base_commands.py`).
//!
//! Git dispatch, search segments and uv belong to a later pair; until then each enters
//! through one placeholder that keeps the command unresolved.

mod bindings;
mod files;

#[cfg_attr(not(test), allow(unused_imports, reason = "red stubs: only tests import these"))]
pub(crate) use bindings::*;
#[cfg_attr(not(test), allow(unused_imports, reason = "red stubs: only tests import these"))]
pub(crate) use files::classify_file_command;

use super::interpreter_segments::InterpreterSource;
use super::navigation::Navigation;
use super::segments::{SegmentKind, ShellSegmentMetadata};
use crate::seams::{CheckoutReadError, CheckoutReads, NodeCheckoutBackend};
use std::collections::BTreeMap;
use std::path::Path;

/// What plain-command classification reads through: the checkout, and the typed inputs
/// of code navigation and interpreter source classification.
pub(crate) struct CommandInputs<'a, 'r, B: NodeCheckoutBackend> {
    pub(crate) reads: &'a mut CheckoutReads<'r, B>,
    pub(crate) navigation: &'a mut dyn Navigation,
    pub(crate) interpreters: &'a mut dyn InterpreterSource,
    /// Literal values of the command's leading bare assignments.
    pub(crate) bindings: &'a BTreeMap<String, String>,
}

/// `code_navigation.shell_command_name`.
pub(crate) fn shell_command_name(command: &str) -> &str {
    command.rsplit('/').next().unwrap_or(command)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExecutionCommand {
    pub(crate) parts: Option<Vec<String>>,
    pub(crate) cwd: Option<String>,
    pub(crate) read_only: bool,
    pub(crate) directory_proven: bool,
}

/// Expose package-runner argv and its explicit working directory for normal classification.
pub(crate) fn unwrap_execution_command(_parts: &[String], _cwd: Option<&str>) -> ExecutionCommand {
    ExecutionCommand {
        parts: None,
        cwd: None,
        read_only: false,
        directory_proven: false,
    }
}

/// Keep environment and runner effects in the proof before argv is discarded.
pub(crate) fn execution_context_is_read_only(_parts: &[String]) -> bool {
    false
}

/// Recognize formatter write modes after execution wrappers are removed.
pub(crate) fn formatter_mutates(_parts: &[String]) -> bool {
    false
}

/// Keep write evidence while withholding execution and stdin scope proof.
pub(crate) fn unresolved_execution_metadata(
    _item: &ShellSegmentMetadata,
    _cwd: Option<&str>,
    _outputs: &[String],
    _stdin_arguments: bool,
) -> ShellSegmentMetadata {
    ShellSegmentMetadata::new(SegmentKind::Execute)
}

/// The reader xargs runs directly on stdin-supplied files: cat, head, tail or nl.
///
/// These xargs flags only split stdin, substitute file names or skip empty input. None of
/// the readers can write or execute, so any options keep them reads. The flag reports
/// replace mode, where a file name can land in any reader word, so no bound holds.
pub(crate) fn xargs_reader(_parts: &[String]) -> Option<(Vec<String>, bool)> {
    None
}

/// Classify one plain command segment.
#[allow(clippy::too_many_arguments, reason = "mirrors Python's keyword arguments")]
pub(crate) fn classify_base_command<B: NodeCheckoutBackend>(
    _parts: &[String],
    _cwd: Option<&str>,
    _shell_stdin: bool,
    _base_cwd: Option<&Path>,
    _raw_parts: Option<&[String]>,
    _preprocessor_read_only: bool,
    _inputs: &mut CommandInputs<'_, '_, B>,
) -> Result<ShellSegmentMetadata, CheckoutReadError> {
    Ok(ShellSegmentMetadata::new(SegmentKind::Execute))
}

/// Surface literal iteration paths from a `for <var> in ...` header.
///
/// The loop body arrives as separate segments whose operands are unexpanded variables
/// (dropped as path evidence), so the header's literal list is the only scope signal a
/// `for f in <paths>; do grep ... "$f"` command has.
pub(crate) fn classify_for_loop_header(_parts: &[String], _cwd: Option<&str>) -> ShellSegmentMetadata {
    ShellSegmentMetadata::new(SegmentKind::Execute)
}
