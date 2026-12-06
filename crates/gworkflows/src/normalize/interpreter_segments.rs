//! Translate interpreter source evidence into shell mutation metadata
//! (`_normalization_interpreter_segments.py`).
//!
//! Classifying interpreter source belongs to code navigation's owner; its verdict enters
//! here as typed evidence.

use super::paths::rebase_shell_paths;
use super::segments::{SegmentKind, ShellSegmentMetadata};

/// Proof that a script mutates (`_PythonMutationEvidence`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PythonMutationEvidence {
    /// Every mutated path when each one is a string literal in the script; `None` when
    /// any mutation's scope is not literal.
    pub(crate) targets: Option<Vec<String>>,
    /// Literal targets that surrounding untrusted code could redirect.
    pub(crate) unverified: bool,
}

/// The verdict on an inline `python -c` pipeline (`_PythonExecutionClassification`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PythonExecution {
    ReadOnly,
    Indeterminate,
    Mutation,
}

/// The verdict on an inline `ruby -e` or `node -e` program (`_InlineProgramClassification`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InlineProgram {
    ReadOnly,
    Indeterminate,
    Mutation,
}

/// Interpreter source classification for a shell segment.
///
/// Every method is infallible. A read failure, refusal or pattern runtime error inside an
/// implementation degrades to `Indeterminate` (or no interpreter parts); callers never
/// treat an indeterminate verdict as a proven read or a narrowed write.
pub(crate) trait InterpreterSource {
    /// `_python_pipeline_classifier._inline_interpreter_parts(parts)`.
    fn inline_interpreter_parts(&mut self, parts: &[String]) -> Vec<String>;
    /// `_python_pipeline_classifier._classify_python_pipeline_evidence(parts)`.
    fn python_pipeline_evidence(
        &mut self,
        parts: &[String],
    ) -> (PythonExecution, Option<PythonMutationEvidence>);
    /// `_inline_interpreter_classifier._classify_inline_interpreter(interpreter, arguments)`.
    fn inline_program(&mut self, interpreter: &str, arguments: &[String]) -> InlineProgram;
}

/// A proven interpreter write carrying its literal targets, rebased onto `cwd`.
pub(crate) fn python_write_segment(
    mutation: Option<&PythonMutationEvidence>,
    cwd: Option<&str>,
) -> ShellSegmentMetadata {
    let targets = mutation
        .and_then(|mutation| mutation.targets.as_deref())
        .map(|targets| rebase_shell_paths(targets, cwd))
        .unwrap_or_default();
    let mut metadata = ShellSegmentMetadata::new(SegmentKind::Write);
    metadata.paths = targets.clone();
    metadata.write_paths = targets;
    metadata.repo_mutation = true;
    metadata.unverified_write_scope = mutation.is_some_and(|mutation| mutation.unverified);
    metadata
}
