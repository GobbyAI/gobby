//! Facts read by the native rule engine.

use std::collections::BTreeSet;

use serde_json::{Map, Value};

pub(super) fn task_edited_file_set(
    _variables: &Map<String, Value>,
    _task_id: Option<&str>,
) -> BTreeSet<String> {
    BTreeSet::new()
}

pub(super) fn target_task_has_edits(
    _variables: &Map<String, Value>,
    _task_id: Option<&str>,
) -> bool {
    false
}

pub(super) fn session_dirty_file_set(_variables: &Map<String, Value>) -> BTreeSet<String> {
    BTreeSet::new()
}

#[cfg(test)]
mod edit_ledger_tests;
