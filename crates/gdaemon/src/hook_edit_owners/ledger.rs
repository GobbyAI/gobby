//! Python-compatible hook edit and call ledger transitions.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDateTime};
use gobby_core::shell_credit::COMPLETED_AT;
use gobby_sessions::execution_chain::{
    FUNCTIONS_EXEC_NAMES, WAIT_NAMES, WRITE_STDIN_NAMES, extract_direct_write_stdin_session_id,
    extract_functions_write_stdin_session_id, extract_wait_cell_id,
};
use gobby_workflows::engine::observers::task_bindings::checkout_map;
use gobby_workflows::event::{HookEvent, SessionSource};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;

pub(super) const CALLS: &str = "worktree_shell_calls";
pub(super) const OVERLAPS: &str = "worktree_shell_overlaps";
const CLAIMS: &str = "claimed_tasks";
const LIVE: &str = "task_live_edit_starts";
const CHECKOUTS: &str = "task_edited_file_checkouts";
const HISTORY: &str = "task_edited_file_checkouts_history";
const HISTORY_START: &str = "task_edited_file_checkouts_history_started_at";
const HASHES: &str = "task_edited_checkout_hashes";
const PAIR_TIMES: &str = "task_edited_checkout_times";
const SELECTIONS: &str = "task_selection_history";
const BINDINGS: &str = "task_tool_bindings";
const TURN: &str = "task_tool_turn";
const STALE_CALL_SECONDS: f64 = 600.0;
pub(super) const EDIT_KEYS: &[&str] = &[
    OVERLAPS,
    "session_edited_files",
    "session_dirty_files",
    "session_dirty_file_checkouts",
    "session_unclaimed_edits",
    "task_edited_files",
    "task_edited_file_times",
    LIVE,
    CHECKOUTS,
    HISTORY,
    HISTORY_START,
    HASHES,
    PAIR_TIMES,
];

pub(super) fn epoch(timestamp: OffsetDateTime) -> f64 {
    timestamp.unix_timestamp() as f64 + f64::from(timestamp.nanosecond()) / 1_000_000_000.0
}

pub(super) fn tool_name(event: &HookEvent) -> &str {
    event
        .data
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("")
}

pub(crate) fn is_named_edit(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "apply_patch"
            | "applypatch"
            | "create"
            | "create_file"
            | "createfile"
            | "delete_file"
            | "deletefile"
            | "edit"
            | "edit_file"
            | "editfile"
            | "move_file"
            | "movefile"
            | "multi_edit"
            | "multiedit"
            | "notebook_edit"
            | "notebookedit"
            | "patch_file"
            | "patchfile"
            | "replace"
            | "search_replace"
            | "searchreplace"
            | "write"
            | "write_file"
            | "writefile"
    )
}

pub(super) fn canonical_edit(event: &HookEvent) -> bool {
    event
        .data
        .get("canonical_tool_kind")
        .and_then(Value::as_str)
        == Some("write")
        && event
            .data
            .get("canonical_repo_mutation")
            .and_then(Value::as_bool)
            == Some(true)
}

