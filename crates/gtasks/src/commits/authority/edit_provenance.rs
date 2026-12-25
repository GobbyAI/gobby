//! Read-only proof for a live edit attributed to a task that did not exist yet.

use std::collections::BTreeSet;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDateTime};
use gobby_core::postgres_pool::Transaction;
use serde_json::{Map, Value};
use uuid::Uuid;

use super::{CommitError, covers};

const CLAIMS: &str = "claimed_tasks";
const LIVE: &str = "task_live_edit_starts";
const HISTORY: &str = "task_edited_file_checkouts_history";
const TIMES: &str = "task_edited_checkout_times";
const SELECTIONS: &str = "task_selection_history";

// Read the ledger and canonical task/checkout records in the same statement snapshot.
// An artifact must match the task's active workspace on the claim holder's machine.
const PROVENANCE: &str = "
    SELECT v.variables, (
        SELECT jsonb_object_agg(t.id::text, jsonb_build_object(
            'created_at', extract(epoch FROM t.created_at),
            'checkout', COALESCE(w.worktree_path, c.clone_path)
        ))
        FROM tasks t
        LEFT JOIN task_artifacts a ON a.task_id = t.id
        LEFT JOIN worktrees w ON w.id = a.worktree_id AND w.task_id = t.id
            AND w.project_id = t.project_id AND w.machine_id = s.machine_id
            AND w.worktree_path = a.worktree_path AND w.status = 'active'
        LEFT JOIN clones c ON c.id = a.clone_id AND c.task_id = t.id
            AND c.project_id = t.project_id AND c.machine_id = s.machine_id
            AND c.clone_path = a.clone_path AND c.status = 'active'
        WHERE t.claimed_by_session_id = s.id AND t.project_id = s.project_id
            AND (v.variables -> 'claimed_tasks') ? t.id::text
    )
    FROM sessions s JOIN session_variables v ON v.session_id = s.id
    WHERE s.id::text = $1";

pub(super) async fn without_misattributed_starts(
    tx: &Transaction<'_>,
    owner: &str,
    task_id: &str,
    root: &str,
    paths: &BTreeSet<String>,
    original: &Map<String, Value>,
) -> Result<Option<Map<String, Value>>, CommitError> {
    let Some(row) = tx.query_opt(PROVENANCE, &[&owner]).await? else {
        return Ok(None);
    };
    let (Some(Value::Object(variables)), Some(tasks)) = (
        row.try_get::<_, Option<Value>>(0)?,
        row.try_get::<_, Option<Value>>(1)?,
    ) else {
        return Ok(None);
    };
    // Never admit a link because a conflict or its evidence changed between reads.
    if [CLAIMS, LIVE, HISTORY, TIMES, SELECTIONS]
        .into_iter()
        .any(|key| original.get(key) != variables.get(key))
    {
        return Ok(None);
    }
    let task_id = task_id.to_owned();
    let root = root.to_owned();
    let paths = paths.clone();
    Ok(tokio::task::spawn_blocking(move || {
        filter_starts(variables, &tasks, &task_id, &root, &paths)
    })
    .await
    .ok()
    .flatten())
}

