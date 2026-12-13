//! File path and write payload normalization helpers (`_normalization_paths.py`).
//!
//! `_append_unique_path` and `_parse_apply_patch_paths` live in `normalize::paths`.

use crate::normalize::paths::{append_unique_path, parse_apply_patch_paths};
use crate::normalize::pyre::{py_splitlines, py_strip};
use regex::Regex;
use serde_json::{Map, Value};
use std::sync::LazyLock;

static APPLY_PATCH_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A\*\*\* (?P<operation>Update|Add|Delete) File: (?P<path>.+)\n?\z")
        .expect("apply_patch file pattern")
});
static APPLY_PATCH_MOVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A\*\*\* Move to: (.+)\n?\z").expect("apply_patch move pattern"));
/// Python's `str.isalnum` for one character: exactly categories `L*` and `N*`.
static ALNUM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A[\p{L}\p{N}]\z").expect("alphanumeric class"));

const PATH_FIELDS: [&str; 18] = [
    "file_path",
    "filePath",
    "path",
    "AbsolutePath",
    "DirectoryPath",
    "target_file",
    "targetFile",
    "TargetFile",
    "old_path",
    "oldPath",
    "source_path",
    "sourcePath",
    "new_path",
    "newPath",
    "target_path",
    "targetPath",
    "destination_path",
    "destinationPath",
];
const PATH_LIST_FIELDS: [&str; 3] = ["file_paths", "filePaths", "paths"];
const APPLY_PATCH_TEXT_FIELDS: [&str; 5] = ["command", "patch", "content", "text", "diff"];
const EMBEDDED_PATCH_TEXT_FIELDS: [&str; 3] = ["command", "patch", "diff"];
const NESTED_PAYLOAD_FIELDS: [&str; 14] = [
    "arguments",
    "args",
    "input",
    "parameters",
    "tool_input",
    "toolInput",
    "tool_output",
    "toolOutput",
    "tool_response",
    "toolResponse",
    "tool_result",
    "toolResult",
    "result",
    "structuredContent",
];
const STRUCTURED_MUTATION_FIELDS: [&str; 9] = [
    "tool_input",
    "toolInput",
    "tool_output",
    "toolOutput",
    "tool_response",
    "toolResponse",
    "tool_result",
    "toolResult",
    "result",
];

/// `_normalization_paths.CANONICAL_WRITE_TOOL_NAMES` (:48).
pub(crate) const CANONICAL_WRITE_TOOL_NAMES: [&str; 24] = [
    "apply_patch",
    "applypatch",
    "create",
    "create_file",
    "createfile",
    "delete_file",
    "deletefile",
    "edit",
    "edit_file",
    "editfile",
    "move_file",
    "movefile",
    "multi_edit",
    "multiedit",
    "notebook_edit",
    "notebookedit",
    "patch_file",
    "patchfile",
    "replace",
    "search_replace",
    "searchreplace",
    "write",
    "write_file",
    "writefile",
];
const MCP_FILE_MUTATION_LEAF_TOOLS: [&str; 8] = [
    "apply_patch",
    "create_file",
    "delete_file",
    "edit_file",
    "move_file",
    "patch_file",
    "replace_file",
    "write_file",
];
const STRUCTURED_NON_AUTHORING_TOOL_NAMES: [&str; 2] = ["deletefile", "movefile"];

/// `_append_unique_path` for an arbitrary value: only strings are appended.
fn append_value(paths: &mut Vec<String>, value: Option<&Value>) {
    if let Some(Value::String(path)) = value {
        append_unique_path(paths, path);
    }
}

/// `dict.setdefault` of `file_path` (first path) and, for several, `file_paths`.
fn set_default_paths(map: &mut Map<String, Value>, paths: &[String]) {
    let Some(first) = paths.first() else {
        return;
    };
    map.entry("file_path")
        .or_insert_with(|| Value::String(first.clone()));
    if paths.len() > 1 {
        map.entry("file_paths")
            .or_insert_with(|| paths.iter().cloned().map(Value::String).collect());
    }
}

fn changes_paths(changes: &[Value], paths: &mut Vec<String>) {
    for change in changes {
        for path in extract_change_paths(change) {
            append_unique_path(paths, &path);
        }
    }
}

/// `_normalization_paths._extract_change_paths` (:100).
pub(crate) fn extract_change_paths(change: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    if let Value::Object(change) = change {
        for key in PATH_FIELDS {
            append_value(&mut paths, change.get(key));
        }
    }
    paths
}

