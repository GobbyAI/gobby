//! What a formatter call may refresh: the preimages its bound task owned when it began.

use std::collections::BTreeMap;

use gobby_workflows::engine::observers::task_bindings::checkout_map;
use serde_json::{Map, Value};

use super::store::{Digests, HASHES, OwnedPath, Settled};

/// A formatter may refresh only the exact preimages its bound task already owned.
#[derive(Clone, serde::Deserialize, serde::Serialize)]
pub(super) struct FormatterStart {
    key: String,
    task: String,
    pub(super) owned: Digests,
}

impl FormatterStart {
    pub(super) fn new(
        key: String,
        task: String,
        paths: BTreeMap<String, OwnedPath>,
        before: &Digests,
    ) -> Self {
        let owned = paths
            .into_iter()
            .filter(|(path, entry)| {
                entry.task_id == task
                    && entry.digest.is_some()
                    && before.get(path) == Some(&entry.digest)
            })
            .map(|(path, entry)| (path, entry.digest))
            .collect();
        Self { key, task, owned }
    }

    pub(super) fn retain_current(
        &mut self,
        variables: &Map<String, Value>,
        root: &str,
        started: f64,
    ) {
        let binding = variables
            .get("task_tool_bindings")
            .and_then(|calls| calls.get(&self.key));
        if !binding.is_some_and(|call| {
            call["started_at"].as_f64() == Some(started)
                && checkout_map(variables, call).and_then(|map| map.get(root)?.as_str())
                    == Some(&self.task)
                && call["abandoned"] != true
        }) || crate::hook_edit_owners::checkout_task(variables, root, started)
            != Some(&self.task)
        {
            self.owned.clear();
            return;
        }
        self.owned.retain(|path, digest| {
            variables
                .get(HASHES)
                .and_then(|hashes| hashes.get(&self.task)?.get(root)?.get(path))
                .and_then(Value::as_str)
                == digest.as_deref()
                && digest.is_some()
        });
    }
}

/// Leaves a formatter call the credit of its owned preimages only. Answers why a call that
/// changed files keeps none.
pub(super) fn retain(
    settled: &mut Settled,
    before: &Digests,
    proof: Option<&FormatterStart>,
    reported: bool,
    repeated: bool,
) -> Option<&'static str> {
    if reported && settled.changed.is_empty() {
        return None;
    }
    let overlapped = settled.attributable_paths.is_empty();
    settled.attributable_paths.retain(|path| {
        reported
            && !repeated
            && !settled.overlaps.contains(path)
            && proof.is_some_and(|proof| {
                proof
                    .owned
                    .get(path)
                    .is_some_and(|digest| before.get(path) == Some(digest))
            })
    });
    if !settled.attributable_paths.is_empty() {
        return None;
    }
    Some(if !reported {
        "the call ended without a report"
    } else if repeated {
        "the task claim was not confirmed in time"
    } else if overlapped {
        "another call overlapped"
    } else if proof.is_none_or(|proof| proof.owned.is_empty()) {
        "no owned file was proven"
    } else {
        "only files without credit changed"
    })
}
