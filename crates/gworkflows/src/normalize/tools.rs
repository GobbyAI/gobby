//! Top-level tool-field normalization (`_normalization_tools.py`).

pub(crate) mod paths;

use std::path::Path;

use gobby_core::tool_outcomes::normalize_tool_outcome;
use serde_json::{Map, Value};

use self::paths::{
    compact_tool_name, extract_structured_mutation_paths, extract_tool_input_paths,
    is_structured_file_mutation, normalize_apply_patch_input, normalize_file_change_input,
    setdefault_tool_input_paths, structured_write_paths,
};
use super::canonical::{Shell, ShellError};
use super::git::apply::ApplyRewriteScope;
use super::git::rewrite::{
    APPLY_REWRITE_KEY, VALIDATED_APPLY_TEXT, build_apply_rewrite, new_delimiter, simple_apply_words,
};
use super::interpreters::Interpreters;
use super::mcp::normalize_mcp_fields;
use super::metadata::build_canonical_tool_metadata;
use super::navigation::{ReadScope, SourceRead};
use super::path_scope::{apply_path_scope_metadata, current_tool_cwd};
use super::segments::truthy;
use super::tool_input::{
    TOOL_INPUT_ERROR_FIELD, ToolInputErrorCode, decode_string_tool_input, is_non_object_tool_input,
    mark_tool_input_unavailable, tool_input_error, tool_input_source,
};
use crate::matching::navigation::CodeNavigation;
use crate::matching::navigation::metadata::{positive_int, search, source_read};
use crate::matching::navigation::recovery::{annotate_navigation, annotate_navigation_outcome};
use crate::seams::{CheckoutReads, NodeCheckoutBackend};

/// `_TOOL_INPUT_FIELD_ALIASES`: provider field, canonical field.
const TOOL_INPUT_FIELD_ALIASES: [(&str, &str); 6] = [
    ("cmd", "command"),
    ("CommandLine", "command"),
    ("Cwd", "cwd"),
    ("TargetFile", "file_path"),
    ("AbsolutePath", "file_path"),
    ("DirectoryPath", "file_path"),
];

/// `_normalization_shell._SHELL_TOOLS`.
const SHELL_TOOLS: [&str; 10] = [
    "Bash",
    "bash",
    "shell",
    "run_command",
    "run_shell_command",
    "RunShellCommand",
    "ShellTool",
    "commandExecution",
    "exec_command",
    "functions.exec_command",
];

/// The fields that make an event tool-shaped, so its outcome is normalized.
const TOOL_FIELDS: [&str; 6] = [
    "tool_name",
    "toolName",
    "function_name",
    "tool_output",
    "tool_result",
    "tool_response",
];

/// `is_shell_tool`: the name is one of the shell aliases.
pub fn is_shell_tool(tool_name: &str) -> bool {
    SHELL_TOOLS.contains(&tool_name)
}

/// `canonicalize_shell_tool_name`: shell aliases become `Bash`.
pub fn canonicalize_shell_tool_name(tool_name: Value) -> Value {
    match &tool_name {
        Value::String(name) if is_shell_tool(name) => Value::String("Bash".into()),
        _ => tool_name,
    }
}

/// `_get_command_text`: `command`, else `cmd`, when it has non-whitespace text.
fn command_text(tool_input: Option<&Value>) -> Option<&str> {
    let tool_input = tool_input?.as_object()?;
    ["command", "cmd"].into_iter().find_map(|key| {
        tool_input
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
    })
}

/// `code_navigation._positive_int`: a positive int, or a decimal string, never a bool.
fn positive_value(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(number) => number.as_u64().filter(|&value| value > 0),
        Value::String(text) => positive_int(text),
        _ => None,
    }
}

/// Python's `a or b` over two optional fields.
fn either<'v>(first: Option<&'v Value>, second: Option<&'v Value>) -> Option<&'v Value> {
    if first.is_some_and(truthy) {
        first
    } else {
        second
    }
}

/// `code_navigation.line_count_from_tool_input`.
fn line_count_from_tool_input(tool_input: Option<&Value>) -> Option<u64> {
    let tool_input = tool_input?.as_object()?;
    if let Some(count) = ["limit", "line_count", "lineCount"]
        .into_iter()
        .find_map(|key| positive_value(tool_input.get(key)))
    {
        return Some(count);
    }
    let start = positive_value(either(
        tool_input.get("start_line"),
        tool_input.get("startLine"),
    ))?;
    let end = positive_value(either(
        tool_input.get("end_line"),
        tool_input.get("endLine"),
    ))?;
    (end >= start).then(|| end - start + 1)
}

