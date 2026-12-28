use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use chrono::{DateTime, Duration, Utc};
use gobby_core::{
    embedding_generation::EmbeddingGenerationError,
    family::{FamilyContext, LeaseState},
    postgres_pool::{Pool, PoolError, TransactionError},
    search::sanitize_pg_search_query,
    session_variables::SessionVariableError,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_postgres::Row;
use uuid::Uuid;

use crate::{config::SearchSettings, graph::GraphReader, model::normalize_timestamps};

pub(crate) type Result<T> = std::result::Result<T, StoreError>;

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
    #[error("{0}")]
    TimestampOutOfRange(&'static str),
    #[error("memory embedding failed")]
    Embedding,
    #[error("memory embedding dimension is invalid")]
    InvalidEmbeddingDimension,
    #[error("memory transaction failed: {0}")]
    Transaction(#[from] TransactionError),
    #[error("memory projection state failed: {0}")]
    Generation(#[from] EmbeddingGenerationError),
    #[error("memory projection failed: {0}")]
    Projection(&'static str),
    #[error("memory session record failed: {0}")]
    Variables(#[from] SessionVariableError),
    #[error("memory not found")]
    NotFound,
    #[error("{0}")]
    RestoreScope(&'static str),
    /// A write rule refused the values. The message is safe to return to the caller.
    #[error("memory write rejected")]
    Rejected(String),
}

const PROJECT_VISIBLE: &str =
    "($1::text IS NULL OR m.project_id = $1::text::uuid OR m.is_global IS TRUE)";

pub(crate) enum MemoryLookup {
    Found(Value),
    Missing,
    Ambiguous(Vec<String>),
}

pub(crate) const RECORD: &str = "jsonb_build_object(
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
    pub(crate) fn as_str(self) -> &'static str {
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
    context: FamilyContext,
    compare: AtomicBool,
    pub(crate) graph_reader: GraphReader,
}

impl MemoryStore {
    pub(crate) fn new(pool: Arc<Pool>, context: FamilyContext) -> Self {
        Self {
            pool,
            context,
            compare: AtomicBool::new(false),
            graph_reader: GraphReader::default(),
        }
    }

    pub(crate) fn pool(&self) -> &Pool {
        &self.pool
    }

    pub(crate) fn family_context(&self) -> &FamilyContext {
        &self.context
    }

    pub(crate) fn lease_state(&self) -> Option<LeaseState> {
        self.context.lease_state()
    }

    pub(crate) fn shared_pool(&self) -> Arc<Pool> {
        Arc::clone(&self.pool)
    }

    /// The daemon's shared text-generation service, when serve registered one.
    pub(crate) fn text_generation(&self) -> Option<Arc<gobby_ai::llm::TextGenerationService>> {
        crate::serve_handles::text_generation(&self.context)
    }

    /// The embedding serving slot, when serve registered one.
    pub(crate) fn serving_slot(
        &self,
    ) -> Option<Arc<gobby_core::embedding_generation::EmbeddingServingSlot>> {
        crate::serve_handles::serving_slot(&self.context)
    }

    /// Write mark-due for the row a write just stored, read before projection changes the
    /// record, when the family carries a handle. A record that cannot name its anchor and
    /// scope wakes nothing.
    pub(crate) fn mark_due_wake(
        &self,
        record: &Value,
        outcome: Option<crate::mark_due::Outcome>,
    ) -> Option<crate::mark_due::Scheduled> {
        let handle = self.context.extension::<crate::mark_due::MarkDue>()?;
        let wake = crate::mark_due::Wake::from_record(record, outcome?)?;
        Some(crate::mark_due::Scheduled { handle, wake })
    }

    /// Whether the memory exists and, with an owner, belongs to it.
    pub(crate) async fn is_owned_by(&self, id: Uuid, owner: Option<Uuid>) -> Result<bool> {
        let row = self
            .pool
            .get()
            .await?
            .query_opt(
                "SELECT 1 FROM memories WHERE id = $1 AND ($2::uuid IS NULL OR project_id = $2)",
                &[&id, &owner],
            )
            .await?;
        Ok(row.is_some())
    }

    pub(crate) fn settings(&self) -> SearchSettings {
        SearchSettings::from_epoch(self.context.config_epoch())
    }

    pub(crate) fn graph_limits(&self) -> (i64, i64) {
        let epoch = self.context.config_epoch();
        let ceiling = |key, default| {
            epoch
                .active_values
                .get(key)
                .and_then(Value::as_i64)
                .filter(|value| *value > 0)
                .unwrap_or(default)
        };
        (
            ceiling("ui.knowledge_graph_limit", 500),
            ceiling("ui.knowledge_graph_relationship_limit", 2000),
        )
    }

    pub(crate) fn set_compare(&self, compare: bool) {
        self.compare.store(compare, Ordering::Release);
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
            .as_ref()
            .map(decode_record)
            .transpose()
    }

    pub(crate) async fn get_live_reference(
        &self,
        reference: &str,
        project_id: Option<&str>,
    ) -> Result<MemoryLookup> {
        let connection = self.pool.get().await?;
        // Keep PostgreSQL's full UUID input grammar and its indexed equality lookup.
        // Only a unique visible match needs the record body.
        let sql = format!(
            "WITH input_id AS (
                 SELECT (CASE WHEN pg_input_is_valid($2::text, 'uuid') THEN $2::text END)::uuid AS id
             ), matches AS (
                 SELECT m.id FROM memories AS m
                 WHERE {PROJECT_VISIBLE} AND m.deleted_at IS NULL
                   AND m.id = (SELECT id FROM input_id)
                 UNION ALL
                 SELECT m.id FROM memories AS m
                 WHERE {PROJECT_VISIBLE} AND m.deleted_at IS NULL
                   AND (SELECT id FROM input_id) IS NULL AND starts_with(m.id::text, $2)
                 ORDER BY id LIMIT 5
             )
             SELECT matches.id::text AS id,
                 CASE WHEN (SELECT count(*) FROM matches) = 1 THEN
                     (SELECT ({RECORD})::text FROM memories AS m WHERE m.id = matches.id)
                 END AS record
             FROM matches ORDER BY matches.id"
        );
        let rows = connection.query(&sql, &[&project_id, &reference]).await?;
        Ok(match rows.as_slice() {
            [] => MemoryLookup::Missing,
            [row] => MemoryLookup::Found(decode_record(row)?),
            _ => MemoryLookup::Ambiguous(
                rows.iter()
                    .map(|row| row.try_get("id"))
                    .collect::<std::result::Result<_, _>>()?,
            ),
        })
    }

    pub(crate) async fn list(&self, filter: ListFilter<'_>) -> Result<Value> {
        self.list_with_tags(filter, &[], &[], &[]).await
    }

    pub(crate) async fn list_with_tags(
        &self,
        filter: ListFilter<'_>,
        tags_all: &[String],
        tags_any: &[String],
        tags_none: &[String],
    ) -> Result<Value> {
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
                   AND COALESCE(m.tags, '[]'::jsonb) ?& $5::text[]
                   AND (cardinality($6::text[]) = 0 OR COALESCE(m.tags, '[]'::jsonb) ?| $6)
                   AND NOT (COALESCE(m.tags, '[]'::jsonb) ?| $7::text[])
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
            .query_one(
                &sql,
                &[
                    &filter.project_id,
                    &memory_type,
                    &limit,
                    &offset,
                    &tags_all,
                    &tags_any,
                    &tags_none,
                ],
            )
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
        let mut result = json!({
            "total_count": total,
            "by_type": by_type,
            "recent_count": recent,
            "project_id": project_id,
        });
        drop(connection);
        self.add_vector_count(&mut result, total > 0).await;
        Ok(result)
    }

    /// The MCP statistics contract materializes the same records as list before counting.
    pub(crate) async fn stats_for_mcp(&self, project_id: Option<&str>) -> Result<Value> {
        let mut listed = self
            .list(ListFilter {
                project_id,
                memory_type: None,
                limit: 10000,
                offset: 0,
                visibility: Visibility::Active,
            })
            .await?;
        let records: Vec<Value> = serde_json::from_value(listed["memories"].take())?;
        let cutoff = Utc::now() - Duration::hours(24);
        let mut by_type = serde_json::Map::new();
        let mut recent = 0usize;
        for row in &records {
            let memory_type: String = serde_json::from_value(row["memory_type"].clone())?;
            let count = by_type.entry(memory_type).or_insert(json!(0));
            *count = json!(count.as_u64().unwrap_or_default() + 1);
            let created_at =
                DateTime::parse_from_rfc3339(row["created_at"].as_str().unwrap_or_default())?;
            recent += usize::from(created_at > cutoff);
        }
        let mut result = json!({
            "total_count": records.len(),
            "by_type": by_type,
            "recent_count": recent,
            "project_id": project_id,
        });
        self.add_vector_count(&mut result, !records.is_empty())
            .await;
        Ok(result)
    }

    async fn add_vector_count(&self, result: &mut Value, nonempty: bool) {
        let mut settings = self.settings();
        if nonempty && settings.has_vector_store() {
            let mut vector_count = json!(-1);
            if let Some(vector) = settings.vector(self.pool()).await
                && let Ok(Ok(count)) = tokio::task::spawn_blocking(move || {
                    gobby_core::qdrant::exact_point_count(&vector.qdrant, &vector.collection)
                })
                .await
            {
                vector_count = json!(count);
            }
            result["vector_count"] = vector_count;
        }
    }

    pub(crate) async fn keyword(
        &self,
        query: &str,
        project_id: Option<&str>,
        include_global: bool,
        limit: usize,
    ) -> Result<Vec<(String, f64)>> {
        let query = sanitize_pg_search_query(query);
        if query.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let scope = search_scope(include_global);
        let sql = format!(
            "SELECT m.id::text AS id, pdb.score(m.id)::double precision AS score
             FROM memories AS m
             WHERE (m.content @@@ $2::text OR m.tags_text @@@ $2::text)
               AND m.deleted_at IS NULL AND {scope}
             ORDER BY pdb.score(m.id) DESC, m.id ASC LIMIT $3"
        );
        let mut connection = self.pool.get().await?;
        let transaction = connection.transaction().await?;
        transaction
            .batch_execute("SET LOCAL max_parallel_workers_per_gather = 0")
            .await?;
        let rows = match transaction
            .query(&sql, &[&project_id, &query, &limit])
            .await
        {
            Ok(rows) => rows,
            Err(error)
                if error.as_db_error().is_some_and(|error| {
                    error
                        .message()
                        .to_ascii_lowercase()
                        .contains("could not parse query string")
                }) =>
            {
                transaction.rollback().await?;
                return Ok(Vec::new());
            }
            Err(error) => return Err(error.into()),
        };
        transaction.commit().await?;
        let mut results: Vec<(String, f64)> = rows
            .iter()
            .map(|row| Ok((row.try_get("id")?, row.try_get("score")?)))
            .collect::<Result<_>>()?;
        if let Some(top) = results
            .first()
            .map(|(_, score)| *score)
            .filter(|score| *score > 0.0)
        {
            for (_, score) in &mut results {
                *score /= top;
            }
        }
        Ok(results)
    }

    pub(crate) async fn search_records(
        &self,
        ids: &[String],
        project_id: Option<&str>,
        include_global: bool,
        memory_type: Option<MemoryType>,
    ) -> Result<Vec<Value>> {
        let ids: Vec<_> = ids
            .iter()
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let scope = search_scope(include_global);
        let sql = format!(
            "SELECT {RECORD}::text AS record FROM memories AS m
             WHERE {scope} AND m.deleted_at IS NULL AND m.id = ANY($2)
               AND ($3::text IS NULL OR m.memory_type = $3)"
        );
        let connection = self.pool.get().await?;
        let memory_type = memory_type.map(MemoryType::as_str);
        connection
            .query(&sql, &[&project_id, &ids, &memory_type])
            .await?
            .iter()
            .map(|row| {
                let mut record = decode(row, "record")?;
                normalize_timestamps(&mut record)?;
                Ok(record)
            })
            .collect()
    }

    /// Counts one direct fetch. Unlike `surface`, every call counts.
    pub(crate) async fn count_access(&self, id: Uuid) -> Result<()> {
        self.pool
            .transaction(None, async |tx| {
                let counted = tx
                    .execute(
                        "UPDATE memories
                         SET access_count = access_count + 1, last_accessed_at = now()
                         WHERE id = $1",
                        &[&id],
                    )
                    .await?;
                if counted == 0 {
                    return Err(StoreError::NotFound);
                }
                Ok(())
            })
            .await
    }

    pub(crate) async fn surface(&self, rows: &[Value], debounce: f64) -> Result<()> {
        let ids = rows
            .iter()
            .filter_map(|row| row["id"].as_str())
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect::<Vec<_>>();
        if ids.is_empty() {
            return Ok(());
        }
        const UPDATE: &str = "UPDATE memories
            SET surfaced_count = COALESCE(surfaced_count, 0) + 1, last_surfaced_at = now()
            WHERE id = $1 AND deleted_at IS NULL
              AND (last_surfaced_at IS NULL OR now() - last_surfaced_at >= make_interval(secs => $2))";
        if self.compare.load(Ordering::Acquire) {
            // Compare checks the same statements, then rolls back the batch even on success.
            enum Shadow {
                RollBack,
                Failed(TransactionError),
            }
            impl From<TransactionError> for Shadow {
                fn from(error: TransactionError) -> Self {
                    Self::Failed(error)
                }
            }
            let result = self
                .pool
                .fenced_transaction(None, async |tx| {
                    for id in ids {
                        tx.execute(UPDATE, &[&id, &debounce]).await?;
                    }
                    Err::<(), _>(Shadow::RollBack)
                })
                .await;
            if let Err(Shadow::Failed(error)) = result {
                return Err(error.into());
            }
        } else {
            for id in ids {
                let result = self
                    .pool
                    .fenced_transaction(None, async |tx| {
                        tx.execute(UPDATE, &[&id, &debounce]).await
                    })
                    .await;
                if let Err(error) = result {
                    if matches!(
                        error,
                        TransactionError::Stale(_) | TransactionError::Unfenced
                    ) {
                        return Err(error.into());
                    }
                    tracing::warn!("Memory surfaced statistics update failed");
                }
            }
        }
        Ok(())
    }
}

fn search_scope(include_global: bool) -> &'static str {
    if include_global {
        PROJECT_VISIBLE
    } else {
        "($1::text IS NULL OR (m.project_id = $1::text::uuid AND m.is_global IS NOT TRUE))"
    }
}

fn decode_record(row: &Row) -> Result<Value> {
    let mut record = decode(row, "record")?;
    normalize_timestamps(&mut record)?;
    Ok(record)
}

pub(crate) fn decode(row: &Row, column: &str) -> Result<Value> {
    Ok(serde_json::from_str(row.try_get(column)?)?)
}
