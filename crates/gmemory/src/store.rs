use std::sync::Arc;

use gobby_core::postgres_pool::{Pool, PoolError};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_postgres::Row;

use crate::model::normalize_timestamps;

type Result<T> = std::result::Result<T, StoreError>;

#[derive(Debug, thiserror::Error)]
pub(crate) enum StoreError {
    #[error("memory database pool failed")]
    Pool(#[from] PoolError),
    #[error("memory query failed")]
    Postgres(#[from] tokio_postgres::Error),
    #[error("memory query returned invalid JSON")]
    Json(#[from] serde_json::Error),
    #[error("memory query returned an invalid timestamp")]
    Timestamp(#[from] chrono::ParseError),
}

const PROJECT_VISIBLE: &str =
    "($1::text IS NULL OR m.project_id = $1::text::uuid OR m.is_global IS TRUE)";

const RECORD: &str = "jsonb_build_object(
    'id', m.id, 'memory_type', m.memory_type, 'content', m.content,
    'created_at', m.created_at, 'updated_at', m.updated_at,
    'project_id', m.project_id, 'is_global', m.is_global,
    'source_type', CASE WHEN m.source_type = 'user' THEN 'user' ELSE 'agent' END,
    'source_session_id', m.source_session_id, 'rationale', m.rationale,
    'source_task_id', m.source_task_id, 'created_by_agent', m.created_by_agent,
    'access_count', m.access_count, 'last_accessed_at', m.last_accessed_at,
    'surfaced_count', COALESCE(m.surfaced_count, 0),
    'last_surfaced_at', m.last_surfaced_at,
    'graph_processed', COALESCE(m.graph_processed, false),
    'graph_attempts', m.graph_attempts, 'graph_status', m.graph_status,
    'vector_needs_reindex', m.vector_needs_reindex, 'tags', COALESCE(m.tags, '[]'::jsonb),
    'deleted_at', m.deleted_at, 'dream_action', m.dream_action,
    'last_dreamed_at', m.last_dreamed_at, 'dream_due_version', m.dream_due_version
)";

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Visibility {
    #[default]
    Active,
    Hidden,
    All,
}

impl Visibility {
    fn predicate(self) -> &'static str {
        match self {
            Self::Active => "m.deleted_at IS NULL",
            Self::Hidden => "m.deleted_at IS NOT NULL",
            Self::All => "TRUE",
        }
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum MemoryType {
    Fact,
    Preference,
    Pattern,
    Context,
}

impl MemoryType {
    fn as_str(self) -> &'static str {
        match self {
            Self::Fact => "fact",
            Self::Preference => "preference",
            Self::Pattern => "pattern",
            Self::Context => "context",
        }
    }
}

pub(crate) struct ListFilter<'a> {
    pub project_id: Option<&'a str>,
    pub memory_type: Option<MemoryType>,
    pub limit: i64,
    pub offset: i64,
    pub visibility: Visibility,
}

pub(crate) struct MemoryStore {
    pool: Arc<Pool>,
}

impl MemoryStore {
    pub(crate) fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }

    pub(crate) async fn get(&self, id: &str, project_id: Option<&str>) -> Result<Option<Value>> {
        let connection = self.pool.get().await?;
        let sql = format!(
            "SELECT ({RECORD})::text AS record FROM memories AS m
             WHERE {PROJECT_VISIBLE} AND m.id = $2::text::uuid AND m.deleted_at IS NULL"
        );
        connection
            .query_opt(&sql, &[&project_id, &id])
            .await?
            .map(|row| {
                let mut record = decode(&row, "record")?;
                normalize_timestamps(&mut record)?;
                Ok(record)
            })
            .transpose()
    }

    pub(crate) async fn list(&self, filter: ListFilter<'_>) -> Result<Value> {
        let connection = self.pool.get().await?;
        let visibility = filter.visibility.predicate();
        let memory_type = filter.memory_type.map(MemoryType::as_str);
        let limit = filter.limit.max(0);
        // Python skips the page query when the caller asks for no rows.
        let offset = if limit == 0 { 0 } else { filter.offset };
        let sql = format!(
            "WITH filtered AS NOT MATERIALIZED (
                 SELECT m.* FROM memories AS m
                 WHERE {PROJECT_VISIBLE} AND {visibility}
                   AND ($2::text IS NULL OR m.memory_type = $2)
             ), page AS (
                 SELECT {RECORD} AS record, m.is_global, m.updated_at
                 FROM filtered AS m ORDER BY m.is_global, m.updated_at DESC
                 LIMIT $3 OFFSET $4
             )
             SELECT COALESCE(
                        (SELECT jsonb_agg(page.record ORDER BY page.is_global, page.updated_at DESC)
                         FROM page), '[]'::jsonb
                    )::text AS records,
                    (SELECT count(*) FROM filtered) AS total"
        );
        let row = connection
            .query_one(&sql, &[&filter.project_id, &memory_type, &limit, &offset])
            .await?;
        let mut records: Vec<Value> = serde_json::from_str(row.try_get("records")?)?;
        for record in &mut records {
            normalize_timestamps(record)?;
        }
        let total: i64 = row.try_get("total")?;
        Ok(json!({"memories": records, "total_memories": total}))
    }

    pub(crate) async fn stats(&self, project_id: Option<&str>) -> Result<Value> {
        let connection = self.pool.get().await?;
        let sql = format!(
            "WITH recent_page AS (
                 SELECT m.memory_type, m.created_at FROM memories AS m
                 WHERE {PROJECT_VISIBLE} AND m.deleted_at IS NULL
                 ORDER BY m.is_global, m.updated_at DESC LIMIT 10000
             ), grouped AS (
                 SELECT memory_type, count(*) AS total,
                        count(*) FILTER (WHERE created_at > now() - interval '24 hours') AS recent
                 FROM recent_page GROUP BY memory_type
             )
             SELECT COALESCE(jsonb_object_agg(memory_type, total), '{{}}'::jsonb)::text AS by_type,
                    COALESCE(sum(total), 0)::bigint AS total,
                    COALESCE(sum(recent), 0)::bigint AS recent
             FROM grouped"
        );
        let row = connection.query_one(&sql, &[&project_id]).await?;
        let by_type = decode(&row, "by_type")?;
        let total: i64 = row.try_get("total")?;
        let recent: i64 = row.try_get("recent")?;
        Ok(json!({
            "total_count": total,
            "by_type": by_type,
            "recent_count": recent,
            "project_id": project_id,
        }))
    }
}

fn decode(row: &Row, column: &str) -> Result<Value> {
    Ok(serde_json::from_str(row.try_get(column)?)?)
}