/// `provider_native_input_updates`: canonical input updates moved onto the field names
/// the CLI actually sent. An update that already names the provider field wins.
pub(crate) fn provider_native_input_updates(
    raw_tool_input: &Map<String, Value>,
    updates: &Map<String, Value>,
) -> Map<String, Value> {
    let mut native = updates.clone();
    for (provider, canonical) in TOOL_INPUT_FIELD_ALIASES {
        if native.contains_key(canonical)
            && raw_tool_input.contains_key(provider)
            && !raw_tool_input.contains_key(canonical)
            && let Some(value) = native.remove(canonical)
        {
            native.entry(provider).or_insert(value);
        }
    }
    native
}

/// `_shell_metadata`: canonical shell metadata under the given patch-read grant.
fn shell_metadata<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    command: &str,
    base_cwd: Option<&Path>,
    scope: ApplyRewriteScope,
) -> Result<Map<String, Value>, ShellError> {
    let (mut navigation, mut interpreters) = (CodeNavigation, Interpreters);
    Shell::new(reads, &mut navigation, &mut interpreters)
        .with_apply_scope(scope)
        .normalize(command, None, 0, base_cwd, false, false)
}

/// `_bash_shell_metadata`: a Bash command's metadata, with the validated rewrite of a
/// literal `git apply` when the provider runs rewritten input. A form the rewrite cannot
/// embed is normalized again without the patch read, so it stays an unknown-scope write.
fn bash_shell_metadata<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    data: &mut Map<String, Value>,
    command: &str,
    can_rewrite_input: bool,
) -> Result<Map<String, Value>, ShellError> {
    // A cwd whose link loops or cannot be read refuses the command, so no Git write in it
    // goes without the checkout root Python named.
    let base_cwd = current_tool_cwd(reads, data)?;
    let words = if can_rewrite_input {
        simple_apply_words(command)
    } else {
        None
    };
    let scope = if words.is_some() {
        ApplyRewriteScope::Granted
    } else {
        ApplyRewriteScope::Denied
    };
    let mut metadata = shell_metadata(reads, command, base_cwd.as_deref(), scope)?;
    let Some(validated) = metadata.remove(VALIDATED_APPLY_TEXT) else {
        return Ok(metadata);
    };
    let rewrite = words
        .as_deref()
        .zip(validated.as_str())
        .and_then(|(words, text)| build_apply_rewrite(words, text, new_delimiter));
    match rewrite {
        Some(rewrite) => {
            data.insert(APPLY_REWRITE_KEY.to_owned(), Value::String(rewrite));
            Ok(metadata)
        }
        None => shell_metadata(
            reads,
            command,
            base_cwd.as_deref(),
            ApplyRewriteScope::Denied,
        ),
    }
}

fn kind_is(metadata: &Map<String, Value>, kind: &str) -> bool {
    metadata.get("canonical_tool_kind").and_then(Value::as_str) == Some(kind)
}

fn flag(metadata: &Map<String, Value>, key: &str) -> bool {
    metadata.get(key).is_some_and(truthy)
}

