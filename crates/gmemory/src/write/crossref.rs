//! Similarity links between a memory and the memories visible from its scope.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

use gobby_core::{
    config::QdrantConfig,
    postgres_pool::DedicatedSession,
    qdrant::{self, SearchRequest},
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{policy::lock_key, projection::Snapshot};
use crate::{
    config::CrossrefSettings,
    store::{Result, StoreError},
};

const CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// The memories nearest to the embedding, scored again from their stored vectors when those can
/// be read. This blocks on HTTP.
pub(super) fn candidates(
    config: &QdrantConfig,
    collection: &str,
    snapshot: &Snapshot,
    embedding: Vec<f32>,
    settings: CrossrefSettings,
    deadline: Instant,
) -> Result<Vec<(Uuid, f64)>> {
    let filter = scope_filter(snapshot);
    let search = |vector: Vec<f32>| {
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(CALL_TIMEOUT);
        if timeout.is_zero() {
            return None;
        }
        let request = SearchRequest {
            vector,
            limit: settings.max_links + 1,
            filter: Some(filter.clone()),
        };
        qdrant::search_scores_with_timeout(config, collection, request, timeout).ok()
    };
    let found: Vec<(Uuid, f64)> = search(embedding)
        .ok_or(StoreError::Projection("cross-reference search failed"))?
        .into_iter()
        .filter_map(|(id, score)| Some((Uuid::parse_str(&id).ok()?, score)))
        .filter(|(id, _)| *id != snapshot.id)
        .collect();

    let ids: Vec<String> = found.iter().map(|(id, _)| id.to_string()).collect();
    let stored = || -> Option<BTreeMap<String, f64>> {
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .min(CALL_TIMEOUT);
        if timeout.is_zero() {
            return None;
        }
        let vectors = qdrant::retrieve_point_vectors(config, collection, &ids, timeout).ok()?;
        let source = snapshot.id.to_string();
        vectors
            .into_iter()
            .map(|(id, vector)| {
                let score = search(vector)?
                    .into_iter()
                    .find(|(other, _)| *other == source)
                    .map_or(0.0, |(_, score)| score);
                Some((id, score))
            })
            .collect()
    };
    Ok(match stored() {
        Some(scores) => found
            .into_iter()
            .map(|(id, _)| (id, scores.get(&id.to_string()).copied().unwrap_or(0.0)))
            .collect(),
        None => found,
    })
}

/// Replace the memory's outgoing links, inside the caller's transaction, after locking every
/// candidate and checking that it is still live, indexed and visible from the memory's scope.
pub(super) async fn replace(
    session: &DedicatedSession,
    snapshot: &Snapshot,
    candidates: &[(Uuid, f64)],
    settings: CrossrefSettings,
) -> Result<()> {
    let ids: BTreeSet<Uuid> = candidates
        .iter()
        .map(|(id, _)| *id)
        .chain([snapshot.id])
        .collect();
    let keys: BTreeSet<i64> = ids.iter().copied().map(lock_key).collect();
    for key in keys {
        session
            .query("SELECT pg_advisory_xact_lock($1)", &[&key])
            .await?;
    }
    let ids: Vec<Uuid> = ids.into_iter().collect();
    let linkable: BTreeSet<Uuid> = session
        .query(
            "SELECT id, deleted_at IS NULL AND NOT vector_needs_reindex
                        AND (is_global OR (NOT $2 AND project_id = $3)) AS linkable
             FROM memories WHERE id = ANY($1) ORDER BY id FOR SHARE",
            &[&ids, &snapshot.is_global, &snapshot.project_id],
        )
        .await?
        .iter()
        .filter(|row| row.get("linkable"))
        .map(|row| row.get("id"))
        .collect();

    session
        .query(
            "DELETE FROM memory_crossrefs WHERE source_id = $1",
            &[&snapshot.id],
        )
        .await?;
    let links = candidates
        .iter()
        .filter(|(id, score)| linkable.contains(id) && *score >= settings.threshold)
        .take(settings.max_links);
    for (id, score) in links {
        session
            .query(
                "INSERT INTO memory_crossrefs (source_id, target_id, similarity)
                 VALUES ($1, $2, $3::float8::real)
                 ON CONFLICT (source_id, target_id) DO UPDATE SET similarity = excluded.similarity",
                &[&snapshot.id, id, score],
            )
            .await?;
    }
    Ok(())
}

fn scope_filter(snapshot: &Snapshot) -> Value {
    let global = json!({"key": "is_global", "match": {"value": true}});
    if snapshot.is_global {
        json!({"must": [global]})
    } else {
        let project_id = snapshot.project_id.to_string();
        let project = json!({"key": "project_id", "match": {"value": project_id}});
        json!({"should": [project, global]})
    }
}
