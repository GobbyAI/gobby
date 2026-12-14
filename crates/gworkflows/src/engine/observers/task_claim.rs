//! Task-claim tracking after a successful task tool call (workflows/observers.py:119-289).
//!
//! The dispatch runs it on AfterTool only (observer_dispatch.py:138-148); it has no event gate
//! of its own. Like the other observers it returns a write-set: every key Python assigns.
//! Once a claim, create or update resolves its task, the outcome is `ClaimObserved` with that
//! id, which Python carries in `event.metadata` (:254-256) to the persistence fence; it is
//! also the outcome, with nothing assigned, when the by-id re-read raised after the id was
//! observed. A close observes no claim id. Each claim change, and an update to another status
//! while a claim is held, refreshes the claimed tasks' extra skills (:170, :234, :269, :277).
//!
//! Not ported: `_record_unresolved_close_ref` (:82-99), a process-global counter that only
//! throttles a debug log. Python logs here; the native observers log nothing.

use std::collections::{BTreeSet, HashMap};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use serde_json::{Map, Value};
use uuid::Uuid;

use super::claimed_tasks::{ARMED_AT, arm_time, isoformat_utc};
use super::commit::{envelope_failed, successful_close_result};
use super::extra_skills::refresh;
use super::reads::ReadDeadline;
use super::task_bindings::py_str;
use super::{ObserverRead, ObserverReads, ObserverResult};
use crate::event::HookEvent;
use crate::normalize::pyre::py_str_isdigit;
use crate::normalize::segments::truthy;

const CLAIMED: &str = "claimed_tasks";
const TASK_CLAIMED: &str = "task_claimed";
const ACTIVE: &str = "active_task_id";
const EDITED_FILES: &str = "task_edited_files";
const EDITED_CHECKOUTS: &str = "task_edited_file_checkouts";
/// The per-task ledgers `remove_claimed_task` copies and drops the task from
/// (task_claim_state.py:291-296).
const TIMED_LEDGERS: [&str; 2] = ["task_edited_file_times", "task_live_edit_starts"];

/// A Python raise inside the tracking: an observer failure (observers.py:167).
struct Raised;

enum CloseError {
    Failed(Map<String, Value>),
    Deadline,
}

enum CheckoutReadError {
    Unavailable,
    Deadline,
}