/// `_normalization_paths._extract_change_path` (:110).
pub(crate) fn extract_change_path(change: &Value) -> Option<String> {
    extract_change_paths(change).into_iter().next()
}

/// `_normalization_paths._normalize_file_change_input` (:116): an object input with a
/// `changes` list gains `file_path`/`file_paths`; any other input returns unchanged.
pub(crate) fn normalize_file_change_input(tool_input: Value) -> Value {
    let Value::Object(mut normalized) = tool_input else {
        return tool_input;
    };
    let paths = match normalized.get("changes") {
        Some(Value::Array(changes)) => {
            let mut paths = Vec::new();
            changes_paths(changes, &mut paths);
            Some(paths)
        }
        _ => None,
    };
    if let Some(paths) = paths {
        set_default_paths(&mut normalized, &paths);
    }
    Value::Object(normalized)
}

/// `_normalization_paths._extract_tool_input_paths` (:139).
pub(crate) fn extract_tool_input_paths(tool_input: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    for path in original_tool_input_paths(tool_input) {
        append_unique_path(&mut paths, path);
    }
    paths
}

/// The supplied path spellings before display normalization trims or deduplicates them.
pub(crate) fn original_tool_input_paths(tool_input: &Value) -> impl Iterator<Item = &str> {
    let listed = PATH_LIST_FIELDS
        .into_iter()
        .filter_map(move |key| tool_input.get(key).and_then(Value::as_array))
        .flatten();
    let direct = PATH_FIELDS
        .into_iter()
        .filter_map(move |key| tool_input.get(key));
    let changes = tool_input
        .get("changes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .flat_map(|change| {
            PATH_FIELDS
                .into_iter()
                .filter_map(move |key| change.get(key))
        });
    listed
        .chain(direct)
        .chain(changes)
        .filter_map(Value::as_str)
}

/// `_normalization_paths._setdefault_tool_input_paths` (:164).
pub(crate) fn setdefault_tool_input_paths(tool_input: &mut Value, paths: &[String]) {
    if let Value::Object(map) = tool_input {
        set_default_paths(map, paths);
    }
}

/// `_normalization_paths._extract_apply_patch_text` (:174).
pub(crate) fn extract_apply_patch_text(tool_input: &Value) -> Option<&str> {
    match tool_input {
        Value::String(text) => Some(text),
        Value::Object(map) => APPLY_PATCH_TEXT_FIELDS
            .into_iter()
            .find_map(|key| map.get(key).and_then(Value::as_str)),
        _ => None,
    }
}

/// `_normalization_paths.extract_apply_patch_write_paths` (:208).
pub(crate) fn extract_apply_patch_write_paths(tool_input: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    let Some(patch_text) = extract_apply_patch_text(tool_input) else {
        return paths;
    };
    let mut current_file_is_authored = false;
    for raw_line in py_splitlines(patch_text) {
        let line = py_strip(raw_line);
        if let Some(found) = APPLY_PATCH_FILE.captures(line) {
            current_file_is_authored = &found["operation"] != "Delete";
            if current_file_is_authored {
                append_unique_path(&mut paths, &found["path"]);
            }
        } else if current_file_is_authored && let Some(found) = APPLY_PATCH_MOVE.captures(line) {
            append_unique_path(&mut paths, &found[1]);
        }
    }
    paths
}

/// `_normalization_paths._normalize_apply_patch_input` (:232).
pub(crate) fn normalize_apply_patch_input(tool_input: &Value) -> Map<String, Value> {
    let mut normalized = tool_input.as_object().cloned().unwrap_or_default();
    let patch_text = extract_apply_patch_text(tool_input);
    if let Some(patch_text) = patch_text {
        normalized
            .entry("patch")
            .or_insert_with(|| Value::String(patch_text.to_owned()));
    }
    if !normalized.contains_key("file_path")
        && let Some(path @ Value::String(_)) = normalized.get("path")
    {
        let path = path.clone();
        normalized.insert("file_path".to_owned(), path);
    }
    if let Some(patch_text) = patch_text.filter(|text| !text.is_empty()) {
        set_default_paths(&mut normalized, &parse_apply_patch_paths(patch_text));
    }
    normalized
}

