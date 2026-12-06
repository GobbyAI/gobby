//! Safety checks for shell stdin consumers, pipeline stages and output markers
//! (`_normalization_pipeline.py`).

use super::commands::{CommandInputs, classify_base_command, shell_command_name};
use super::interpreter_segments::{InterpreterSource, PythonExecution};
use super::redirects::has_mutating_output_redirection;
use super::segments::SegmentKind;
use super::shell::{ShellToken, has_shell_input_redirection, kept_after_redirections};
use crate::seams::{CheckoutReadError, NodeCheckoutBackend};
use std::path::Path;

const READ_ONLY_FILTERS: [&str; 12] = [
    "cat", "cut", "grep", "head", "jq", "rg", "sed", "sort", "tail", "tr", "uniq", "wc",
];
const STDIN_INTERPRETERS: [&str; 4] = ["node", "python", "python3", "ruby"];

fn stdin_interpreter(
    interpreters: &mut dyn InterpreterSource,
    parts: &[String],
) -> Option<(String, Vec<String>)> {
    let interpreter_parts = interpreters.inline_interpreter_parts(parts);
    let (first, arguments) = interpreter_parts.split_first()?;
    let interpreter = shell_command_name(first);
    STDIN_INTERPRETERS
        .contains(&interpreter)
        .then(|| (interpreter.to_owned(), arguments.to_vec()))
}

pub(crate) fn stdin_program_interpreter(
    interpreters: &mut dyn InterpreterSource,
    parts: &[String],
) -> Option<String> {
    stdin_interpreter(interpreters, parts).map(|(interpreter, _)| interpreter)
}

pub(crate) fn interpreter_reads_program_from_stdin(
    interpreters: &mut dyn InterpreterSource,
    parts: &[String],
) -> bool {
    let Some((_, arguments)) = stdin_interpreter(interpreters, parts) else {
        return false;
    };
    if arguments.iter().any(|flag| {
        matches!(flag.as_str(), "-c" | "-e" | "--eval" | "-m") || flag.starts_with("--eval=")
    }) {
        return false;
    }
    arguments.iter().any(|argument| argument == "-")
        || arguments.iter().all(|argument| argument.starts_with('-'))
}

/// Whether a pipeline stage only filters stdin: no operands, no mutation, proven read-only.
pub(crate) fn is_read_only_pipeline_stage<B: NodeCheckoutBackend>(
    tokens: &[ShellToken],
    parts: &[String],
    raw_parts: Option<&[String]>,
    cwd: Option<&str>,
    base_cwd: Option<&Path>,
    inputs: &mut CommandInputs<'_, '_, B>,
) -> Result<bool, CheckoutReadError> {
    let Some(first) = parts.first() else {
        return Ok(false);
    };
    if has_shell_input_redirection(tokens) || has_mutating_output_redirection(tokens) {
        return Ok(false);
    }
    let cmd = shell_command_name(first);
    if !READ_ONLY_FILTERS.contains(&cmd) {
        return Ok(
            inputs.interpreters.python_pipeline_evidence(parts).0 == PythonExecution::ReadOnly
        );
    }
    let command_tokens = &tokens[tokens.len().saturating_sub(parts.len())..];
    let kept = kept_after_redirections(command_tokens, true);
    let raw_parts = match raw_parts {
        // Python pairs tokens and raw words strictly; a length mismatch proves nothing.
        Some(raw) if raw.len() != command_tokens.len() => return Ok(false),
        Some(raw) => Some(
            kept.iter()
                .map(|&index| raw[index].clone())
                .collect::<Vec<_>>(),
        ),
        None => None,
    };
    let words: Vec<String> = kept
        .iter()
        .map(|&index| command_tokens[index].value.clone())
        .collect();
    // Only stdin-only filters can skip ordinary command classification. Explicit file
    // operands retain the same read or mutation semantics at every stage.
    let metadata = classify_base_command(
        &words,
        cwd,
        true,
        base_cwd,
        raw_parts.as_deref(),
        false,
        inputs,
    )?;
    Ok(metadata.paths.is_empty()
        && !metadata.repo_mutation
        && metadata.proven_read_only()
        && (cmd != "sed" || metadata.kind == SegmentKind::Read))
}

/// Side-effect-free `echo` segments used as output markers.
pub(crate) fn is_neutral_echo_segment(tokens: &[ShellToken], parts: &[String]) -> bool {
    if parts
        .first()
        .is_none_or(|first| shell_command_name(first) != "echo")
    {
        return false;
    }
    if has_shell_input_redirection(tokens) || has_mutating_output_redirection(tokens) {
        return false;
    }
    // `$` or a backquote in an argument implies substitution rather than a plain marker.
    !parts[1..].iter().any(|part| part.contains(['$', '`']))
}