pub(super) async fn observe(
    reads: &dyn ObserverReads,
    event: &HookEvent,
    variables: &Map<String, Value>,
    session_id: Uuid,
) -> ObserverResult {
    let data = &event.data;
    if data.is_empty() || data.get("mcp_server").and_then(Value::as_str) != Some("gobby-tasks") {
        return ObserverResult::Unchanged;
    }
    let empty = Value::Object(Map::new());
    let tool_input = data
        .get("tool_input")
        .filter(|v| truthy(v))
        .unwrap_or(&empty);
    let tool_output = data
        .get("tool_output")
        .filter(|v| truthy(v))
        .unwrap_or(&empty);
    let project_id = event.project_id.as_deref();
    let tool = data.get("mcp_tool").and_then(Value::as_str);
    if tool == Some("close_task") {
        return match close(reads, event, variables, tool_input, tool_output, project_id).await {
            Ok(delta) if delta.is_empty() => ObserverResult::Unchanged,
            Ok(delta) => ObserverResult::Changed(delta),
            Err(CloseError::Failed(written)) if written.is_empty() => ObserverResult::Failed,
            Err(CloseError::Failed(written)) => ObserverResult::FailedAfter(written),
            Err(CloseError::Deadline) => ObserverResult::Deadline,
        };
    }
    let Some(tool @ ("create_task" | "claim_task" | "update_task")) = tool else {
        return ObserverResult::Unchanged;
    };
    // :189-194.
    if let Some(output) = tool_output.as_object()
        && envelope_failed(output)
    {
        return ObserverResult::Unchanged;
    }
    // `tool_input.get("arguments", {}) or {}` (:196); `.get` on a truthy non-mapping raises.
    let Ok(arguments) = arguments_of(tool_input) else {
        return ObserverResult::Failed;
    };
    // Each branch's first `arguments.get` (:200, :223, :230) raises on a truthy non-mapping.
    let first_key = match tool {
        "claim_task" => "task_id",
        "create_task" => "claim",
        _ => "status",
    };
    let Ok(first) = get(arguments, first_key) else {
        return ObserverResult::Failed;
    };
    let task_id = match tool {
        // :199-220: a ref the store cannot resolve or a store raise is logged and skipped.
        "claim_task" => resolve_ref(reads, project_id, first).await,
        // :221-227.
        "create_task" => {
            if !first.is_some_and(truthy) {
                return ObserverResult::Unchanged;
            }
            Ok(tool_output
                .get("result")
                .and_then(Value::as_object)
                .and_then(|result| result.get("id"))
                .filter(|id| truthy(id))
                .map(py_str))
        }
        // :228-248. Any other status only refreshes the held claims, whose criteria, labels or
        // skills the update may have edited.
        _ => {
            if first.and_then(Value::as_str) != Some("in_progress") {
                let held = variables.get(CLAIMED).filter(|held| truthy(held));
                return match held {
                    Some(_) => match refresh(reads, variables, held).await {
                        Ok(delta) => ObserverResult::Changed(delta),
                        Err(ReadDeadline) => ObserverResult::Deadline,
                    },
                    None => ObserverResult::Unchanged,
                };
            }
            resolve_ref(reads, project_id, arguments.get("task_id")).await
        }
    };
    let Ok(task_id) = task_id else {
        return ObserverResult::Deadline;
    };
    // :250-252.
    let Some(task_id) = task_id.filter(|id| !id.is_empty()) else {
        return ObserverResult::Unchanged;
    };
    // :263-266: `get_task(task_id, project_id=project_id)`. A task gone or outside the project
    // (TaskNotFoundError, ValueError, KeyError; storage/tasks/_read.py:38-48) reads as None. A
    // store raise propagates after :256 observed the id and before anything was written, so the
    // id still reaches the fence with nothing assigned.
    let task = match reads.task_by_ref(project_id, &task_id).await {
        ObserverRead::Available(task) => Some(task),
        ObserverRead::Missing => None,
        ObserverRead::Deadline => return ObserverResult::Deadline,
        ObserverRead::Unavailable => {
            return ObserverResult::ClaimObserved {
                delta: Map::new(),
                task_id,
            };
        }
    };
    let owner = session_id.to_string();
    let Some(task) =
        task.filter(|task| task.claimed_by_session_id.as_deref() == Some(owner.as_str()))
    else {
        // :267-271: a lost claim result releases the claim.
        let mut delta = release_claimed_task(variables, &task_id);
        let Ok(refreshed) = refresh(reads, variables, delta.get(CLAIMED)).await else {
            return ObserverResult::Deadline;
        };
        delta.extend(refreshed);
        return ObserverResult::ClaimObserved { delta, task_id };
    };
    // :273-277.
    let mut delta = arm_found_work_gate(event, variables);
    let task_ref = match task.seq_num {
        Some(seq_num) if seq_num != 0 => format!("#{seq_num}"),
        _ => task_id.clone(),
    };
    delta.extend(add_claimed_task(variables, &task_id, task_ref));
    let Ok(refreshed) = refresh(reads, variables, delta.get(CLAIMED)).await else {
        return ObserverResult::Deadline;
    };
    delta.extend(refreshed);
    // :282-289: a raised link is logged and the claim stands. The ValueError re-raise is for
    // an invalid action, and "worked_on" is valid.
    if tool == "claim_task"
        && reads.link_task(session_id, &task_id, "worked_on").await == ObserverRead::Deadline
    {
        return ObserverResult::Deadline;
    }
    ObserverResult::ClaimObserved { delta, task_id }
}

