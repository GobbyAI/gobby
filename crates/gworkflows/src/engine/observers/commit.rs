//! Commit detection (workflows/observer_commits.py): `detect_commit_link` (:82-96) then
//! `detect_bash_commit` (:145-186), the two after-tool observers observer_dispatch.py:158-159
//! runs in that order.
//!
//! Authored merges require positive output from a lone git command and proof from the admitted
//! checkout that the observed HEAD has a second parent.

use std::collections::HashSet;
use std::path::Path;

use gobby_core::tool_outcomes::hook_event_tool_outcome;
use serde_json::{Map, Value};

use super::ObserverResult;
use super::values::Scratch;
use crate::engine::git_lone_command::{GitOperation, lone_git_command};
use crate::event::{HookEvent, HookEventType};
use crate::normalize::git_commit::has_git_commit_invocation;
use crate::normalize::segments::truthy;

const AUTHORED_MERGES: &str = "_authored_merge_commits";
const AUTHORED_MERGES_LIMIT: usize = 50;

pub(super) fn observe(
    event: &HookEvent,
    variables: &Map<String, Value>,
    read_merge_head: impl FnOnce(&Path) -> Option<String>,
) -> ObserverResult {
    if event.event_type != HookEventType::AfterTool {
        return ObserverResult::Unchanged;
    }
    let mut scratch = Scratch::new(variables);
    // A raised `detect_commit_link` is its own dispatcher failure and the shell observer still
    // runs (observer_dispatch.py:71-89). One kind carries one status, so the shell observer's
    // writes win and the failure stands only when nothing was written.
    let link_failed = match commit_link_succeeded(event) {
        Ok(true) => {
            mark_committed(&mut scratch);
            false
        }
        Ok(false) => false,
        Err(LinkInputError) => true,
    };
    detect_bash_commit(event, &mut scratch, read_merge_head);
    match scratch.finish() {
        ObserverResult::Unchanged if link_failed => ObserverResult::Failed,
        result => result,
    }
}

fn mark_committed(scratch: &mut Scratch<'_>) {
    scratch.set("task_has_commits", true);
    scratch.set("_found_work_fix_commit_turn", true);
}

/// Python's `AttributeError` from `.get` on a truthy non-dict `tool_input` or `arguments`
/// (observer_commits.py:67-68).
pub(in crate::engine) struct LinkInputError;

/// `x.get(key, {}) or {}` read as a mapping; a truthy non-mapping raises in Python.
fn mapping_or_empty<'a>(
    value: Option<&'a Value>,
    empty: &'a Map<String, Value>,
) -> Result<&'a Map<String, Value>, LinkInputError> {
    match value {
        Some(Value::Object(map)) => Ok(map),
        Some(value) if truthy(value) => Err(LinkInputError),
        _ => Ok(empty),
    }
}

/// `commit_link_succeeded` (observer_commits.py:49-79).
pub(in crate::engine) fn commit_link_succeeded(event: &HookEvent) -> Result<bool, LinkInputError> {
    let data = &event.data;
    if data.is_empty() || data.get("mcp_server").and_then(Value::as_str) != Some("gobby-tasks") {
        return Ok(false);
    }
    let inner_tool = data.get("mcp_tool").and_then(Value::as_str);
    let close_task = inner_tool == Some("close_task");
    if !close_task && !matches!(inner_tool, Some("link_commit" | "auto_link_commits")) {
        return Ok(false);
    }
    if close_task {
        let empty = Map::new();
        let tool_input = mapping_or_empty(data.get("tool_input"), &empty)?;
        let arguments = mapping_or_empty(tool_input.get("arguments"), &empty)?;
        if !arguments.get("commit_sha").is_some_and(truthy) {
            return Ok(false);
        }
    }
    let tool_output = data.get("tool_output").filter(|output| truthy(output));
    if let Some(output) = tool_output.and_then(Value::as_object)
        && envelope_failed(output)
    {
        return Ok(false);
    }
    Ok(!close_task || tool_output.is_some_and(successful_close_result))
}

/// `tool_output.get("error") or tool_output.get("status") == "error"`, or a result mapping whose
/// `error` is truthy.
pub(super) fn envelope_failed(output: &Map<String, Value>) -> bool {
    output.get("error").is_some_and(truthy)
        || output.get("status").and_then(Value::as_str) == Some("error")
        || output
            .get("result")
            .and_then(Value::as_object)
            .is_some_and(|result| result.get("error").is_some_and(truthy))
}

/// `_successful_close_result(tool_output) is not None` (observer_utils.py:15-28).
pub(super) fn successful_close_result(output: &Value) -> bool {
    let Some(output) = output.as_object() else {
        return false;
    };
    if envelope_failed(output) {
        return false;
    }
    matches!(output.get("closed"), Some(Value::Bool(true)))
        || output
            .get("result")
            .and_then(Value::as_object)
            .is_some_and(|result| matches!(result.get("closed"), Some(Value::Bool(true))))
}