pub(super) fn execution_id(event: &HookEvent) -> Option<&str> {
    event
        .data
        .get("verification_execution_id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .or(event.lifecycle.request_id.as_deref())
        .filter(|id| !id.is_empty())
}

pub(super) fn canonical_paths(event: &HookEvent) -> Option<&Vec<Value>> {
    event
        .data
        .get("canonical_edit_file_paths")
        .or_else(|| event.data.get("canonical_file_paths"))
        .and_then(Value::as_array)
}

pub(super) fn edit_paths(event: &HookEvent, canonical: bool) -> Vec<&str> {
    if canonical && let Some(paths) = canonical_paths(event) {
        let mut seen = BTreeSet::new();
        return paths
            .iter()
            .filter_map(Value::as_str)
            .filter(|path| !path.is_empty() && seen.insert(*path))
            .collect();
    }
    let input = event.data.get("tool_input").and_then(Value::as_object);
    ["file_path", "target_file", "path"]
        .into_iter()
        .find_map(|key| input?.get(key)?.as_str().filter(|path| !path.is_empty()))
        .into_iter()
        .collect()
}

pub(super) fn cwd_override(event: &HookEvent) -> Option<&str> {
    event
        .data
        .get("tool_input")
        .and_then(Value::as_object)
        .and_then(|input| {
            ["workdir", "cwd"].into_iter().find_map(|key| {
                input
                    .get(key)?
                    .as_str()
                    .filter(|text| !text.trim().is_empty())
            })
        })
}

pub(super) fn effective_cwd(
    base: Option<&str>,
    override_path: Option<&str>,
    mut expand_home: impl FnMut(&str) -> Option<PathBuf>,
) -> Option<PathBuf> {
    let mut resolve = |raw: &str| {
        if raw.starts_with('~') {
            expand_home(raw).filter(|path| path.is_absolute())
        } else {
            Some(PathBuf::from(raw))
        }
    };
    let base = base
        .and_then(&mut resolve)
        .filter(|path| path.is_absolute());
    match override_path {
        Some(raw) => {
            let path = resolve(raw)?;
            if path.is_absolute() {
                Some(path)
            } else {
                Some(base?.join(path))
            }
        }
        None => base,
    }
}

pub(crate) fn edit_call_key(id: &str, root: &str) -> String {
    format!("edit:{id}:{root}")
}

pub(super) fn release_roots(variables: &Map<String, Value>, id: &str) -> BTreeSet<String> {
    variables
        .get(CALLS)
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(key, call)| {
            let root = call.get("root")?.as_str()?;
            (key == &edit_call_key(id, root)).then(|| root.to_owned())
        })
        .collect()
}

fn fresh(call: &Value, now: f64) -> bool {
    !completed(call)
        && (call.get("pending_receipt") == Some(&Value::Bool(true))
            || call.get("output_path").is_some_and(Value::is_string)
            || call
                .get("started_at")
                .and_then(Value::as_f64)
                .is_some_and(|start| now - start < STALE_CALL_SECONDS))
}

/// The call is over, and its entry only waits for the credit of its files.
fn completed(call: &Value) -> bool {
    call.get(COMPLETED_AT).is_some()
}

pub(super) fn mark_overlaps(
    variables: &mut Map<String, Value>,
    roots: &BTreeSet<String>,
    now: f64,
) -> (BTreeSet<String>, bool) {
    let mut found = BTreeSet::new();
    let mut changed = false;
    if let Some(calls) = variables.get_mut(CALLS).and_then(Value::as_object_mut) {
        for call in calls.values_mut() {
            if let Some(root) = call.get("root").and_then(Value::as_str)
                && roots.contains(root)
                && fresh(call, now)
            {
                found.insert(root.to_owned());
                if let Some(call) = call.as_object_mut() {
                    changed |= call.insert("overlapped".into(), json!(true)) != Some(json!(true));
                }
            }
        }
    }
    (found, changed)
}

pub(super) fn register_calls(
    variables: &mut Map<String, Value>,
    id: &str,
    roots: &BTreeSet<String>,
    overlaps: &BTreeSet<String>,
    now: f64,
) {
    let calls = object_at(variables, CALLS);
    calls.retain(|_, call| completed(call) || fresh(call, now));
    for root in roots {
        let call = calls.entry(edit_call_key(id, root)).or_insert_with(|| {
            json!({
                "root": root, "started_at": now, "attributable": false,
                "overlapped": false, "dirty": {}, "task_started_at": null,
            })
        });
        if overlaps.contains(root)
            && let Some(call) = call.as_object_mut()
        {
            call.insert("overlapped".into(), json!(true));
        }
    }
}

pub(super) fn remove_calls(
    variables: &mut Map<String, Value>,
    id: &str,
    roots: &BTreeSet<String>,
) -> bool {
    let Some(calls) = variables.get_mut(CALLS).and_then(Value::as_object_mut) else {
        return false;
    };
    let mut changed = false;
    for root in roots {
        changed |= calls.remove(&edit_call_key(id, root)).is_some();
    }
    if changed && calls.is_empty() {
        variables.remove(CALLS);
    }
    changed
}