/// The close arm (observers.py:140-184). A raise returns what was already written in place,
/// which the dispatch keeps (observer_dispatch.py:71-89): the arm (:145) when it raises at :148
/// or :168.
async fn close(
    reads: &dyn ObserverReads,
    event: &HookEvent,
    variables: &Map<String, Value>,
    tool_input: &Value,
    tool_output: &Value,
    project_id: Option<&str>,
) -> Result<Map<String, Value>, CloseError> {
    let arguments = arguments_of(tool_input).map_err(|Raised| CloseError::Failed(Map::new()))?;
    if !successful_close_result(tool_output) {
        return Ok(Map::new());
    }
    let mut delta = arm_found_work_gate(event, variables);
    // `arguments.get("task_id")` (:148) raises on a truthy non-mapping, after the arm.
    let Ok(raw_close_id) = get(arguments, "task_id") else {
        return Err(CloseError::Failed(delta));
    };
    let raw_close_id = raw_close_id.filter(|id| truthy(id));
    let Some(raw_close_id) = raw_close_id else {
        return Ok(delta);
    };
    let closed_task_id = match claimed_task_id_for_ref(variables, raw_close_id) {
        Some(task_id) => Some(task_id),
        // :151-163: a ref not found and a store raise are both logged and skipped.
        None => resolve_ref(reads, project_id, Some(raw_close_id))
            .await
            .map_err(|ReadDeadline| CloseError::Deadline)?,
    };
    if let Some(task_id) = closed_task_id {
        // `remove_claimed_task` raises (:168) before `variables.update` (:169).
        let merge = match remove_claimed_task(reads, variables, &task_id).await {
            Ok(merge) => merge,
            Err(CheckoutReadError::Unavailable) => return Err(CloseError::Failed(delta)),
            Err(CheckoutReadError::Deadline) => return Err(CloseError::Deadline),
        };
        delta.extend(merge);
        // :170.
        let refreshed = refresh(reads, variables, delta.get(CLAIMED))
            .await
            .map_err(|ReadDeadline| CloseError::Deadline)?;
        delta.extend(refreshed);
    }
    Ok(delta)
}

/// `tool_input.get("arguments", {}) or {}`: a truthy non-mapping input raises.
fn arguments_of(tool_input: &Value) -> Result<&Value, Raised> {
    static NULL: Value = Value::Null;
    match tool_input {
        Value::Object(input) => Ok(input.get("arguments").unwrap_or(&NULL)),
        _ if truthy(tool_input) => Err(Raised),
        _ => Ok(&NULL),
    }
}

/// `value.get(key)` where a falsy value reads as `{}`: `.get` on a truthy non-mapping raises.
fn get<'v>(value: &'v Value, key: &str) -> Result<Option<&'v Value>, Raised> {
    match value {
        Value::Object(map) => Ok(map.get(key)),
        _ if truthy(value) => Err(Raised),
        _ => Ok(None),
    }
}

/// `task_manager.get_task(raw_ref, project_id=project_id).id` for a truthy ref; `None` for a
/// ref the store cannot resolve or a store raise, which Python logs (:201-220, :236-248).
async fn resolve_ref(
    reads: &dyn ObserverReads,
    project_id: Option<&str>,
    raw_ref: Option<&Value>,
) -> Result<Option<String>, ReadDeadline> {
    let Some(raw_ref) = raw_ref.filter(|raw| truthy(raw)) else {
        return Ok(None);
    };
    let raw_ref = py_str(raw_ref);
    match reads.task_by_ref(project_id, &raw_ref).await {
        ObserverRead::Available(task) => Ok(Some(task.id)),
        ObserverRead::Missing | ObserverRead::Unavailable => Ok(None),
        ObserverRead::Deadline => Err(ReadDeadline),
    }
}

/// `arm_found_work_gate(variables, occurred_at=event.timestamp)` (found_work_gate.py:71-81):
/// the event time, unless a valid arm is held.
fn arm_found_work_gate(event: &HookEvent, variables: &Map<String, Value>) -> Map<String, Value> {
    let mut delta = Map::new();
    if variables.get(ARMED_AT).and_then(arm_time).is_none() {
        delta.insert(
            ARMED_AT.into(),
            Value::String(isoformat_utc(event.timestamp)),
        );
    }
    delta
}

/// Resolve a direct ledger key or a claimed alias (task_claim_state.py:320-339).
pub(in crate::engine) fn target_task_id_for_ref(
    variables: &Map<String, Value>,
    task_ref: &Value,
) -> Option<String> {
    if task_ref.is_null() {
        return None;
    }
    let raw_ref = py_str(task_ref);
    if raw_ref.is_empty() {
        return None;
    }
    if variables
        .get(EDITED_FILES)
        .and_then(Value::as_object)
        .and_then(|files| files.get(&raw_ref))
        .is_some_and(Value::is_array)
    {
        return Some(raw_ref);
    }
    claimed_task_id_for_ref(variables, task_ref)
}

