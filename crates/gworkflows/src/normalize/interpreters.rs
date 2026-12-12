//! Interpreter source classification: inline `python -c`, `ruby -e` and `node -e` programs
//! and interpreter heredocs read from stdin.
//!
//! RULE-N1's segment classifier asks through [`InterpreterSource`]; this module is the
//! implementation that reads and classifies the program text.

mod inline;
mod python_ast;
mod python_launch;
mod python_mutation;
mod python_pipeline;
mod python_safety;

use super::interpreter_segments::{
    InlineProgram, InterpreterSource, PythonExecution, PythonMutationEvidence, python_write_segment,
};
use super::segments::{Confidence, SegmentKind, ShellSegmentMetadata};

pub(crate) use inline::classify_interpreter_source;
#[cfg(feature = "test-support")]
pub(in crate::normalize) use inline::fixed_regex as inline_fixed_regex;
pub(in crate::normalize) use python_launch::process_commands;
pub(in crate::normalize) use python_pipeline::inline_interpreter_parts;

/// The interpreter classifiers behind [`InterpreterSource`]. They read nothing but the
/// program text they are given, so the implementation holds no state.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Interpreters;

impl InterpreterSource for Interpreters {
    fn inline_interpreter_parts(&mut self, parts: &[String]) -> Vec<String> {
        python_pipeline::inline_interpreter_parts(parts)
    }

    fn python_pipeline_evidence(
        &mut self,
        parts: &[String],
    ) -> (PythonExecution, Option<PythonMutationEvidence>) {
        python_pipeline::pipeline_evidence(parts)
    }

    fn inline_program(&mut self, interpreter: &str, arguments: &[String]) -> InlineProgram {
        inline::classify_inline_interpreter(interpreter, arguments)
    }
}

/// `_classify_python_source_evidence(script)`: the verdict on a Python program and a
/// mutation's evidence, unverified targets included.
pub(crate) fn python_source_evidence(
    script: &str,
) -> (PythonExecution, Option<PythonMutationEvidence>) {
    python_pipeline::source_evidence(script)
}

/// `_classify_stdin_python`: reclassify a lone interpreter heredoc from its body.
///
/// Python mutations carry literal targets as write paths. Ambiguous shell shapes keep
/// their conservative unscoped write classification.
pub(crate) fn classify_stdin_python(
    metadata: Vec<ShellSegmentMetadata>,
    heredoc_bodies: &[String],
) -> Vec<ShellSegmentMetadata> {
    let flagged = |item: &ShellSegmentMetadata| {
        item.stdin_program_interpreter
            .as_deref()
            .is_some_and(|interpreter| !interpreter.is_empty())
    };
    let mut candidates = metadata.iter().filter(|item| flagged(item));
    let (Some(stdin), None, [body]) = (candidates.next(), candidates.next(), heredoc_bodies) else {
        return metadata;
    };
    let interpreter = stdin
        .stdin_program_interpreter
        .as_deref()
        .unwrap_or_default();
    let (is_mutation, is_read_only, mutation) = if matches!(interpreter, "python" | "python3") {
        let (classification, mutation) = python_source_evidence(body);
        (
            classification == PythonExecution::Mutation,
            classification == PythonExecution::ReadOnly,
            mutation,
        )
    } else {
        let classification = classify_interpreter_source(interpreter, body);
        (
            classification == InlineProgram::Mutation,
            classification == InlineProgram::ReadOnly,
            None,
        )
    };
    let replacement = if is_mutation {
        python_write_segment(mutation.as_ref(), stdin.cwd.as_deref())
    } else {
        let mut replacement = ShellSegmentMetadata::new(SegmentKind::Execute);
        replacement.read_only = Some(is_read_only);
        replacement.confidence = if is_read_only {
            Confidence::High
        } else {
            Confidence::Low
        };
        replacement.shell_words = stdin.shell_words.clone();
        replacement
    };
    metadata
        .into_iter()
        .map(|item| {
            if flagged(&item) {
                replacement.clone()
            } else {
                item
            }
        })
        .collect()
}

#[cfg(test)]
#[path = "interpreters/tests.rs"]
mod tests;
