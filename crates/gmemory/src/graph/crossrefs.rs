use std::collections::HashSet;

use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    mcp::surface::class,
    model::normalize_timestamps,
    store::{ListFilter, MemoryStore, Result, StoreError, Visibility, decode},
};

pub(crate) async fn memory_graph(
    store: &MemoryStore,
    project_id: Option<&str>,
    limit: i64,
) -> Result<Value> {
    let mut page = store
        .list(ListFilter {
            project_id,
            memory_type: None,
            limit,
            offset: 0,
            visibility: Visibility::Active,
        })
        .await?;
    let memories = page["memories"].take();
    let selected: HashSet<&str> = memories
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|record| record["id"].as_str())
        .collect();
    let mut crossrefs = Vec::new();
    if !selected.is_empty() {
        let connection = store.pool().get().await?;
        let rows = connection
            .query(
                "SELECT jsonb_build_object('source_id', x.source_id, 'target_id', x.target_id,
                       'similarity', x.similarity, 'created_at', x.created_at)::text AS record
             FROM (
               SELECT DISTINCT c.source_id, c.target_id, c.similarity, c.created_at
               FROM memory_crossrefs c
               JOIN memories source ON source.id = c.source_id
               JOIN memories target ON target.id = c.target_id
               WHERE ($1::text IS NULL OR source.project_id = $1::text::uuid OR source.is_global)
                 AND ($1::text IS NULL OR target.project_id = $1::text::uuid OR target.is_global)
               ORDER BY c.similarity DESC LIMIT $2
             ) x ORDER BY x.similarity DESC",
                &[&project_id, &(limit * 10)],
            )
            .await?;
        for row in &rows {
            let mut edge = decode(row, "record")?;
            if ["source_id", "target_id"]
                .iter()
                .all(|key| edge[*key].as_str().is_some_and(|id| selected.contains(id)))
            {
                normalize_timestamps(&mut edge)?;
                crossrefs.push(edge);
            }
        }
    }
    Ok(json!({"memories": memories, "crossrefs": crossrefs}))
}

pub(super) async fn related(
    store: &MemoryStore,
    project_id: &str,
    reference: &str,
    limit: i64,
    min_similarity: f64,
) -> Value {
    related_in(store, Some(project_id), reference, limit, min_similarity).await
}

/// Related memories visible to `project_id` plus global rows. No project reads every
/// project, as Python's `get_related` does (crossref.py:264).
pub(crate) async fn related_in(
    store: &MemoryStore,
    project_id: Option<&str>,
    reference: &str,
    limit: i64,
    min_similarity: f64,
) -> Value {
    match related_result(store, project_id, reference, limit, min_similarity).await {
        Ok(result) => result,
        Err(error) => {
            tracing::warn!(error_class = class(&error), "Related memory read failed");
            let public = match error {
                StoreError::TimestampOutOfRange(message) => message,
                _ => "Related memory lookup failed",
            };
            json!({"success": false, "error": public})
        }
    }
}

async fn related_result(
    store: &MemoryStore,
    project_id: Option<&str>,
    reference: &str,
    limit: i64,
    min_similarity: f64,
) -> Result<Value> {
    let exact = Uuid::parse_str(reference).ok().map(|uuid| uuid.to_string());
    let needle = exact.as_deref().unwrap_or(reference);
    let connection = store.pool().get().await?;
    let rows = connection
        .query(
            "SELECT id::text, created_at::text FROM memories
         WHERE ($1::text IS NULL OR project_id = $1::text::uuid OR is_global)
           AND (CASE WHEN $3 THEN id = $2::text::uuid ELSE starts_with(id::text, $2) END)
         LIMIT 5",
            &[&project_id, &needle, &exact.is_some()],
        )
        .await?;
    let mut ids = Vec::with_capacity(rows.len());
    for row in &rows {
        check_infinite_timestamp(row.try_get(1)?)?;
        ids.push(row.try_get::<_, String>(0)?);
    }
    let id = match ids.as_slice() {
        [] => {
            return Ok(json!({"success": false, "error": format!("Memory {reference} not found")}));
        }
        [id] => id,
        _ => {
            let candidates = ids.join(", ");
            // A matching prefix consists solely of UUID characters (or is empty).
            return Ok(json!({"success": false, "error": format!(
                "Memory reference '{reference}' is ambiguous; candidates: {candidates}"
            )}));
        }
    };
    if limit < 0 {
        return Ok(json!({"success": false, "error": "LIMIT must not be negative"}));
    }
    let rows = connection
        .query(
            "WITH candidates AS (
             SELECT CASE WHEN c.source_id = $1::text::uuid THEN c.target_id
                         ELSE c.source_id END AS id, c.similarity
             FROM memory_crossrefs c
             JOIN memories source ON source.id = c.source_id
             JOIN memories target ON target.id = c.target_id
             WHERE (source.id = $1::text::uuid OR target.id = $1::text::uuid)
               AND source.deleted_at IS NULL AND target.deleted_at IS NULL
               AND c.similarity >= $3::float8
             ORDER BY c.similarity DESC LIMIT $4
         )
         SELECT jsonb_build_object('id', m.id, 'content', m.content, 'type', m.memory_type,
                    'created_at', m.created_at, 'tags', COALESCE(m.tags, '[]'::jsonb),
                    'similarity', c.similarity
                )::text AS record
         FROM candidates c JOIN memories m ON m.id = c.id
         WHERE ($2::text IS NULL OR m.project_id = $2::text::uuid OR m.is_global)
         ORDER BY c.similarity DESC",
            &[id, &project_id, &min_similarity, &limit],
        )
        .await?;
    let mut related = Vec::with_capacity(rows.len());
    for row in &rows {
        let mut record = decode(row, "record")?;
        if let Some(timestamp) = record["created_at"].as_str() {
            check_infinite_timestamp(timestamp)?;
        }
        normalize_timestamps(&mut record)?;
        related.push(record);
    }
    Ok(json!({"success": true, "memory_id": id, "count": related.len(), "related": related}))
}

fn check_infinite_timestamp(value: &str) -> Result<()> {
    let message = match value {
        "infinity" => "timestamp too large (after year 10K): 'infinity'",
        "-infinity" => "timestamp too small (before year 1): '-infinity'",
        _ => return Ok(()),
    };
    Err(StoreError::TimestampOutOfRange(message))
}
