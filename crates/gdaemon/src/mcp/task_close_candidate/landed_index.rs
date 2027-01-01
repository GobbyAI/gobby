use std::path::{Component, Path};
use std::sync::Arc;

use gobby_codeindex::jobs::trigger::EditTrigger;
use gobby_core::route_family::BoxFut;
use gobby_tasks::landing::{LandedIndex, LandedPaths};
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::lifecycle::worker_exchange::INVOKE_DEADLINE;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOps;

// Match the Python worker's per-batch bounds below the transport limit.
const MAX_PATHS: usize = 512;
const MAX_PATH_BYTES: usize = 64 * 1024;

/// The owner that re-indexes landed paths: the native edit trigger when serve runs one, else
/// the Python worker.
pub(super) fn bind<C: WorkerChannel + Send + 'static>(
    trigger: Option<Arc<EditTrigger>>,
    worker: WorkerOps<C>,
) -> Arc<dyn LandedIndex> {
    match trigger {
        Some(trigger) => Arc::new(NativeLandedIndex(trigger)),
        None => Arc::new(WorkerLandedIndex(worker)),
    }
}

struct NativeLandedIndex(Arc<EditTrigger>);

impl LandedIndex for NativeLandedIndex {
    fn refresh<'a>(&'a self, landed: LandedPaths<'a>) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let trigger = Arc::clone(&self.0);
            let checkout = landed.checkout.to_owned();
            let paths = landed.paths.clone();
            // The trigger resolves every path on disk.
            let queued = tokio::task::spawn_blocking(move || {
                for path in &paths {
                    trigger.notify_file_changed(&checkout, Path::new(path));
                }
            })
            .await;
            if queued.is_err() {
                warn_incomplete(&landed);
            }
        })
    }
}

fn warn_incomplete(landed: &LandedPaths<'_>) {
    tracing::warn!(
        target: "gobby.tasks",
        commit = %landed.commit,
        "Index refresh incomplete after landing"
    );
}

struct WorkerLandedIndex<C>(WorkerOps<C>);

impl<C: WorkerChannel + Send + 'static> LandedIndex for WorkerLandedIndex<C> {
    fn refresh<'a>(&'a self, landed: LandedPaths<'a>) -> BoxFut<'a, ()> {
        Box::pin(async move {
            if !self.queue_batches(&landed).await {
                warn_incomplete(&landed);
            }
        })
    }
}

impl<C: WorkerChannel + Send + 'static> WorkerLandedIndex<C> {
    async fn queue_batches(&self, landed: &LandedPaths<'_>) -> bool {
        let Some(paths): Option<Vec<_>> = landed
            .paths
            .iter()
            .map(|path| Some((path.as_str(), wire_bytes(path)?)))
            .collect()
        else {
            return false;
        };

        let mut queued = true;
        let mut batch = Vec::with_capacity(paths.len().min(MAX_PATHS));
        let mut bytes = 2;
        for (path, path_bytes) in paths {
            if batch.len() == MAX_PATHS || bytes + path_bytes > MAX_PATH_BYTES {
                queued &= self.queue_batch(landed, &batch).await;
                batch.clear();
                bytes = 2;
            }
            batch.push(path);
            bytes += path_bytes;
        }
        if !batch.is_empty() {
            queued &= self.queue_batch(landed, &batch).await;
        }
        queued
    }

    async fn queue_batch(&self, landed: &LandedPaths<'_>, paths: &[&str]) -> bool {
        let params = json!({
            "project_id": landed.project,
            "commit": landed.commit,
            "paths": paths,
        });
        // A lost reply can hide an accepted batch. Send each batch once.
        self.0
            .invoke(
                "refresh_landed_index",
                params,
                Instant::now() + INVOKE_DEADLINE,
            )
            .await
            .is_ok_and(|reply| reply.get("queued").and_then(Value::as_bool) == Some(true))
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

#[cfg(test)]
mod tests;