/// `_normalization_paths._extract_payload_paths` (:253) over the whole payload, in Python's
/// recursive pre-order. Python stops below depth 6 and drops the deeper paths; this walk has
/// no depth cap, and its explicit stack keeps a deep payload off the call stack.
pub(crate) fn extract_payload_paths(value: &Value, paths: &mut Vec<String>) {
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        let map = match value {
            Value::Array(items) => {
                pending.extend(items.iter().rev());
                continue;
            }
            Value::Object(map) => map,
            _ => continue,
        };
        append_payload_fields(map, paths);
        let mut nested: Vec<&Value> = Vec::new();
        if let Some(Value::Array(changes)) = map.get("changes") {
            nested.extend(changes);
        }
        if let Some(content @ Value::Array(_)) = map.get("content") {
            nested.push(content);
        }
        for key in NESTED_PAYLOAD_FIELDS {
            if let Some(child @ (Value::Object(_) | Value::Array(_))) = map.get(key) {
                nested.push(child);
            }
        }
        pending.extend(nested.into_iter().rev());
    }
}

/// The paths one payload object names itself, before its nested payloads are walked.
fn append_payload_fields(map: &Map<String, Value>, paths: &mut Vec<String>) {
    for key in PATH_LIST_FIELDS {
        if let Some(Value::Array(items)) = map.get(key) {
            for item in items {
                append_value(paths, Some(item));
            }
        }
    }
    for key in PATH_FIELDS {
        append_value(paths, map.get(key));
    }
    for key in EMBEDDED_PATCH_TEXT_FIELDS {
        if let Some(Value::String(patch_text)) = map.get(key) {
            for path in parse_apply_patch_paths(patch_text) {
                append_unique_path(paths, &path);
            }
        }
    }
}

/// `_normalization_paths.extract_structured_mutation_paths` (:294).
pub(crate) fn extract_structured_mutation_paths(data: &Map<String, Value>) -> Vec<String> {
    let mut paths = Vec::new();
    for field in STRUCTURED_MUTATION_FIELDS {
        if let Some(value) = data.get(field) {
            extract_payload_paths(value, &mut paths);
        }
    }
    paths
}

/// `_normalization_paths._compact_tool_name` (:313).
pub(crate) fn compact_tool_name(value: Option<&Value>) -> String {
    let Some(Value::String(text)) = value else {
        return String::new();
    };
    let mut buffer = [0; 4];
    casefold(text)
        .chars()
        .filter(|ch| ALNUM.is_match(ch.encode_utf8(&mut buffer)))
        .collect()
}

/// `_normalization_paths._is_structured_file_mutation` (:319).
pub(crate) fn is_structured_file_mutation(
    data: &Map<String, Value>,
    tool_name: Option<&Value>,
) -> bool {
    let tool_name_lower = match tool_name {
        Some(Value::String(text)) => casefold(text),
        _ => String::new(),
    };
    if CANONICAL_WRITE_TOOL_NAMES.contains(&tool_name_lower.as_str())
        || CANONICAL_WRITE_TOOL_NAMES.contains(&compact_tool_name(tool_name).as_str())
    {
        return true;
    }
    match data.get("mcp_tool") {
        Some(Value::String(mcp_tool)) => {
            MCP_FILE_MUTATION_LEAF_TOOLS.contains(&casefold(mcp_tool).as_str())
        }
        _ => false,
    }
}

/// `_normalization_paths._is_structured_non_authoring_mutation` (:334).
pub(crate) fn is_structured_non_authoring_mutation(
    data: &Map<String, Value>,
    tool_name: Option<&Value>,
) -> bool {
    [
        tool_name,
        data.get("_original_tool_name"),
        data.get("mcp_tool"),
    ]
    .into_iter()
    .any(|candidate| {
        STRUCTURED_NON_AUTHORING_TOOL_NAMES.contains(&compact_tool_name(candidate).as_str())
    })
}

/// `_normalization_paths._structured_write_paths` (:343).
pub(crate) fn structured_write_paths(
    data: &Map<String, Value>,
    tool_name: Option<&Value>,
    canonical_paths: &[String],
) -> Vec<String> {
    if is_structured_non_authoring_mutation(data, tool_name) {
        return Vec::new();
    }
    if compact_tool_name(data.get("_original_tool_name")) == "applypatch" {
        return extract_apply_patch_write_paths(data.get("tool_input").unwrap_or(&Value::Null));
    }
    canonical_paths.to_vec()
}

