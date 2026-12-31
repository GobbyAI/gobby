use std::collections::{BTreeMap, BTreeSet};

use gobby_core::git_child::GitExit;
use gobby_workflows::engine::FactReads;
use gobby_workflows::engine::observers::Read;
use gobby_workflows::event::HookEvent;
use serde_json::{Map, Value, json};

use super::{EditSnapshot, GIT_BUDGET, ledger};

/// Read advisory Git history without occupying a pool connection. The credit transaction
/// still validates the original binding, overlaps, ownership and unchanged file content.
pub(super) async fn snapshot(
    reads: &dyn FactReads,
    targets: &[(String, Vec<String>)],
    variables: &Map<String, Value>,
    event: &HookEvent,
    structured: bool,
    edited_at: f64,
) -> BTreeMap<String, EditSnapshot> {
    let mut snapshots = BTreeMap::new();
    let Some(started) = ledger::tool_start(variables, event) else {
        return snapshots;
    };
    for (root, paths) in targets {
        let Some(task) = ledger::checkout_task(variables, root, started) else {
            continue;
        };
        let overlaps =
            (!structured).then(|| ledger::overlap_paths(variables, root).collect::<BTreeSet<_>>());
        let wanted = paths
            .iter()
            .filter(|path| {
                !ledger::already_attributed(variables, task, root, path)
                    && !overlaps
                        .as_ref()
                        .is_some_and(|paths| paths.contains(path.as_str()))
            })
            .cloned()
            .collect();
        let mut digests = Map::new();
        for (path, digest) in reads.file_fingerprints(root, &wanted).await {
            let digest = match digest {
                Read::Available(digest) => json!(digest),
                Read::Missing => Value::Null,
                _ => continue,
            };
            if !committed_after(reads, root, &path, edited_at).await {
                digests.insert(path, digest);
            }
        }
        snapshots.insert(
            root.clone(),
            EditSnapshot {
                started: Some(started),
                task: Some(task.to_owned()),
                digests,
            },
        );
    }
    snapshots
}

async fn committed_after(reads: &dyn FactReads, root: &str, path: &str, event_time: f64) -> bool {
    #[cfg(test)]
    super::pause::at(super::pause::Point::HistoryRead).await;
    let args = [
        "--literal-pathspecs",
        "log",
        "-1",
        "--format=%ct",
        "--",
        path,
    ];
    let Ok(result) = reads.git(root, &args, GIT_BUDGET).await else {
        return false;
    };
    result.status == GitExit::Code(0)
        && std::str::from_utf8(&result.stdout)
            .ok()
            .and_then(|timestamp| timestamp.trim().parse::<f64>().ok())
            .is_some_and(|timestamp| timestamp > event_time)
}
