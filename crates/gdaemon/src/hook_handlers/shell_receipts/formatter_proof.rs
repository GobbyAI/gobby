//! What a formatter call may refresh: the preimages its bound task owned when it began.

use std::collections::BTreeMap;

use serde_json::{Map, Value};

use super::store::{Digests, HASHES, OwnedPath};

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
                && call["checkout_tasks"][root].as_str() == Some(&self.task)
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