fn filter_starts(
    mut variables: Map<String, Value>,
    tasks: &Value,
    task_id: &str,
    root: &str,
    paths: &BTreeSet<String>,
) -> Option<Map<String, Value>> {
    let earlier = task_checkout(tasks, task_id).filter(|task| task.root == Path::new(root))?;
    let mut live = variables.remove(LIVE)?;
    let history = variables.get(HISTORY)?;
    let times = variables.get(TIMES)?;
    let selections = selection_history(variables.get(SELECTIONS)?)?;
    let mut removed = false;
    for (other_id, checkouts) in live.as_object_mut()?.iter_mut() {
        if other_id == task_id {
            continue;
        }
        let Some(starts) = checkouts.get_mut(root).and_then(Value::as_object_mut) else {
            continue;
        };
        if !starts.keys().any(|path| paths.contains(path)) {
            continue;
        }
        let Some(later) = task_checkout(tasks, other_id).filter(|task| {
            task.root != earlier.root
                && task.identity != earlier.identity
                && task.created > earlier.created
        }) else {
            continue;
        };
        if selections
            .iter()
            .find(|entry| entry.task == Some(other_id.as_str()))
            .is_none_or(|entry| entry.at <= later.created)
        {
            continue;
        }
        let count = starts.len();
        starts.retain(|path, start| {
            if !paths.contains(path)
                || paths.iter().any(|changed| {
                    changed != path && (covers(path, changed) || covers(changed, path))
                })
                || !has_path(&history[task_id][root], path)
                || !has_path(&history[other_id][root], path)
            {
                return true;
            }
            let (Some(earlier_edit), Some(start), Some(latest)) = (
                finite_time(&times[task_id][root][path]),
                finite_time(start),
                finite_time(&times[other_id][root][path]),
            ) else {
                return true;
            };
            !(earlier_edit <= start
                && start <= latest
                && latest < later.created
                && selected_through(&selections, task_id, earlier.created, earlier_edit, latest))
        });
        removed |= starts.len() != count;
    }
    variables.insert(LIVE.to_owned(), live);
    removed.then_some(variables)
}

struct TaskCheckout {
    created: f64,
    root: PathBuf,
    identity: (u64, u64),
}

fn task_checkout(tasks: &Value, task_id: &str) -> Option<TaskCheckout> {
    let task = &tasks[task_id];
    let path = Path::new(task["checkout"].as_str()?);
    if !path.is_absolute() {
        return None;
    }
    let root = path.canonicalize().ok()?;
    let identity = directory_identity(&root)?;
    Some(TaskCheckout {
        created: finite_time(&task["created_at"])?,
        root,
        identity,
    })
}

#[cfg(unix)]
fn directory_identity(path: &Path) -> Option<(u64, u64)> {
    let metadata = path.metadata().ok()?;
    metadata.is_dir().then(|| (metadata.dev(), metadata.ino()))
}

// Windows activation requires a directory identity from one coherent observation.
#[cfg(not(unix))]
fn directory_identity(_path: &Path) -> Option<(u64, u64)> {
    None
}

fn finite_time(value: &Value) -> Option<f64> {
    value.as_f64().filter(|stamp| stamp.is_finite())
}

fn has_path(value: &Value, path: &str) -> bool {
    value.as_array().is_some_and(|paths| {
        paths.iter().all(Value::is_string) && paths.iter().any(|item| item.as_str() == Some(path))
    })
}

struct Selection<'a> {
    at: f64,
    task: Option<&'a str>,
}

fn selection_history(value: &Value) -> Option<Vec<Selection<'_>>> {
    let mut selections: Vec<Selection<'_>> = Vec::new();
    for entry in value.as_array()? {
        let entry = entry.as_object()?;
        let at = selection_time(entry.get("epoch")?.as_str()?)?;
        let task = match entry.get("task_id")? {
            Value::Null => None,
            Value::String(task) if Uuid::parse_str(task).is_ok() => Some(task.as_str()),
            _ => return None,
        };
        if selections.last().is_some_and(|previous| previous.at >= at) {
            return None;
        }
        selections.push(Selection { at, task });
    }
    Some(selections)
}

fn selection_time(epoch: &str) -> Option<f64> {
    let stamp = DateTime::parse_from_rfc3339(epoch)
        .map(|stamp| stamp.to_utc())
        .or_else(|_| {
            NaiveDateTime::parse_from_str(epoch, "%Y-%m-%dT%H:%M:%S%.f")
                .map(|stamp| stamp.and_utc())
        })
        .ok()?;
    Some(stamp.timestamp() as f64 + f64::from(stamp.timestamp_subsec_nanos()) / 1_000_000_000.0)
}

fn selected_through(
    selections: &[Selection<'_>],
    task_id: &str,
    created: f64,
    first: f64,
    last: f64,
) -> bool {
    let before = selections.partition_point(|entry| entry.at < first);
    before > 0
        && selections[before - 1].task == Some(task_id)
        && selections[before - 1].at >= created
        && selections.get(before).is_none_or(|entry| entry.at > last)
}