fn continuation_alias(event: &HookEvent) -> Option<String> {
    let name = event
        .data
        .get("_original_tool_name")
        .and_then(Value::as_str)
        .unwrap_or(tool_name(event));
    let args = event
        .data
        .get("arguments")
        .or_else(|| event.data.get("tool_input"))?;
    let (kind, token) = if WRITE_STDIN_NAMES.contains(&name) {
        ("session", extract_direct_write_stdin_session_id(args)?)
    } else if FUNCTIONS_EXEC_NAMES.contains(&name) {
        ("session", extract_functions_write_stdin_session_id(args)?)
    } else if WAIT_NAMES.contains(&name) {
        (
            "cell",
            extract_wait_cell_id(&Map::from_iter([("tool_input".into(), args.clone())]))?,
        )
    } else if matches!(name, "TaskOutput" | "TaskStop") {
        ("job", args.get("task_id")?.as_str()?.to_owned())
    } else {
        return None;
    };
    Some(format!("{}:{kind}:{token}", event.source.as_str()))
}

fn matching_binding<'a>(variables: &'a Map<String, Value>, event: &HookEvent) -> Option<&'a Value> {
    let calls = variables.get(BINDINGS)?.as_object()?;
    let key = execution_id(event).map(|id| format!("{}:{id}", event.source.as_str()));
    if let Some(call) = key.as_ref().and_then(|key| calls.get(key)) {
        return Some(call);
    }
    let alias = continuation_alias(event);
    let mut matches = calls.values().filter(|call| {
        call.get("aliases")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .any(|candidate| {
                Some(candidate) == key.as_deref() || Some(candidate) == alias.as_deref()
            })
    });
    if let Some(call) = matches.next() {
        return matches.next().is_none().then_some(call);
    }
    if key.is_some() {
        return None;
    }
    let count = selection_count(variables);
    let mut matches = calls.values().filter(|call| {
        call.get("anonymous") == Some(&json!(true))
            && call.get("pending") == Some(&json!(true))
            && call.get("source").and_then(Value::as_str) == Some(event.source.as_str())
            && call.get("tool_name").and_then(Value::as_str) == Some(tool_name(event))
            && call.get("selection_count").and_then(Value::as_u64) == Some(count)
    });
    let call = matches.next()?;
    matches.next().is_none().then_some(call)
}

fn selection_count(variables: &Map<String, Value>) -> u64 {
    variables
        .get(SELECTIONS)
        .and_then(Value::as_array)
        .map_or(0, Vec::len) as u64
}

fn is_claimed(variables: &Map<String, Value>, task: &str) -> bool {
    variables
        .get(CLAIMS)
        .and_then(Value::as_object)
        .is_some_and(|claims| claims.contains_key(task))
}

pub(super) fn tool_start(variables: &Map<String, Value>, event: &HookEvent) -> Option<f64> {
    if let Some(call) = matching_binding(variables, event) {
        if let Some(task) = call.get("task_id").and_then(Value::as_str)
            && !is_claimed(variables, task)
            && !checkout_map(variables, call)
                .into_iter()
                .flatten()
                .filter_map(|(_, task)| task.as_str())
                .any(|task| is_claimed(variables, task))
        {
            return None;
        }
        return call.get("started_at")?.as_f64();
    }
    let turn = variables.get(TURN)?;
    let turn_id = turn.get("turn_id")?.as_str().filter(|id| !id.is_empty())?;
    let started = turn.get("started_at")?.as_f64()?;
    (event.source == SessionSource::Codex
        && event.data.get("item_type").and_then(Value::as_str) == Some("fileChange")
        && event.data.get("turn_id").and_then(Value::as_str) == Some(turn_id)
        && turn.get("selection_count").and_then(Value::as_u64) == Some(selection_count(variables))
        && started <= epoch(event.timestamp))
    .then_some(started)
}