/// `_extract_shell_command` (observer_utils.py:64-73).
pub(in crate::engine) fn shell_command(data: &Map<String, Value>) -> &str {
    fn either(map: &Map<String, Value>) -> Option<&Value> {
        map.get("command")
            .filter(|command| truthy(command))
            .or_else(|| map.get("cmd"))
    }
    if let Some(tool_input) = data
        .get("tool_input")
        .filter(|input| truthy(input))
        .and_then(Value::as_object)
        && let Some(command) = either(tool_input).and_then(Value::as_str)
    {
        return command;
    }
    either(data).and_then(Value::as_str).unwrap_or("")
}

/// `_extract_shell_output_text` (observer_utils.py:47-61).
fn shell_output_text(output: Option<&Value>) -> &str {
    match output {
        Some(Value::String(text)) => text,
        Some(Value::Object(map)) => ["output", "stdout", "content"]
            .iter()
            .find_map(|key| map.get(*key).and_then(Value::as_str))
            .unwrap_or(""),
        _ => "",
    }
}

/// `_GIT_COMMIT_RE.search(output)` (observer_commits.py:28): some line is
/// `[<label> <7+ lowercase hex>]...`, the label non-empty and free of `]` and newlines.
fn has_commit_line(output: &str) -> bool {
    output.split('\n').any(|line| {
        let Some(rest) = line.strip_prefix('[') else {
            return false;
        };
        let Some(close) = rest.find(']') else {
            return false;
        };
        let Some((label, hash)) = rest[..close].rsplit_once(' ') else {
            return false;
        };
        !label.is_empty()
            && hash.len() >= 7
            && hash
                .bytes()
                .all(|byte| matches!(byte, b'a'..=b'f' | b'0'..=b'9'))
    })
}

/// `_looks_like_commit_success` (observer_commits.py:40-46).
fn looks_like_commit_success(output: &str) -> bool {
    !output.is_empty()
        && !output.contains("nothing to commit")
        && !output.contains("nothing added to commit")
}

/// `detect_bash_commit` (observer_commits.py:145-186).
fn detect_bash_commit(
    event: &HookEvent,
    scratch: &mut Scratch<'_>,
    read_merge_head: impl FnOnce(&Path) -> Option<String>,
) {
    let data = &event.data;
    if data.is_empty() {
        return;
    }
    let command = shell_command(data);
    // `_shell_tool_succeeded` (observer_utils.py:76-95).
    let outcome = hook_event_tool_outcome(
        &Value::Object(data.clone()),
        &Value::Object(event.metadata.clone()),
    )
    .succeeded();
    if outcome == Some(false) {
        return;
    }
    let output = shell_output_text(data.get("tool_output"));
    if output.is_empty() {
        return;
    }
    let commit_line = has_commit_line(output);
    let committed = has_git_commit_invocation(command)
        && (commit_line || (outcome == Some(true) && looks_like_commit_success(output)));
    if committed {
        mark_committed(scratch);
    }

    let Some(cwd) = event.cwd.as_deref().filter(|cwd| !cwd.is_empty()) else {
        return;
    };
    let Some(call) = lone_git_command(command) else {
        return;
    };
    let merge_line = output
        .lines()
        .any(|line| line.starts_with("Merge made by "));
    let may_have_authored_merge = match call.operation {
        GitOperation::Merge(_) => merge_line,
        GitOperation::MergeContinue => merge_line || commit_line,
        GitOperation::Commit => committed,
        GitOperation::MergeAbort | GitOperation::Add(_) => false,
    };
    if !may_have_authored_merge {
        return;
    }
    // `Path(cwd) / (target or ".")` (observer_commits.py:125, :142): pathlib drops the `.`, so a
    // command without `-C` reads the event's cwd as spelled.
    let repo = match call.target {
        Some(target) => Path::new(cwd).join(target),
        None => Path::new(cwd).to_path_buf(),
    };
    if let Some(head) = read_merge_head(&repo) {
        record_authored_merge(scratch, &head);
    }
}

fn record_authored_merge(scratch: &mut Scratch<'_>, head: &str) {
    let mut seen = HashSet::new();
    let history: Vec<&str> = scratch
        .get(AUTHORED_MERGES)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .chain(std::iter::once(head))
        .filter(|sha| seen.insert(*sha))
        .collect();
    let start = history.len().saturating_sub(AUTHORED_MERGES_LIMIT);
    let bounded = history[start..]
        .iter()
        .map(|sha| Value::from(*sha))
        .collect();
    scratch.set(AUTHORED_MERGES, Value::Array(bounded));
}