/// `_claimed_task_id_for_ref` (observers.py:100-116).
fn claimed_task_id_for_ref(variables: &Map<String, Value>, task_ref: &Value) -> Option<String> {
    let raw_ref = py_str(task_ref);
    let digit_alias = py_str_isdigit(&raw_ref).then(|| format!("#{raw_ref}"));
    // `variables.get("claimed_tasks") or {}`; a non-mapping holds none.
    let claimed = variables.get(CLAIMED).and_then(Value::as_object)?;
    if claimed.contains_key(&raw_ref) {
        return Some(raw_ref);
    }
    claimed.iter().find_map(|(task_id, display_ref)| {
        let display_ref = py_str(display_ref);
        (display_ref == raw_ref || digit_alias.as_deref() == Some(&*display_ref))
            .then(|| task_id.clone())
    })
}

/// `_claimed_tasks` (task_claim_state.py:158-162): a non-mapping holds none.
fn claimed_tasks(variables: &Map<String, Value>) -> Map<String, Value> {
    match variables.get(CLAIMED) {
        Some(Value::Object(claimed)) => claimed
            .iter()
            .map(|(task_id, task_ref)| (task_id.clone(), Value::String(py_str(task_ref))))
            .collect(),
        _ => Map::new(),
    }
}

/// `add_claimed_task` (task_claim_state.py:203-207).
fn add_claimed_task(
    variables: &Map<String, Value>,
    task_id: &str,
    task_ref: String,
) -> Map<String, Value> {
    let mut claimed = claimed_tasks(variables);
    claimed.insert(task_id.into(), Value::String(task_ref));
    let mut merge = Map::new();
    merge.insert(TASK_CLAIMED.into(), Value::Bool(true));
    merge.insert(CLAIMED.into(), Value::Object(claimed));
    merge.insert(ACTIVE.into(), Value::String(task_id.into()));
    merge
}

/// `release_claimed_task` (task_claim_state.py:252-276): the active task stays only while it
/// is still claimed.
fn release_claimed_task(variables: &Map<String, Value>, task_id: &str) -> Map<String, Value> {
    let mut claimed = claimed_tasks(variables);
    claimed.shift_remove(task_id);
    let active = match variables.get(ACTIVE) {
        Some(Value::String(active)) if claimed.contains_key(active) => {
            Value::String(active.clone())
        }
        _ => Value::Null,
    };
    let mut merge = Map::new();
    merge.insert(TASK_CLAIMED.into(), Value::Bool(!claimed.is_empty()));
    let none_left = claimed.is_empty();
    merge.insert(CLAIMED.into(), Value::Object(claimed));
    merge.insert(ACTIVE.into(), active);
    if none_left {
        merge.insert("task_has_commits".into(), Value::Bool(false));
    }
    merge
}

/// `remove_claimed_task` (task_claim_state.py:279-296): the release, plus the task dropped
/// from each edit ledger. `task_edited_files` is always written; the other three only when
/// held.
async fn remove_claimed_task(
    reads: &dyn ObserverReads,
    variables: &Map<String, Value>,
    task_id: &str,
) -> Result<Map<String, Value>, CheckoutReadError> {
    let mut task_files = task_edited_files(variables);
    task_files.shift_remove(task_id);
    let mut task_checkouts = task_edited_file_checkouts(reads, variables).await?;
    task_checkouts.shift_remove(task_id);
    let mut merge = release_claimed_task(variables, task_id);
    merge.insert(EDITED_FILES.into(), Value::Object(task_files));
    if variables.contains_key(EDITED_CHECKOUTS) {
        merge.insert(EDITED_CHECKOUTS.into(), Value::Object(task_checkouts));
    }
    for key in TIMED_LEDGERS {
        if let Some(held) = variables.get(key) {
            let mut times = held.as_object().cloned().unwrap_or_default();
            times.shift_remove(task_id);
            merge.insert(key.into(), Value::Object(times));
        }
    }
    Ok(merge)
}

