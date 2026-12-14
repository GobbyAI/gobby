//! Conformance probe for the fixed regular expressions and flags the normalizers compile,
//! each answered by the pattern or predicate that owns it in this crate.
//!
//! A request is `{"id", "subject"}`; the answer is whether the owner accepts the subject
//! under the recorded operation (`search`, `match` or `fullmatch`). Every owner is anchored
//! as its recorded operation requires, so its own test answers each operation alike.

use regex::Regex;
use serde_json::Value;

use super::command_match::environment::parameters::{
    INDEXED_PARAMETER, LITERAL_ARITHMETIC, SUBSTRING_PARAMETER,
};
use super::command_match::heredoc::OUTPUT_PROCESS_SUBSTITUTION;
use super::command_match::subjects::{PROJECTION_ESCAPE, SUBSTITUTION_OPENING};
use super::command_match::uv::TOOL_SPEC_SUFFIX;
use super::command_match::variables::{ASSIGNMENT, DEFAULT, REFERENCE};
use super::command_match::{ECHO_FLAGS, SU_COMMAND_OPTION};
use super::git::rewrite::SIMPLE_WORD;
use super::launch::{
    EXPANSION_REFERENCE, FD_ALIAS, GROUP_MARKER, INPUT_REDIRECT, OPAQUE_MARKER,
    PROCESS_INPUT_MARKER, PROCESS_OUTPUT_MARKER, PYTHON_NAME,
};
use super::patch::HUNK;
use super::paths::{APPLY_PATCH_FILE, APPLY_PATCH_MOVE};
use crate::matching::navigation::{count_only_reader, metadata, recovery};
use crate::matching::patterns::compile;

/// Whether the owner of fixed pattern `id` accepts the probe's subject.
pub fn fixed_regex(probe: &Value) -> Result<Value, String> {
    let id = probe["id"].as_str().ok_or("probe id")?;
    let subject = probe["subject"].as_str().ok_or("probe subject")?;
    let predicate = super::interpreters::inline_fixed_regex(id, subject)
        .or_else(|| super::commands::fixed_regex(id, subject))
        .or_else(|| super::cwd::fixed_regex(id, subject))
        .or_else(|| metadata::fixed_regex(id, subject))
        .or_else(|| recovery::fixed_regex(id, subject));
    if let Some(accepted) = predicate {
        return Ok(Value::Bool(accepted));
    }
    if id == "count_only_reader_option" {
        let reader = ["head".to_owned(), subject.to_owned()];
        return Ok(Value::Bool(count_only_reader(&reader)));
    }
    // The parity constructs are read by the rule pattern compiler until each has a native
    // fixed pattern that states the Python construct it maps.
    let parity = match id {
        "parity_unicode_word" => Some(r"^\w+$"),
        "parity_unicode_digit" => Some(r"^\d+$"),
        "parity_scoped_flags" => Some(r"(?im:^hello$)\n(?s:a.b)(?-i:Z)"),
        "parity_scoped_ascii" => Some(r"(?a:^\w+)$"),
        _ => None,
    };
    if let Some(pattern) = parity {
        let compiled = compile(pattern).map_err(|error| format!("{id}: {error:?}"))?;
        let matched = compiled
            .search(subject)
            .map_err(|error| format!("{id}: {error:?}"))?;
        return Ok(Value::Bool(matched));
    }
    let owner: &Regex = match id {
        "apply_word" => &SIMPLE_WORD,
        "apply_hunk" => &HUNK,
        "apply_patch_file" => &APPLY_PATCH_FILE,
        "apply_patch_move" => &APPLY_PATCH_MOVE,
        "shell_substitution_opening" => &SUBSTITUTION_OPENING,
        "wrapper_command_option" => &SU_COMMAND_OPTION,
        "wrapper_echo_flags" => &ECHO_FLAGS,
        "wrapper_projection_escape" => &PROJECTION_ESCAPE,
        "heredoc_output_substitution" => &OUTPUT_PROCESS_SUBSTITUTION,
        "uv_tool_suffix" => &TOOL_SPEC_SUFFIX,
        "shell_assignment" => &ASSIGNMENT,
        "shell_reference" => &REFERENCE,
        "shell_default" => &DEFAULT,
        "environment_index" => &INDEXED_PARAMETER,
        "environment_substring" => &SUBSTRING_PARAMETER,
        "environment_arithmetic" => &LITERAL_ARITHMETIC,
        "launch_python_name" => &PYTHON_NAME,
        "launch_group" => &GROUP_MARKER,
        "launch_process_output" => &PROCESS_OUTPUT_MARKER,
        "launch_process_input" => &PROCESS_INPUT_MARKER,
        "launch_input_redirect" => &INPUT_REDIRECT,
        "launch_fd_alias" => &FD_ALIAS,
        "launch_expansion_reference" => &EXPANSION_REFERENCE,
        // A search: the marker may sit anywhere in a word.
        "launch_opaque_marker" => &OPAQUE_MARKER,
        other => return Err(format!("no native owner for fixed pattern {other}")),
    };
    Ok(Value::Bool(owner.is_match(subject)))
}