/// `_set_canonical_tool_metadata`: canonical read/search/write semantics across CLIs.
/// Without `shell_metadata`, Bash command analysis (which can run Git) is skipped.
fn set_canonical_tool_metadata<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    data: &mut Map<String, Value>,
    shell_metadata: bool,
    can_rewrite_input: bool,
) -> Result<(), ShellError> {
    data.shift_remove(APPLY_REWRITE_KEY);
    let tool_name = data.get("tool_name").cloned();
    let tool_name = tool_name.as_ref();
    let tool_input = data.get("tool_input").cloned();
    let lower = tool_name
        .and_then(Value::as_str)
        .map(str::to_lowercase)
        .unwrap_or_default();

    let mut metadata = if lower == "read" {
        build_canonical_tool_metadata("read", &[], &[], false, "high", None)
    } else if is_structured_file_mutation(data, tool_name) {
        let paths = extract_structured_mutation_paths(data);
        let write_paths = structured_write_paths(data, tool_name, &paths);
        let mut metadata =
            build_canonical_tool_metadata("write", &paths, &write_paths, true, "high", None);
        metadata.insert("canonical_structured_mutation".into(), Value::Bool(true));
        metadata.insert("canonical_file_paths".into(), paths.into());
        metadata
    } else if matches!(lower.as_str(), "grep_search" | "grep") {
        build_canonical_tool_metadata("search", &[], &[], false, "high", None)
    } else if tool_name.and_then(Value::as_str) == Some("Bash") && shell_metadata {
        match command_text(tool_input.as_ref()) {
            Some(command) => bash_shell_metadata(reads, data, command, can_rewrite_input)?,
            None => Map::new(),
        }
    } else if data.contains_key("mcp_server") && data.contains_key("mcp_tool") {
        build_canonical_tool_metadata("mcp", &[], &[], false, "high", None)
    } else {
        Map::new()
    };

    let mut paths: Vec<String> = match metadata.get("canonical_file_paths") {
        Some(Value::Array(paths)) => paths
            .iter()
            .filter_map(|path| path.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    };
    if paths.is_empty() {
        paths = extract_tool_input_paths(tool_input.as_ref().unwrap_or(&Value::Null));
        if !paths.is_empty() {
            metadata.insert("canonical_file_paths".into(), paths.clone().into());
        }
    }
    if let Some(first) = paths.first()
        && !metadata.contains_key("canonical_file_path")
    {
        metadata.insert("canonical_file_path".into(), first.clone().into());
    }

    if kind_is(&metadata, "read")
        && !metadata.contains_key("canonical_code_navigation_broad")
        && !flag(&metadata, "canonical_code_navigation_segments")
        && !flag(&metadata, "_canonical_pending_source_reads")
    {
        let line_count = line_count_from_tool_input(tool_input.as_ref());
        let read_scope = if line_count.is_some() {
            ReadScope::LineRange
        } else {
            ReadScope::FullFile
        };
        metadata.extend(source_read(
            &paths,
            SourceRead {
                line_count,
                byte_count: None,
                read_scope,
                defer_unresolved: false,
            },
        ));
    }
    if kind_is(&metadata, "search")
        && !flag(&metadata, "canonical_code_index_navigation")
        && !metadata.contains_key("canonical_code_navigation_broad")
    {
        metadata.extend(search());
    }

    // Unproved variable operands remain source reads after all enclosing proofs fail.
    if let Some(Value::Array(pending)) = metadata.remove("_canonical_pending_source_reads") {
        let segments = metadata
            .entry("canonical_code_navigation_segments")
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Value::Array(segments) = segments {
            for record in pending {
                let mut segment = record["scope"].as_object().cloned().unwrap_or_default();
                segment.insert("canonical_file_paths".into(), record["paths"].clone());
                segments.push(Value::Object(segment));
            }
        }
    }
    if let Some(Value::Array(segments)) = metadata.get("canonical_code_navigation_segments")
        && !segments.is_empty()
    {
        // As in the segment merge, a search with no explicit bound is broad.
        let broad =
            segments.iter().any(
                |segment| match segment.get("canonical_code_navigation_broad") {
                    Some(broad) => truthy(broad),
                    None => {
                        segment
                            .get("canonical_code_navigation_action")
                            .and_then(Value::as_str)
                            == Some("search")
                    }
                },
            );
        metadata.insert("canonical_code_navigation_broad".into(), Value::Bool(broad));
    }
    apply_path_scope_metadata(reads, data, &mut metadata, &paths);
    annotate_navigation(reads, data, &mut metadata)?;

    if !paths.is_empty()
        && let Some(tool_input) = data.get_mut("tool_input")
    {
        setdefault_tool_input_paths(tool_input, &paths);
    }
    data.extend(metadata);
    Ok(())
}

/// `normalize_tool_fields`: the primary entry point. `can_rewrite_input` is true only
/// when the provider runs the rewritten input a rule returns; other providers never get
/// a literal `git apply` rewrite.
pub fn normalize_tool_fields<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    data: &mut Map<String, Value>,
    can_rewrite_input: bool,
) -> Result<(), ShellError> {
    normalize(reads, data, true, can_rewrite_input)
}

/// `normalize_tool_display_fields`: as [`normalize_tool_fields`] without Bash command
/// metadata, which can run Git.
pub fn normalize_tool_display_fields<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    data: &mut Map<String, Value>,
) -> Result<(), ShellError> {
    normalize(reads, data, false, false)
}

fn alias_key(data: &mut Map<String, Value>, from: &str, to: &str) {
    if !data.contains_key(to)
        && let Some(value) = data.get(from).cloned()
    {
        data.insert(to.to_owned(), value);
    }
}