/// `_task_edited_files` (task_claim_state.py:165-173): each listed task's truthy entries as
/// sorted unique text.
pub(in crate::engine) fn task_edited_files(variables: &Map<String, Value>) -> Map<String, Value> {
    let Some(Value::Object(raw)) = variables.get(EDITED_FILES) else {
        return Map::new();
    };
    raw.iter()
        .filter_map(|(task_id, files)| {
            let files = files.as_array()?;
            let mut files: Vec<String> = files
                .iter()
                .filter(|file| truthy(file))
                .map(py_str)
                .collect();
            files.sort_unstable();
            files.dedup();
            Some((task_id.clone(), Value::from(files)))
        })
        .collect()
}

/// `_task_edited_file_checkouts` (task_claim_state.py:176-200). Every root of every task is
/// resolved in order before its file list is checked, the closed task's included; a raised
/// resolution propagates.
async fn task_edited_file_checkouts(
    reads: &dyn ObserverReads,
    variables: &Map<String, Value>,
) -> Result<Map<String, Value>, CheckoutReadError> {
    let mut result = Map::new();
    let Some(Value::Object(raw)) = variables.get(EDITED_CHECKOUTS) else {
        return Ok(result);
    };
    for (task_id, raw_checkouts) in raw {
        let Value::Object(raw_checkouts) = raw_checkouts else {
            continue;
        };
        let mut checkouts = Map::new();
        for (raw_root, raw_files) in raw_checkouts {
            // `normalize_task_checkout_root` (:148-155).
            let root = match reads.checkout_root(raw_root).await {
                ObserverRead::Available(root) => root,
                ObserverRead::Missing => continue,
                ObserverRead::Unavailable => return Err(CheckoutReadError::Unavailable),
                ObserverRead::Deadline => return Err(CheckoutReadError::Deadline),
            };
            let Value::Array(raw_files) = raw_files else {
                continue;
            };
            let mut files: Vec<String> = raw_files
                .iter()
                .filter_map(normalize_task_edited_path)
                .collect();
            files.sort_unstable();
            files.dedup();
            checkouts.insert(root, Value::from(files));
        }
        result.insert(task_id.clone(), Value::Object(checkouts));
    }
    Ok(result)
}

/// `normalize_task_edited_path` (task_claim_state.py:138-145): a non-empty string, its
/// backslashes as slashes, `posixpath.normpath`ed, and neither absolute nor leaving the root.
pub(in crate::engine) fn normalize_task_edited_path(value: &Value) -> Option<String> {
    let value = value.as_str().filter(|value| !value.is_empty())?;
    let path = posix_normpath(&value.replace('\\', "/"));
    if path == ".." || path.starts_with("../") || path.starts_with('/') {
        return None;
    }
    Some(path)
}

/// A `task_live_edit_starts` value that Python's release raises on
/// (task_claim_state.py:480-494), which leaves the owner's row as stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::engine) struct MalformedLiveStarts;

/// The keys `release_session_dirty_files` mutates (session_edit_ledger.py:227).
pub(in crate::engine) const RELEASE_KEYS: [&str; 3] = [DIRTY_FILES, DIRTY_CHECKOUTS, LIVE_STARTS];
const DIRTY_FILES: &str = "session_dirty_files";
const DIRTY_CHECKOUTS: &str = "session_dirty_file_checkouts";
const LIVE_STARTS: &str = "task_live_edit_starts";

