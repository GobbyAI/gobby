//! Facts read by the native rule engine.

use std::collections::BTreeSet;

use serde_json::{Map, Value};

use super::observers::{normalize_task_edited_path, task_edited_files};

pub(super) mod reads;
use reads::FactReads;

pub(super) fn task_edited_file_set(
    variables: &Map<String, Value>,
    task_id: Option<&str>,
) -> BTreeSet<String> {
    task_edit_paths(variables, task_id)
        .into_iter()
        .filter_map(|path| match path {
            Value::String(path) => Some(path),
            _ => None,
        })
        .collect()
}

pub(super) fn target_task_has_edits(variables: &Map<String, Value>, task_id: Option<&str>) -> bool {
    !task_edit_paths(variables, task_id).is_empty()
}

pub(super) fn session_dirty_file_set(variables: &Map<String, Value>) -> BTreeSet<String> {
    variables
        .get("session_dirty_files")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(normalize_task_edited_path)
        .collect()
}

fn task_edit_paths(variables: &Map<String, Value>, task_id: Option<&str>) -> Vec<Value> {
    match task_id
        .filter(|task_id| !task_id.is_empty())
        .and_then(|task_id| task_edited_files(variables).remove(task_id))
    {
        Some(Value::Array(paths)) => paths,
        _ => Vec::new(),
    }
}

pub(super) async fn session_dirty_file_set_for_checkout(
    _reads: &dyn FactReads,
    _variables: &Map<String, Value>,
    _project_path: &str,
) -> Option<BTreeSet<String>> {
    Some(BTreeSet::new())
}

pub(super) async fn is_foreign_landing_merge(
    _reads: &dyn FactReads,
    _command: &Value,
    _session_id: &str,
    _project_id: &str,
) -> bool {
    false
}

#[cfg(test)]
mod checkout_landing_tests;
#[cfg(test)]
mod edit_ledger_tests;