/// `_normalize_tool_fields`.
fn normalize<B: NodeCheckoutBackend>(
    reads: &mut CheckoutReads<'_, B>,
    data: &mut Map<String, Value>,
    shell_metadata: bool,
    can_rewrite_input: bool,
) -> Result<(), ShellError> {
    // Phase 1: field aliases. A marker survives only on a repeat pass over input it
    // already replaced; any sender-supplied marker is re-derived or dropped below.
    let prior_error = tool_input_error(data);
    data.shift_remove(TOOL_INPUT_ERROR_FIELD);
    data.shift_remove("canonical_mixed_formatter_mutation");
    let source = tool_input_source(data);

    alias_key(data, "function_name", "tool_name");
    alias_key(data, "toolName", "tool_name");
    if let Some(tool_name) = data.get_mut("tool_name") {
        *tool_name = canonicalize_shell_tool_name(std::mem::take(tool_name));
    }
    for alias in ["toolArgs", "parameters", "args"] {
        alias_key(data, alias, "tool_input");
    }

    // apply_patch input is freeform patch text, never JSON.
    let compact = compact_tool_name(data.get("tool_name"));
    let decoded_string = compact != "applypatch" && decode_string_tool_input(data, source);
    // A list, number, or bool, sent directly or as JSON text, is marked before any
    // Write or apply_patch coercion could turn it into an object (#23179).
    if decoded_string
        && data
            .get("tool_input")
            .is_some_and(|input| !input.is_object())
    {
        mark_tool_input_unavailable(data, source, ToolInputErrorCode::NonObjectJson);
    } else if data.contains_key("tool_name")
        && is_non_object_tool_input(data.get("tool_input").unwrap_or(&Value::Null))
    {
        mark_tool_input_unavailable(data, source, ToolInputErrorCode::NonObject);
    }
    let marked = tool_input_error(data).is_some();

    // Keep the payload the CLI actually sent (first pass wins), so an input rewrite can
    // be returned as a complete replacement instead of echoing normalized keys.
    if let Some(Value::Object(raw)) = data.get("tool_input").cloned() {
        data.entry("_raw_tool_input")
            .or_insert_with(|| Value::Object(raw.clone()));
        if let Some(Value::Object(tool_input)) = data.get_mut("tool_input") {
            for (provider, canonical) in TOOL_INPUT_FIELD_ALIASES {
                if !tool_input.contains_key(canonical)
                    && let Some(value) = raw.get(provider)
                {
                    tool_input.insert(canonical.to_owned(), value.clone());
                }
            }
        }
    }

    if compact == "applypatch" {
        let tool_name = data.get("tool_name").cloned().unwrap_or(Value::Null);
        data.entry("_original_tool_name").or_insert(tool_name);
        data.insert("tool_name".into(), Value::String("Write".into()));
        if !marked {
            let input = normalize_apply_patch_input(data.get("tool_input").unwrap_or(&Value::Null));
            data.insert("tool_input".into(), Value::Object(input));
        }
    } else if data.get("tool_name").and_then(Value::as_str) == Some("Write")
        && let Some(tool_input) = data.remove("tool_input")
    {
        data.insert("tool_input".into(), normalize_file_change_input(tool_input));
    }

    if let Some(prior_error) = prior_error
        && !data.contains_key("tool_input")
    {
        data.entry(TOOL_INPUT_ERROR_FIELD)
            .or_insert_with(|| prior_error.to_value());
    }

    if let Some(Value::Object(tool_input)) = data.get_mut("tool_input")
        && !tool_input.contains_key("file_path")
        && let Some(path) = tool_input.get("path").cloned()
    {
        tool_input.insert("file_path".into(), path);
    }

    // mcp_context {} -> mcp_server / mcp_tool
    if let Some(Value::Object(context)) = data.get("mcp_context").cloned() {
        for (field, key) in [("server_name", "mcp_server"), ("tool_name", "mcp_tool")] {
            if let Some(value) = context.get(field).filter(|value| truthy(value)) {
                data.entry(key).or_insert_with(|| value.clone());
            }
        }
    }

    // Phase 2: MCP prefix/inner extraction and output aliases.
    normalize_mcp_fields(data);

    // Native command fields can retain a shell wrapper or a stale command.
    if let Some(command) = data
        .get("tool_input")
        .and_then(Value::as_object)
        .and_then(|tool_input| tool_input.get("command"))
        .cloned()
    {
        data.insert("command".into(), command);
    }

    // Phase 2.5: canonical read/search/write semantics.
    set_canonical_tool_metadata(reads, data, shell_metadata, can_rewrite_input)?;

    // Phase 3: machine-readable outcomes, only for tool-shaped data, so session and turn
    // events keep their payloads.
    if TOOL_FIELDS.iter().any(|field| data.contains_key(*field)) {
        // `_detect_tool_error`: retain the legacy error alias.
        let normalized = normalize_tool_outcome(data, None, None);
        normalized.writes.apply(data);
        if normalized.outcome.succeeded() == Some(false) {
            data.entry("is_error").or_insert(Value::Bool(true));
        }
        annotate_navigation_outcome(reads, data);
    }
    Ok(())
}