/// The mutator of `release_session_dirty_files` (session_edit_ledger.py:163-221) over the
/// stored `session_dirty_files`, `session_dirty_file_checkouts` and `task_live_edit_starts`.
/// `root` is already normalized. The answer is the released paths and whether to write; a
/// live-starts value Python raises on is `MalformedLiveStarts`, and nothing is written.
pub(in crate::engine) fn release_session_dirty_files(
    variables: &mut Map<String, Value>,
    requested: &BTreeSet<String>,
    root: Option<&str>,
) -> Result<(Vec<String>, bool), MalformedLiveStarts> {
    let requested: BTreeSet<String> = requested
        .iter()
        .filter_map(|path| normalize_task_edited_path(&Value::from(path.as_str())))
        .collect();
    let mut checkouts = session_dirty_file_checkouts(variables);
    let mut checkouts_changed = false;
    if let Some(root) = root
        && let Some(index) = checkouts.iter().position(|(checkout, _)| checkout == root)
    {
        let paths = &mut checkouts[index].1;
        let before = paths.len();
        paths.retain(|path| !requested.contains(path));
        checkouts_changed = paths.len() != before;
        if paths.is_empty() {
            checkouts.remove(index);
        }
    }
    let elsewhere: BTreeSet<&str> = checkouts
        .iter()
        .flat_map(|(_, paths)| paths.iter().map(String::as_str))
        .collect();
    let mut released: Vec<String> = Vec::new();
    let mut remaining: Vec<String> = Vec::new();
    if let Some(Value::Array(values)) = variables.get(DIRTY_FILES) {
        for path in values.iter().filter_map(normalize_task_edited_path) {
            let bucket = if requested.contains(&path) && !elsewhere.contains(path.as_str()) {
                &mut released
            } else {
                &mut remaining
            };
            if !bucket.contains(&path) {
                bucket.push(path);
            }
        }
    }
    if released.is_empty() && !checkouts_changed {
        return Ok((released, false));
    }
    // :216: clean dirt ends each task's live interval.
    let clean: Vec<String> = match root {
        Some(_) => requested.into_iter().collect(),
        None => released.clone(),
    };
    release_task_live_edit_starts(variables, &clean, root)?;
    let checkouts: Map<String, Value> = checkouts
        .into_iter()
        .map(|(checkout, paths)| (checkout, Value::from(paths)))
        .collect();
    variables.insert(DIRTY_FILES.to_owned(), Value::from(remaining));
    variables.insert(DIRTY_CHECKOUTS.to_owned(), Value::Object(checkouts));
    Ok((released, true))
}

/// `_session_dirty_file_checkouts` (session_edit_ledger.py:17-26): each listed root's truthy
/// paths as Python text, first occurrence kept.
fn session_dirty_file_checkouts(variables: &Map<String, Value>) -> Vec<(String, Vec<String>)> {
    let Some(Value::Object(raw)) = variables.get(DIRTY_CHECKOUTS) else {
        return Vec::new();
    };
    raw.iter()
        .filter_map(|(root, paths)| {
            let mut kept: Vec<String> = Vec::new();
            for path in paths.as_array()?.iter().filter(|path| truthy(path)) {
                let path = py_str(path);
                if !kept.contains(&path) {
                    kept.push(path);
                }
            }
            Some((root.clone(), kept))
        })
        .collect()
}

/// The loop of session_edit_ledger.py:218-219 over `release_task_live_edit_starts`
/// (task_claim_state.py:480-494): `paths` end under `root`, or under every checkout without
/// one, and emptied checkouts and tasks are dropped. Each value Python's `list()`, `.get`,
/// indexing or `.pop` raises on is `MalformedLiveStarts`; a list or string entry is only
/// read where Python indexes it, and any such index raises or is treated as raising.
fn release_task_live_edit_starts(
    variables: &mut Map<String, Value>,
    paths: &[String],
    root: Option<&str>,
) -> Result<(), MalformedLiveStarts> {
    let starts = match variables.get_mut(LIVE_STARTS) {
        None => return Ok(()),
        Some(Value::Object(starts)) => starts,
        Some(Value::Array(items)) if items.is_empty() => return Ok(()),
        Some(Value::String(text)) if text.is_empty() => return Ok(()),
        Some(_) => return Err(MalformedLiveStarts),
    };
    let reached = |checkout: Option<&str>| root.is_none_or(|root| checkout == Some(root));
    let task_ids: Vec<String> = starts.keys().cloned().collect();
    for task_id in task_ids {
        let Some(entry) = starts.get_mut(&task_id) else {
            continue;
        };
        let emptied = match entry {
            Value::Object(checkouts) => {
                let names: Vec<String> = checkouts.keys().cloned().collect();
                for name in names.into_iter().filter(|name| reached(Some(name))) {
                    let Some(Value::Object(starts_by_path)) = checkouts.get_mut(&name) else {
                        return Err(MalformedLiveStarts);
                    };
                    for path in paths {
                        starts_by_path.remove(path);
                    }
                    if starts_by_path.is_empty() {
                        checkouts.remove(&name);
                    }
                }
                checkouts.is_empty()
            }
            Value::Array(items) => {
                if items.iter().any(|item| reached(item.as_str())) {
                    return Err(MalformedLiveStarts);
                }
                items.is_empty()
            }
            Value::String(text) => {
                let mut buffer = [0; 4];
                if text
                    .chars()
                    .any(|ch| reached(Some(ch.encode_utf8(&mut buffer))))
                {
                    return Err(MalformedLiveStarts);
                }
                text.is_empty()
            }
            _ => return Err(MalformedLiveStarts),
        };
        if emptied {
            starts.remove(&task_id);
        }
    }
    Ok(())
}