pub(crate) fn checkout_task<'a>(
    variables: &'a Map<String, Value>,
    root: &str,
    started: f64,
) -> Option<&'a str> {
    let snapshots = variables
        .get(BINDINGS)
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(Map::values)
        .chain(variables.get(TURN));
    let selected = snapshots
        .filter(|call| call.get("started_at").and_then(Value::as_f64) == Some(started))
        .filter_map(|call| match checkout_map(variables, call) {
            Some(map) => map.get(root).map(Value::as_str),
            // The decision existed and is lost, so no task can prove this edit.
            None => call.get("checkout_tasks")?.is_string().then_some(None),
        })
        .collect::<BTreeSet<_>>();
    let task = if selected.is_empty() {
        variables
            .get(SELECTIONS)?
            .as_array()?
            .iter()
            .rev()
            .find(|entry| {
                entry
                    .get("epoch")
                    .and_then(Value::as_str)
                    .and_then(selection_epoch)
                    .is_some_and(|stamp| stamp <= started)
            })?
            .get("task_id")?
            .as_str()
    } else if selected.len() == 1 {
        selected.first().copied().flatten()
    } else {
        None
    };
    task.filter(|task| is_claimed(variables, task))
}

fn selection_epoch(stamp: &str) -> Option<f64> {
    if let Ok(stamp) = DateTime::parse_from_rfc3339(stamp) {
        return Some(
            stamp.timestamp() as f64 + f64::from(stamp.timestamp_subsec_nanos()) / 1_000_000_000.0,
        );
    }
    let stamp = NaiveDateTime::parse_from_str(stamp, "%Y-%m-%dT%H:%M:%S%.f")
        .ok()?
        .and_utc();
    Some(stamp.timestamp() as f64 + f64::from(stamp.timestamp_subsec_nanos()) / 1_000_000_000.0)
}

pub(super) fn conflicts(
    variables: &Map<String, Value>,
    task: Option<&str>,
    root: &str,
    paths: &[String],
) -> Option<gobby_tasks::git::LivePathConflict> {
    let claims = variables.get(CLAIMS)?.as_object()?;
    for (other, reference) in claims {
        if Some(other.as_str()) == task {
            continue;
        }
        let Some(owned) = variables
            .get(LIVE)
            .and_then(|live| live.get(other))
            .and_then(|checkouts| checkouts.get(root))
            .and_then(Value::as_object)
        else {
            continue;
        };
        let overlapping = paths
            .iter()
            .filter(|path| {
                owned.keys().any(|owned| {
                    Path::new(path).starts_with(owned) || Path::new(owned).starts_with(path)
                })
            })
            .map(String::as_str)
            .collect::<BTreeSet<_>>();
        if !overlapping.is_empty() {
            return Some(gobby_tasks::git::LivePathConflict {
                task_id: other.clone(),
                reference: reference.as_str().unwrap_or(other).to_owned(),
                paths: overlapping.into_iter().collect::<Vec<_>>().join(", "),
            });
        }
    }
    None
}

pub(super) fn overlap_paths<'a>(
    variables: &'a Map<String, Value>,
    root: &str,
) -> impl Iterator<Item = &'a str> {
    variables
        .get(OVERLAPS)
        .and_then(|checkouts| checkouts.get(root))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
}

pub(super) fn clear_overlaps(variables: &mut Map<String, Value>, root: &str, paths: &[String]) {
    let Some(checkouts) = variables.get_mut(OVERLAPS).and_then(Value::as_object_mut) else {
        return;
    };
    if let Some(remaining) = checkouts.get_mut(root).and_then(Value::as_array_mut) {
        remaining.retain(|path| {
            path.as_str()
                .is_some_and(|path| !paths.iter().any(|named| named == path))
        });
        if remaining.is_empty() {
            checkouts.remove(root);
        }
    }
    if checkouts.is_empty() {
        variables.remove(OVERLAPS);
    }
}

pub(super) fn already_attributed(
    variables: &Map<String, Value>,
    task: &str,
    root: &str,
    path: &str,
) -> bool {
    variables
        .get(CHECKOUTS)
        .and_then(|tasks| tasks.get(task))
        .and_then(|checkouts| checkouts.get(root))
        .and_then(Value::as_array)
        .is_some_and(|paths| paths.iter().any(|value| value.as_str() == Some(path)))
}