/// Python's `str.casefold`: per-character lowercase, except where full case folding
/// differs from it (generated from CPython 3.14, Unicode 16.0, by comparing
/// `chr(cp).casefold()` with `chr(cp).lower()` over every code point).
fn casefold(text: &str) -> String {
    let mut folded = String::with_capacity(text.len());
    for ch in text.chars() {
        match fold_special(ch) {
            Some(Fold::One(mapped)) => folded.push(mapped),
            Some(Fold::Many(mapped)) => folded.push_str(mapped),
            None => folded.extend(ch.to_lowercase()),
        }
    }
    folded
}

enum Fold {
    One(char),
    Many(&'static str),
}

/// A character of a run that folds to the run starting at `to`.
fn shifted(ch: char, from: u32, to: u32) -> Option<Fold> {
    char::from_u32(u32::from(ch) - from + to).map(Fold::One)
}

fn fold_special(ch: char) -> Option<Fold> {
    let fold = match ch {
        '\u{b5}' => Fold::One('\u{3bc}'),
        '\u{df}' | '\u{1e9e}' => Fold::Many("ss"),
        '\u{149}' => Fold::Many("\u{2bc}n"),
        '\u{17f}' => Fold::One('s'),
        '\u{1f0}' => Fold::Many("j\u{30c}"),
        '\u{345}' | '\u{1fbe}' => Fold::One('\u{3b9}'),
        '\u{390}' => Fold::Many("\u{3b9}\u{308}\u{301}"),
        '\u{3b0}' => Fold::Many("\u{3c5}\u{308}\u{301}"),
        '\u{3c2}' => Fold::One('\u{3c3}'),
        '\u{3d0}' => Fold::One('\u{3b2}'),
        '\u{3d1}' => Fold::One('\u{3b8}'),
        '\u{3d5}' => Fold::One('\u{3c6}'),
        '\u{3d6}' => Fold::One('\u{3c0}'),
        '\u{3f0}' => Fold::One('\u{3ba}'),
        '\u{3f1}' => Fold::One('\u{3c1}'),
        '\u{3f5}' => Fold::One('\u{3b5}'),
        '\u{587}' => Fold::Many("\u{565}\u{582}"),
        // Cherokee folds to its uppercase letters.
        '\u{13a0}'..='\u{13f5}' => Fold::One(ch),
        '\u{13f8}'..='\u{13fd}' => return shifted(ch, 0x13f8, 0x13f0),
        '\u{ab70}'..='\u{abbf}' => return shifted(ch, 0xab70, 0x13a0),
        '\u{1c80}' => Fold::One('\u{432}'),
        '\u{1c81}' => Fold::One('\u{434}'),
        '\u{1c82}' => Fold::One('\u{43e}'),
        '\u{1c83}' => Fold::One('\u{441}'),
        '\u{1c84}' | '\u{1c85}' => Fold::One('\u{442}'),
        '\u{1c86}' => Fold::One('\u{44a}'),
        '\u{1c87}' => Fold::One('\u{463}'),
        '\u{1c88}' => Fold::One('\u{a64b}'),
        '\u{1e96}' => Fold::Many("h\u{331}"),
        '\u{1e97}' => Fold::Many("t\u{308}"),
        '\u{1e98}' => Fold::Many("w\u{30a}"),
        '\u{1e99}' => Fold::Many("y\u{30a}"),
        '\u{1e9a}' => Fold::Many("a\u{2be}"),
        '\u{1e9b}' => Fold::One('\u{1e61}'),
        '\u{1f50}' => Fold::Many("\u{3c5}\u{313}"),
        '\u{1f52}' => Fold::Many("\u{3c5}\u{313}\u{300}"),
        '\u{1f54}' => Fold::Many("\u{3c5}\u{313}\u{301}"),
        '\u{1f56}' => Fold::Many("\u{3c5}\u{313}\u{342}"),
        '\u{1f80}'..='\u{1faf}' => return iota_subscript(ch).map(Fold::Many),
        '\u{1fb2}' => Fold::Many("\u{1f70}\u{3b9}"),
        '\u{1fb3}' | '\u{1fbc}' => Fold::Many("\u{3b1}\u{3b9}"),
        '\u{1fb4}' => Fold::Many("\u{3ac}\u{3b9}"),
        '\u{1fb6}' => Fold::Many("\u{3b1}\u{342}"),
        '\u{1fb7}' => Fold::Many("\u{3b1}\u{342}\u{3b9}"),
        '\u{1fc2}' => Fold::Many("\u{1f74}\u{3b9}"),
        '\u{1fc3}' | '\u{1fcc}' => Fold::Many("\u{3b7}\u{3b9}"),
        '\u{1fc4}' => Fold::Many("\u{3ae}\u{3b9}"),
        '\u{1fc6}' => Fold::Many("\u{3b7}\u{342}"),
        '\u{1fc7}' => Fold::Many("\u{3b7}\u{342}\u{3b9}"),
        '\u{1fd2}' => Fold::Many("\u{3b9}\u{308}\u{300}"),
        '\u{1fd3}' => Fold::Many("\u{3b9}\u{308}\u{301}"),
        '\u{1fd6}' => Fold::Many("\u{3b9}\u{342}"),
        '\u{1fd7}' => Fold::Many("\u{3b9}\u{308}\u{342}"),
        '\u{1fe2}' => Fold::Many("\u{3c5}\u{308}\u{300}"),
        '\u{1fe3}' => Fold::Many("\u{3c5}\u{308}\u{301}"),
        '\u{1fe4}' => Fold::Many("\u{3c1}\u{313}"),
        '\u{1fe6}' => Fold::Many("\u{3c5}\u{342}"),
        '\u{1fe7}' => Fold::Many("\u{3c5}\u{308}\u{342}"),
        '\u{1ff2}' => Fold::Many("\u{1f7c}\u{3b9}"),
        '\u{1ff3}' | '\u{1ffc}' => Fold::Many("\u{3c9}\u{3b9}"),
        '\u{1ff4}' => Fold::Many("\u{3ce}\u{3b9}"),
        '\u{1ff6}' => Fold::Many("\u{3c9}\u{342}"),
        '\u{1ff7}' => Fold::Many("\u{3c9}\u{342}\u{3b9}"),
        '\u{fb00}' => Fold::Many("ff"),
        '\u{fb01}' => Fold::Many("fi"),
        '\u{fb02}' => Fold::Many("fl"),
        '\u{fb03}' => Fold::Many("ffi"),
        '\u{fb04}' => Fold::Many("ffl"),
        '\u{fb05}' | '\u{fb06}' => Fold::Many("st"),
        '\u{fb13}' => Fold::Many("\u{574}\u{576}"),
        '\u{fb14}' => Fold::Many("\u{574}\u{565}"),
        '\u{fb15}' => Fold::Many("\u{574}\u{56b}"),
        '\u{fb16}' => Fold::Many("\u{57e}\u{576}"),
        '\u{fb17}' => Fold::Many("\u{574}\u{56d}"),
        _ => return None,
    };
    Some(fold)
}

/// U+1F80..U+1FAF (Greek with ypogegrammeni or prosgegrammeni): the base letter of the
/// U+1F00, U+1F20 or U+1F60 row, chosen by the low three bits, followed by iota.
fn iota_subscript(ch: char) -> Option<&'static str> {
    const ALPHA: [&str; 8] = [
        "\u{1f00}\u{3b9}",
        "\u{1f01}\u{3b9}",
        "\u{1f02}\u{3b9}",
        "\u{1f03}\u{3b9}",
        "\u{1f04}\u{3b9}",
        "\u{1f05}\u{3b9}",
        "\u{1f06}\u{3b9}",
        "\u{1f07}\u{3b9}",
    ];
    const ETA: [&str; 8] = [
        "\u{1f20}\u{3b9}",
        "\u{1f21}\u{3b9}",
        "\u{1f22}\u{3b9}",
        "\u{1f23}\u{3b9}",
        "\u{1f24}\u{3b9}",
        "\u{1f25}\u{3b9}",
        "\u{1f26}\u{3b9}",
        "\u{1f27}\u{3b9}",
    ];
    const OMEGA: [&str; 8] = [
        "\u{1f60}\u{3b9}",
        "\u{1f61}\u{3b9}",
        "\u{1f62}\u{3b9}",
        "\u{1f63}\u{3b9}",
        "\u{1f64}\u{3b9}",
        "\u{1f65}\u{3b9}",
        "\u{1f66}\u{3b9}",
        "\u{1f67}\u{3b9}",
    ];
    let code = u32::from(ch);
    let row = match code {
        0x1f80..=0x1f8f => &ALPHA,
        0x1f90..=0x1f9f => &ETA,
        0x1fa0..=0x1faf => &OMEGA,
        _ => return None,
    };
    row.get(usize::try_from(code & 0x7).ok()?).copied()
}
