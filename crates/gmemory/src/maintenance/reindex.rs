use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use super::{Maintenance, Vectors, row_ids};
use crate::{
    store::{Result, StoreError},
    write::projection::reconcile_vector,
};

const FRESH: Duration = Duration::from_secs(60);

type Flight = watch::Receiver<Option<Value>>;

#[derive(Default)]
pub(super) struct Reindex {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    flight: Option<Flight>,
    completed: Option<Completed>,
    invalidation: u64,
}

struct Completed {
    snapshot: Vec<Value>,
    profile: (String, String, u32, i64),
    at: Instant,
}

impl Reindex {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn invalidate(&self) {
        let mut state = self.state();
        state.completed = None;
        state.flight = None;
        state.invalidation = state.invalidation.wrapping_add(1);
    }
}

impl Maintenance {
    pub(super) async fn reindex(self: &Arc<Self>, project: Option<Uuid>) -> Value {
        if project.is_some() {
            return self.rebuild(project).await;
        }
        let mut pending = {
            let mut state = self.reindex.state();
            if let Some(flight) = state
                .flight
                .as_ref()
                .filter(|flight| flight.has_changed().is_ok())
            {
                flight.clone()
            } else {
                let (send, flight) = watch::channel(None);
                state.flight = Some(flight.clone());
                let invalidation = state.invalidation;
                let service = Arc::clone(self);
                tokio::spawn(gobby_core::postgres_pool::FenceCapture::carry(async move {
                    let result = service.rebuild(None).await;
                    let mut state = service.reindex.state();
                    send.send_replace(Some(result));
                    if state.invalidation == invalidation {
                        state.flight = None;
                    }
                }));
                flight
            }
        };
        pending
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|result| result.clone())
            .unwrap_or_else(|| failed(0))
    }

    async fn rebuild(&self, project: Option<Uuid>) -> Value {
        let vectors = match Vectors::capture(&self.store) {
            Ok(Some(vectors)) => vectors,
            Ok(None) => return unconfigured(),
            Err(_) => {
                tracing::warn!("Memory embedding reindex unavailable");
                return failed(0);
            }
        };
        let rows = match self.rows(project).await {
            Ok(rows) => rows,
            Err(_) => {
                tracing::warn!("Memory embedding reindex source read failed");
                return failed(0);
            }
        };
        match self.rebuild_rows(&vectors, project, &rows).await {
            Ok(result) => result,
            Err(_) => {
                if project.is_none() {
                    self.reindex.state().completed = None;
                }
                tracing::warn!("Memory embedding reindex failed");
                failed(rows.len())
            }
        }
    }

    async fn rebuild_rows(
        &self,
        vectors: &Vectors,
        project: Option<Uuid>,
        rows: &[Value],
    ) -> Result<Value> {
        let (collection, generation, dim, revision) = vectors.profile();
        let profile = (collection.to_owned(), generation.to_owned(), dim, revision);
        let snapshot = fingerprint(rows);
        let expected_ids = row_ids(rows);
        let (invalidation, eligible) = {
            let state = self.reindex.state();
            let eligible = project.is_none()
                && rows.iter().all(|row| row["vector_needs_reindex"] == false)
                && state.completed.as_ref().is_some_and(|last| {
                    last.at.elapsed() <= FRESH
                        && last.profile == profile
                        && last.snapshot == snapshot
                });
            (state.invalidation, eligible)
        };
        let collection_exists = vectors.collection_exists().await?;
        let points = if collection_exists {
            vectors.ids(project).await?
        } else {
            vectors.create_missing(&self.store, project).await?;
            Default::default()
        };
        if eligible && collection_exists && points == expected_ids {
            let state = self.reindex.state();
            if state.invalidation == invalidation {
                return Ok(json!({
                    "success": true, "total_memories": rows.len(), "embeddings_generated": 0,
                    "skipped": true, "skip_reason": "source_snapshot_unchanged",
                }));
            }
        }
        if project.is_none() {
            self.reindex.state().completed = None;
        }

        let mut generated = BTreeSet::new();
        for row in rows {
            if let Some(id) = row["id"].as_str()
                && reconcile_vector(&self.store, row).await?
            {
                generated.insert(id);
            }
        }
        let by_id: BTreeMap<_, _> = rows
            .iter()
            .filter_map(|row| row["id"].as_str().map(|id| (id, row)))
            .collect();
        let swept = self.rows(project).await?;
        let mut sweep_converged = true;
        for row in &swept {
            if let Some(id) = row["id"].as_str()
                && (row["vector_needs_reindex"] == true
                    || by_id
                        .get(id)
                        .is_none_or(|previous| stamp(previous) != stamp(row)))
            {
                let repaired = reconcile_vector(&self.store, row).await?;
                sweep_converged &= repaired;
                if repaired && by_id.contains_key(id) {
                    generated.insert(id);
                }
            }
        }
        let final_rows = self.rows(project).await?;
        let final_ids = row_ids(&final_rows);
        let stale: Vec<_> = points.difference(&final_ids).cloned().collect();
        if !stale.is_empty() {
            vectors.delete_ids(&self.store, project, stale).await?;
        }
        let success = generated.len() == rows.len() && sweep_converged;
        if project.is_none()
            && success
            && final_rows
                .iter()
                .all(|row| row["vector_needs_reindex"] == false)
            && fingerprint(&swept) == fingerprint(&final_rows)
            && vectors.ids(None).await? == final_ids
        {
            let mut state = self.reindex.state();
            if state.invalidation == invalidation {
                state.completed = Some(Completed {
                    snapshot: fingerprint(&final_rows),
                    profile,
                    at: Instant::now(),
                });
            }
        }
        if project.is_none() && !success {
            return Err(StoreError::Projection(
                "Memory vector rebuild did not converge",
            ));
        }
        Ok(json!({
            "success": success, "total_memories": rows.len(), "embeddings_generated": generated.len(),
            "skipped": false,
        }))
    }
}

fn fingerprint(rows: &[Value]) -> Vec<Value> {
    rows.iter().map(stamp).collect()
}

fn stamp(row: &Value) -> Value {
    json!([
        row["id"],
        row["project_id"],
        row["is_global"],
        row["memory_type"],
        row["content"],
        row["rationale"],
    ])
}

pub(super) fn unconfigured() -> Value {
    json!({"success": false, "error": "Vector store or embedding function not configured"})
}

fn failed(total: usize) -> Value {
    json!({"success": false, "total_memories": total, "error": "Embedding reindex failed"})
}