pub(super) fn record_paths(
    variables: &mut Map<String, Value>,
    task: Option<&str>,
    root: &str,
    paths: &[String],
    digests: &Map<String, Value>,
    stamp: f64,
    now: f64,
) {
    for key in ["session_edited_files", "session_dirty_files"] {
        append_paths(variables, key, paths);
    }
    append_paths(
        object_at(variables, "session_dirty_file_checkouts"),
        root,
        paths,
    );
    let Some(task) = task else {
        let records = object_at(object_at(variables, "session_unclaimed_edits"), root);
        for path in paths {
            if records
                .get(path)
                .and_then(|record| record.get("edited_at"))
                .and_then(Value::as_f64)
                .is_none_or(|previous| previous <= stamp)
            {
                records.insert(
                    path.clone(),
                    json!({"digest": digests.get(path), "edited_at": stamp}),
                );
            }
        }
        return;
    };
    append_paths(object_at(variables, "task_edited_files"), task, paths);
    let times = object_at(object_at(variables, "task_edited_file_times"), task);
    update_times(times, paths, stamp, f64::max);
    let starts = object_at(object_at(object_at(variables, LIVE), task), root);
    update_times(starts, paths, stamp, f64::min);
    let pair_times = object_at(object_at(object_at(variables, PAIR_TIMES), task), root);
    let newest: Vec<_> = paths
        .iter()
        .filter(|path| {
            pair_times
                .get(*path)
                .and_then(Value::as_f64)
                .is_none_or(|time| time <= stamp)
        })
        .cloned()
        .collect();
    update_times(pair_times, paths, stamp, f64::max);
    let hashes = object_at(object_at(object_at(variables, HASHES), task), root);
    for path in newest {
        if let Some(digest) = digests.get(&path) {
            hashes.insert(path, digest.clone());
        }
    }
    if let Some(tasks) = variables.get_mut(CHECKOUTS).and_then(Value::as_object_mut) {
        for (_, other) in tasks.iter_mut().filter(|(id, _)| id.as_str() != task) {
            if let Some(checkouts) = other.as_object_mut()
                && let Some(existing) = checkouts.get_mut(root).and_then(Value::as_array_mut)
            {
                existing.retain(|path| !paths.iter().any(|edited| path.as_str() == Some(edited)));
                if existing.is_empty() {
                    checkouts.remove(root);
                }
            }
        }
    }
    if let Some(tasks) = variables.get_mut(LIVE).and_then(Value::as_object_mut) {
        tasks.retain(|id, other| {
            if id != task
                && let Some(checkouts) = other.as_object_mut()
                && let Some(existing) = checkouts.get_mut(root).and_then(Value::as_object_mut)
            {
                for path in paths {
                    existing.remove(path);
                }
                if existing.is_empty() {
                    checkouts.remove(root);
                }
                return !checkouts.is_empty();
            }
            true
        });
    }
    for key in [CHECKOUTS, HISTORY] {
        append_paths(object_at(object_at(variables, key), task), root, paths);
    }
    variables.entry(HISTORY_START).or_insert_with(|| json!(now));
}

fn update_times(
    values: &mut Map<String, Value>,
    paths: &[String],
    stamp: f64,
    select: fn(f64, f64) -> f64,
) {
    for path in paths {
        let time = values
            .get(path)
            .and_then(Value::as_f64)
            .map_or(stamp, |old| select(old, stamp));
        values.insert(path.clone(), json!(time));
    }
}

fn append_paths(object: &mut Map<String, Value>, key: &str, paths: &[String]) {
    let value = object.entry(key).or_insert_with(|| json!([]));
    if !value.is_array() {
        *value = value
            .as_str()
            .filter(|path| !path.is_empty())
            .map_or_else(|| json!([]), |path| json!([path]));
    }
    if let Some(values) = value.as_array_mut() {
        let mut seen = BTreeSet::new();
        values.retain(|value| {
            value
                .as_str()
                .is_some_and(|path| !path.is_empty() && seen.insert(path.to_owned()))
        });
        values.extend(
            paths
                .iter()
                .filter(|path| seen.insert((*path).clone()))
                .map(|path| json!(path)),
        );
    }
}

fn object_at<'a>(object: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    let value = object
        .entry(key)
        .or_insert_with(|| Value::Object(Map::new()));
    if !value.is_object() {
        *value = Value::Object(Map::new());
    }
    let Value::Object(value) = value else {
        unreachable!("initialized object")
    };
    value
}
