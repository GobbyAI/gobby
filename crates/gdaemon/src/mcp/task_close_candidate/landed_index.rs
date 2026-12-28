use std::path::{Component, Path};

use gobby_core::route_family::BoxFut;
use gobby_tasks::landing::{LandedIndex, LandedPaths};
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::lifecycle::worker_exchange::INVOKE_DEADLINE;
use crate::lifecycle::worker_ops::WorkerOps;

// Match the Python worker's per-batch bounds below the transport limit.
const MAX_PATHS: usize = 512;
const MAX_PATH_BYTES: usize = 64 * 1024;

pub(super) struct WorkerLandedIndex(pub(super) WorkerOps);

impl LandedIndex for WorkerLandedIndex {
    fn refresh<'a>(&'a self, landed: LandedPaths<'a>) -> BoxFut<'a, ()> {
        Box::pin(async move {
            if !self.refresh_batches(&landed).await {
                tracing::warn!(
                    target: "gobby.tasks",
                    commit = %landed.commit,
                    "Index refresh incomplete after landing"
                );
            }
        })
    }
}

impl WorkerLandedIndex {
    async fn refresh_batches(&self, landed: &LandedPaths<'_>) -> bool {
        let Some(paths): Option<Vec<_>> = landed
            .paths
            .iter()
            .map(|path| Some((path.as_str(), wire_bytes(path)?)))
            .collect()
        else {
            return false;
        };

        let mut indexed = true;
        let mut batch = Vec::with_capacity(paths.len().min(MAX_PATHS));
        let mut bytes = 2;
        for (path, path_bytes) in paths {
            if batch.len() == MAX_PATHS || bytes + path_bytes > MAX_PATH_BYTES {
                indexed &= self.refresh_batch(landed, &batch).await;
                batch.clear();
                bytes = 2;
            }
            batch.push(path);
            bytes += path_bytes;
        }
        if !batch.is_empty() {
            indexed &= self.refresh_batch(landed, &batch).await;
        }
        indexed
    }

    async fn refresh_batch(&self, landed: &LandedPaths<'_>, paths: &[&str]) -> bool {
        let params = json!({
            "project_id": landed.project,
            "commit": landed.commit,
            "paths": paths,
        });
        // A lost reply can hide a successful refresh or retry handoff. Send each batch once.
        self.0
            .invoke(
                "refresh_landed_index",
                params,
                Instant::now() + INVOKE_DEADLINE,
            )
            .await
            .is_ok_and(|reply| reply.get("indexed").and_then(Value::as_bool) == Some(true))
    }
}

fn wire_bytes(path: &str) -> Option<usize> {
    let mut components = Path::new(path).components();
    if path.contains('\0')
        || !components
            .clone()
            .any(|part| matches!(part, Component::Normal(_)))
        || components.any(|part| {
            matches!(
                part,
                Component::Prefix(_) | Component::RootDir | Component::ParentDir
            )
        })
    {
        return None;
    }
    let bytes = serde_json::to_string(path).ok()?.len() + 1;
    (bytes + 2 <= MAX_PATH_BYTES).then_some(bytes)
}