/// `normalize_task_checkout_root` (task_claim_state.py:148-155): the caller's own `~`
/// expanded, absolute only, then `resolve(strict=False)`, which resolves each link before a
/// following `..`. Another user's `~name` and an unknown home are refused, as the landed ports
/// refuse them. It reads the filesystem, so call it off the async thread.
pub(in crate::engine) fn normalize_task_checkout_root(value: &str) -> Option<String> {
    if value.trim().is_empty() {
        return None;
    }
    let expanded = match value.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            std::env::home_dir()?.join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(value),
    };
    if !expanded.is_absolute() {
        return None;
    }
    resolve_non_strict(&expanded)
        .into_os_string()
        .into_string()
        .ok()
}

/// One entry of `resolve_non_strict`'s stack: a name still to join, or the end of a link's
/// target, which records what the link resolved to.
enum Pending {
    Name(OsString),
    LinkDone(PathBuf),
}

/// `os.path.realpath(path, strict=False)` (posixpath.py `realpath`, Python 3.13) of an absolute
/// path: components left to right, `..` leaving the resolved parent, each link replaced by its
/// target before the next component, and a missing or unreadable component kept as named.
/// Links resolved once are remembered in `seen`; a link met again while its own target is
/// still being resolved is a loop and is kept as named, as Python keeps it.
fn resolve_non_strict(path: &Path) -> PathBuf {
    let mut resolved = PathBuf::from("/");
    let mut pending: Vec<Pending> = Vec::new();
    push_components(&mut pending, path);
    let mut seen: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    while let Some(part) = pending.pop() {
        let name = match part {
            Pending::LinkDone(link) => {
                seen.insert(link, Some(resolved.clone()));
                continue;
            }
            Pending::Name(name) => name,
        };
        if name == ".." {
            resolved.pop();
            continue;
        }
        let next = resolved.join(&name);
        match seen.get(&next) {
            Some(Some(target)) => {
                resolved = target.clone();
                continue;
            }
            Some(None) => {
                resolved = next;
                continue;
            }
            None => {}
        }
        match std::fs::read_link(&next) {
            Ok(target) => {
                seen.insert(next.clone(), None);
                pending.push(Pending::LinkDone(next));
                if target.is_absolute() {
                    resolved = PathBuf::from("/");
                }
                push_components(&mut pending, &target);
            }
            Err(_) => resolved = next,
        }
    }
    resolved
}

/// Push `path`'s names onto a stack popped in path order; `.` and the root are dropped.
fn push_components(pending: &mut Vec<Pending>, path: &Path) {
    for component in path.components().rev() {
        match component {
            Component::Normal(name) => pending.push(Pending::Name(name.to_owned())),
            Component::ParentDir => pending.push(Pending::Name("..".into())),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
}

/// `posixpath.normpath`: `.` and empty segments dropped, `..` folded into its parent where one
/// exists, one leading slash kept (two kept as two), and `.` for an empty result.
fn posix_normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let leading = if path.starts_with("//") && !path.starts_with("///") {
        2
    } else {
        usize::from(path.starts_with('/'))
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if leading == 0 && parts.last().is_none_or(|last| *last == "..") => {
                parts.push("..");
            }
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    let joined = format!("{}{}", "/".repeat(leading), parts.join("/"));
    if joined.is_empty() {
        ".".into()
    } else {
        joined
    }
}
