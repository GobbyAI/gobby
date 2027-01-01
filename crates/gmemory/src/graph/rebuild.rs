use std::{collections::HashMap, sync::Arc};

use futures_util::{StreamExt, stream};
use gobby_core::{
    embedding_generation::ServingGeneration,
    postgres_pool::{DedicatedSession, FenceCapture, Pool, Transaction},
    project_fence::ProjectWriteFence,
};
use serde_json::{Map, Value, json};
use tokio::sync::OwnedMutexGuard;
use uuid::Uuid;

#[cfg(test)]
#[path = "rebuild/fence_tests.rs"]
mod fence_tests;

use super::{GraphClearMode, Maintenance, jobs::Reservation, orphans};
use crate::{
    config::{GraphRead, SearchSettings},
    graph::{
        code_linker::{find_links, write_links},
        densify::{Cooccurrence, memory_pairs},
        extraction::{ExtractionError, Extractor, GraphPrompts, Relation},
        prompts::PromptError,
        writer::{self, GraphScope, GraphUpdate, Vectors},
    },
    store::{MemoryStore, Result, StoreError},
};

const LIMIT: i64 = 100_000;
const STORAGE_ERROR: &str = "Knowledge graph storage unavailable";

#[derive(Clone, Copy)]
enum Status {
    Success,
    NoEntities,
    Partial,
    Retryable,
    Deterministic,
}

impl Status {
    const ALL: [Self; 5] = [
        Self::Success,
        Self::NoEntities,
        Self::Partial,
        Self::Retryable,
        Self::Deterministic,
    ];

    fn key(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::NoEntities => "noop_no_entities",
            Self::Partial => "partial_failure",
            Self::Retryable => "retryable_failure",
            Self::Deterministic => "deterministic_failure",
        }
    }

    fn completed(self) -> bool {
        matches!(self, Self::Success | Self::NoEntities)
    }
}

struct Outcome {
    status: Status,
    errors: Vec<String>,
}

impl Outcome {
    fn failure(status: Status, error: impl Into<String>) -> Self {
        Self {
            status,
            errors: vec![error.into()],
        }
    }
}

#[derive(Clone)]
struct Memory {
    id: Uuid,
    owner: Uuid,
    global: bool,
    content: String,
    revision: String,
}

impl Memory {
    fn from_row(row: tokio_postgres::Row) -> Result<Self> {
        Ok(Self {
            id: row.try_get(0)?,
            owner: row.try_get(1)?,
            global: row.try_get(2)?,
            content: row.try_get(3)?,
            revision: row.try_get(4)?,
        })
    }
}

pub(super) struct GraphRun {
    config: GraphRead,
    generation: Extractor,
    values: Arc<Map<String, Value>>,
    selection: Selection,
}

/// Which memories one rebuild marks pending and extracts.
#[derive(Clone, Copy)]
enum Selection {
    /// The default capped selector for other callers.
    Capped,
    /// The HTTP rebuild uses owned rows for a project and active rows across all projects.
    Http,
    /// Python's tool rebuild with its signed `limit` (rebuild.py:224-228).
    Tool(i64),
}

impl Selection {
    fn candidates(self) -> (&'static str, i64) {
        match self {
            Self::Capped => (
                "SELECT id FROM memories WHERE deleted_at IS NULL
                   AND ($1::uuid IS NULL OR project_id = $1 OR is_global IS TRUE)
                 ORDER BY created_at DESC, id LIMIT $2",
                LIMIT,
            ),
            Self::Http => (
                "SELECT id, is_global, updated_at FROM memories WHERE deleted_at IS NULL
                   AND ($1::uuid IS NULL OR project_id = $1)
                 ORDER BY is_global, updated_at DESC, id LIMIT $2",
                LIMIT,
            ),
            // Python lists active memories in `is_global, updated_at DESC` order
            // (memories_query.py:87); `id` settles its unordered ties. A project
            // reads only its own memories and slices `[:limit]`, so a negative
            // limit drops that many from the end; all projects read `LIMIT`, so
            // a negative limit reads none (rebuild.py:225-228, memories_query.py:71).
            Self::Tool(limit) => (
                "SELECT id FROM (
                   SELECT id, row_number() OVER (ORDER BY is_global, updated_at DESC, id) AS n,
                          count(*) OVER () AS total
                   FROM memories WHERE deleted_at IS NULL AND ($1::uuid IS NULL OR project_id = $1)
                 ) ranked
                 WHERE n <= CASE WHEN $1::uuid IS NULL OR $2::bigint >= 0 THEN $2::bigint ELSE total + $2::bigint END",
                limit,
            ),
        }
    }
}

impl GraphRun {
    pub(super) fn for_http(mut self) -> Self {
        self.selection = Selection::Http;
        self
    }
}

impl Maintenance {
    pub(super) async fn run_queue(self: &Arc<Self>) -> std::result::Result<usize, PromptError> {
        if self.jobs.coalesced().is_some() {
            return Ok(0);
        }
        let Some(run) = self.prepare_graph().await? else {
            return Ok(0);
        };
        let limit = run
            .values
            .get("knowledge_graph_queue.batch_size")
            .and_then(Value::as_i64)
            .unwrap_or(20)
            .max(1);
        let candidates = {
            let db = self.store.pool().get().await.map_err(StoreError::from)?;
            db.query("SELECT id FROM memories WHERE graph_processed IS FALSE AND graph_status = 'pending'
                AND deleted_at IS NULL ORDER BY created_at, id LIMIT $1", &[&limit]).await.map_err(StoreError::from)?
        };
        let mut processed = 0;
        for row in candidates {
            let Ok(guard) = Arc::clone(&self.graph_exclusion).try_lock_owned() else {
                break;
            };
            if self.jobs.coalesced().is_some() {
                break;
            }
            let id: Uuid = row.try_get(0).map_err(StoreError::from)?;
            let memory = {
                let db = self.store.pool().get().await.map_err(StoreError::from)?;
                db.query_opt("SELECT id, project_id, is_global, content, updated_at::text FROM memories
                    WHERE id = $1 AND graph_processed IS FALSE AND graph_status = 'pending' AND deleted_at IS NULL", &[&id])
                    .await.map_err(StoreError::from)?.map(Memory::from_row).transpose()?
            };
            if let Some(memory) = memory {
                let outcome = self
                    .process_memory(&run, &memory, Arc::new(guard))
                    .await
                    .inspect_err(|error| {
                        tracing::warn!(
                            memory_id = %id,
                            error_class = crate::mcp::surface::class(error),
                            "Graph queue entry failed"
                        );
                    })?;
                if outcome.status.completed() {
                    processed += 1;
                } else {
                    // The text after a colon may come from a store or a prompt.
                    let mut classes: Vec<_> = outcome
                        .errors
                        .iter()
                        .filter_map(|error| error.split(':').next())
                        .collect();
                    classes.dedup();
                    tracing::warn!(
                        memory_id = %id,
                        status = outcome.status.key(),
                        error_class = classes.join(", "),
                        "Graph queue entry failed"
                    );
                }
            }
        }
        Ok(processed)
    }

    /// Whether a rebuild of `project` selects any memory. Only `globals` counts the global
    /// memories of other projects.
    pub(super) async fn has_graph_memories(
        &self,
        project: Option<Uuid>,
        globals: bool,
    ) -> Result<bool> {
        let db = self.store.pool().get().await?;
        let row = db
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM memories WHERE deleted_at IS NULL
            AND ($1::uuid IS NULL OR project_id = $1 OR ($2 AND is_global IS TRUE)))",
                &[&project, &globals],
            )
            .await?;
        Ok(row.try_get(0)?)
    }

    pub(super) async fn densify_tool(self: &Arc<Self>, arguments: &Value) -> Value {
        let Some(graph) = self.store.settings().graph_store() else {
            return json!({"success": false, "error": "Knowledge graph service not available"});
        };
        let project = match arguments["project_id"].as_str() {
            Some(project) => match self.project(project).await {
                Ok(project) => Some(project),
                Err(_) => return json!({"success": false, "error": "Project not found"}),
            },
            None => None,
        };
        let values = self.context.config_epoch().active_values;
        let weighted = arguments["weighted"].as_bool().unwrap_or_else(|| {
            values
                .get("memory.graph_edge_weighting")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        });
        let settings = cooccurrence_settings(&values, weighted);
        let Ok(graph) = graph.resolve(&self.context).await else {
            return json!({"success": false, "error": "Knowledge graph densify failed"});
        };
        let guard = Arc::clone(&self.graph_exclusion).lock_owned().await;
        let result = writer::graph_operation(graph, move |client| {
            let _guard = guard;
            settings.densify(client, project)
        })
        .await;
        match result {
            Ok(result) => json!({"success": true, "result": result}),
            Err(error) => {
                tracing::warn!(
                    error_class = crate::mcp::surface::class(&error),
                    "Knowledge graph densification failed"
                );
                json!({"success": false, "error": "Knowledge graph densify failed"})
            }
        }
    }

    pub(super) async fn clear_graph_exclusive(
        self: &Arc<Self>,
        config: GraphRead,
        project: Option<Uuid>,
        mode: GraphClearMode,
    ) -> Result<(Option<Value>, u64)> {
        let guard = Arc::clone(&self.graph_exclusion).lock_owned().await;
        let service = Arc::clone(self);
        tokio::spawn(FenceCapture::carry(async move {
            let _guard = guard;
            service.clear_graph(config, project, mode).await
        }))
        .await
        .map_err(|_| StoreError::Projection("Knowledge graph clear task failed"))?
    }

    pub(super) async fn reembed_entities(self: &Arc<Self>) -> Result<usize> {
        let Some(graph) = self.store.settings().graph_store() else {
            return Ok(0);
        };
        let graph = graph.resolve(&self.context).await?;
        let guard = Arc::clone(&self.graph_exclusion).lock_owned().await;
        let service = Arc::clone(self);
        tokio::spawn(FenceCapture::carry(async move {
            let _guard = guard;
            ProjectWriteFence::new(service.store.shared_pool())
                .global_writer(async {
                    let Some(generation) = serving_generation(&service.store)? else {
                        return Ok(0);
                    };
                    let dim = generation.binding.dim;
                    let stale = writer::graph_operation(graph.clone(), move |client| {
                        writer::query(
                            client,
                            "MATCH (e:_Entity) WHERE e.name IS NOT NULL AND
                        (e.embedding_dim IS NULL OR e.embedding_dim <> $dim)
                        RETURN e.entity_key AS key, e.name AS name ORDER BY key",
                            &json!({"dim": dim}),
                        )
                    })
                    .await?;
                    let mut vectors = Vectors::new();
                    for entity in stale {
                        let (Some(key), Some(name)) =
                            (entity["key"].as_str(), entity["name"].as_str())
                        else {
                            continue;
                        };
                        let vector =
                            writer::embedding(&generation.binding, name.to_owned()).await?;
                        vectors.insert(key.to_owned(), vector);
                    }
                    orphans::ensure_authority(service.store.pool()).await?;
                    writer::graph_operation(graph, move |client| {
                        generation.lease.assert_serving()?;
                        if !vectors.is_empty() {
                            writer::drop_vector_index(client)?;
                        }
                        let rebuild = vectors
                            .iter()
                            .try_for_each(|(key, vector)| writer::set_vector(client, key, vector));
                        let index = writer::ensure_vector_index(client, dim);
                        rebuild.and(index)?;
                        Ok(vectors.len())
                    })
                    .await
                })
                .await
                .map_err(|_| StoreError::Projection("Graph vector repair admission failed"))?
        }))
        .await
        .map_err(|_| StoreError::Projection("Graph vector repair task failed"))?
    }

    pub(super) async fn prepare_graph(&self) -> std::result::Result<Option<GraphRun>, PromptError> {
        let epoch = self.context.config_epoch();
        let Some(config) = SearchSettings::from_epoch(epoch.clone()).graph_store() else {
            return Ok(None);
        };
        let config = config.resolve(&self.context).await?;
        self.prepare_graph_run(config, epoch.active_values)
            .await
            .map(Some)
    }

    pub(super) async fn prepare_graph_run(
        &self,
        config: GraphRead,
        values: Arc<Map<String, Value>>,
    ) -> std::result::Result<GraphRun, PromptError> {
        let prompts = GraphPrompts::load(&self.store).await?;
        let generation = Extractor::new(&self.store, &values, prompts);
        Ok(GraphRun {
            config,
            generation,
            values,
            selection: Selection::Capped,
        })
    }

    pub(super) async fn run_graph(
        self: &Arc<Self>,
        run: GraphRun,
        project: Option<Uuid>,
        reservation: Option<&Reservation>,
    ) -> Result<Value> {
        let guard = Arc::new(Arc::clone(&self.graph_exclusion).lock_owned().await);
        self.run_graph_locked(run, project, reservation, guard)
            .await
    }

    pub(super) async fn run_graph_tool(
        self: &Arc<Self>,
        project: Option<Uuid>,
        limit: Option<i64>,
    ) -> std::result::Result<Option<Value>, PromptError> {
        let epoch = self.context.config_epoch();
        let Some(config) = SearchSettings::from_epoch(epoch.clone()).graph_store() else {
            return Ok(None);
        };
        let selection = limit.map_or(Selection::Capped, Selection::Tool);
        let guard = Arc::new(Arc::clone(&self.graph_exclusion).lock_owned().await);
        // An empty selection needs neither an extractor nor pending graph writes.
        if !self.has_graph_selection(project, selection).await? {
            return Ok(Some(empty_run(None)));
        }
        let config = config.resolve(&self.context).await?;
        let mut run = self.prepare_graph_run(config, epoch.active_values).await?;
        run.selection = selection;
        let report = self.run_graph_locked(run, project, None, guard).await?;
        Ok(Some(report))
    }

    async fn has_graph_selection(
        &self,
        project: Option<Uuid>,
        selection: Selection,
    ) -> Result<bool> {
        let (candidates, limit) = selection.candidates();
        let statement = format!("SELECT EXISTS ({candidates})");
        let db = self.store.pool().get().await?;
        let row = db
            .query_one(statement.as_str(), &[&project, &limit])
            .await?;
        Ok(row.try_get(0)?)
    }

    async fn run_graph_locked(
        self: &Arc<Self>,
        run: GraphRun,
        project: Option<Uuid>,
        reservation: Option<&Reservation>,
        guard: Arc<OwnedMutexGuard<()>>,
    ) -> Result<Value> {
        let memories = self
            .pending_rebuild(project, run.selection, Arc::clone(&guard))
            .await?;
        let mut progress = Progress::new(memories.len());
        if let Some(reservation) = reservation {
            reservation.progress(&progress.snapshot());
        }
        let workers = run
            .values
            .get("memory.kg.max_rebuild_concurrency")
            .and_then(Value::as_u64)
            .unwrap_or(2)
            .max(1);
        let workers = usize::try_from(workers)
            .unwrap_or(usize::MAX)
            .min(memories.len().max(1));
        let mut results = stream::iter(memories)
            .map(|memory| {
                let guard = Arc::clone(&guard);
                let run = &run;
                async move {
                    let result = self.process_memory(run, &memory, guard).await;
                    (memory, result)
                }
            })
            .buffer_unordered(workers);
        while let Some((memory, result)) = results.next().await {
            progress.record(&memory, result?);
            if let Some(reservation) = reservation {
                reservation.progress(&progress.snapshot());
            }
        }
        Ok(progress.finish())
    }

    async fn pending_rebuild(
        self: &Arc<Self>,
        project: Option<Uuid>,
        selection: Selection,
        guard: Arc<OwnedMutexGuard<()>>,
    ) -> Result<Vec<Memory>> {
        let (candidates, limit) = selection.candidates();
        let update = "UPDATE memories m SET graph_processed = false, graph_status = 'pending', graph_attempts = 0
                      FROM candidates WHERE m.id = candidates.id AND m.deleted_at IS NULL";
        let returning = "RETURNING m.id, m.project_id, coalesce(m.is_global, false), m.content, m.updated_at::text";
        let statement = if matches!(selection, Selection::Http) {
            // Match the Python list order using the values captured before the update.
            format!(
                "WITH candidates AS MATERIALIZED ({candidates}), pending AS (
                   {update} AND ($1::uuid IS NULL OR m.project_id = $1) {returning}
                 )
                 SELECT pending.* FROM pending JOIN candidates USING (id)
                 ORDER BY candidates.is_global, candidates.updated_at DESC, candidates.id"
            )
        } else {
            format!("WITH candidates AS ({candidates}) {update} {returning}")
        };
        let service = Arc::clone(self);
        // Once pending writes begin, a dropped request must wait for their effects
        // before another operation may acquire this guard.
        tokio::spawn(FenceCapture::carry(async move {
            let _guard = guard;
            service
                .store
                .pool()
                .fenced_transaction(None, async |tx| {
                    tx.query(&statement, &[&project, &limit])
                        .await?
                        .into_iter()
                        .map(Memory::from_row)
                        .collect()
                })
                .await
        }))
        .await
        .map_err(|_| StoreError::Projection("Graph pending update failed"))?
    }

    async fn process_memory(
        self: &Arc<Self>,
        run: &GraphRun,
        memory: &Memory,
        guard: Arc<OwnedMutexGuard<()>>,
    ) -> Result<Outcome> {
        let pool = self.store.pool();
        let capture = FenceCapture::current_for(pool).unwrap_or_else(|| pool.capture_fence());
        let prepared = run.prepare_update(memory).await;
        let service = Arc::clone(self);
        let graph = run.config.clone();
        let values = Arc::clone(&run.values);
        let memory = memory.clone();
        tokio::spawn(capture.scope(async move {
            let _guard = guard;
            let fence = ProjectWriteFence::new(service.store.shared_pool());
            fence
                .writer_on_session((!memory.global).then_some(memory.owner), async |session| {
                    let pool = service.store.pool();
                    let Some((version, outcome)) = apply_locked(pool, session, &memory, async {
                        match prepared {
                            Prepared::Outcome(outcome) => outcome,
                            Prepared::Update(update, errors) => {
                                service.apply_update(graph, *update, errors, &values).await
                            }
                        }
                    })
                    .await?
                    else {
                        return Ok(changed());
                    };
                    let max = values
                        .get("knowledge_graph_queue.max_deterministic_attempts")
                        .and_then(Value::as_i64)
                        .unwrap_or(3)
                        .clamp(1, i64::from(i32::MAX)) as i32;
                    settle(pool, session, &memory, &version, outcome, max).await
                })
                .await
                .map_err(|_| StoreError::Projection("Graph writer admission failed"))?
        }))
        .await
        .map_err(|_| StoreError::Projection("Graph write task failed"))?
    }

    async fn apply_update(
        &self,
        graph: GraphRead,
        mut update: GraphUpdate,
        mut errors: Vec<String>,
        values: &Map<String, Value>,
    ) -> Outcome {
        let generation = match serving_generation(&self.store) {
            Ok(generation) => generation,
            Err(_) => {
                return Outcome::failure(
                    Status::Retryable,
                    "Memory embedding serving generation unavailable",
                );
            }
        };
        if let Some(generation) = &generation {
            for entity in &update.entities {
                match writer::embedding(&generation.binding, entity.name.clone()).await {
                    Ok(vector) => {
                        update.vectors.insert(entity.key.clone(), vector);
                    }
                    Err(_) => errors.push("set_embedding:Memory embedding failed".to_owned()),
                }
            }
        }
        let qdrant = (!update.scope.global)
            .then(|| self.store.settings().qdrant())
            .flatten();
        let prefix = values
            .get("databases.qdrant.collection_prefix")
            .and_then(Value::as_str)
            .unwrap_or("code_symbols_");
        let collection = format!("{prefix}{}", update.scope.project);
        let threshold = values
            .get("memory.code_link_min_score")
            .and_then(Value::as_f64)
            .unwrap_or(0.82);
        let materialize = values
            .get("memory.materialize_cooccurrence")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let cooccurrence = cooccurrence_settings(values, update.weighted);
        let result = writer::graph_operation(graph, move |client| {
            if let Some(generation) = &generation {
                generation.lease.assert_serving()?;
                if !update.vectors.is_empty() {
                    writer::ensure_vector_index(client, generation.binding.dim)?;
                }
            }
            if update.write(client, &mut errors).is_err() {
                errors.push(STORAGE_ERROR.to_owned());
                return Ok(Outcome {
                    status: Status::Partial,
                    errors,
                });
            }
            if materialize {
                let pairs = memory_pairs(update.entities.iter().map(|entity| entity.key.as_str()));
                if cooccurrence
                    .merge(client, update.scope, &pairs, Some(&update.vectors))
                    .is_err()
                {
                    errors.push("co_occurs:Graph write failed".to_owned());
                }
            }
            if let Some(qdrant) = qdrant {
                let links = find_links(&qdrant, &collection, threshold, &update.vectors);
                if write_links(client, update.scope, &links).is_err() {
                    tracing::warn!("Could not write graph code links");
                }
            }
            Ok(Outcome {
                status: if errors.is_empty() {
                    Status::Success
                } else {
                    Status::Partial
                },
                errors,
            })
        })
        .await;
        result.unwrap_or_else(|_| Outcome::failure(Status::Retryable, STORAGE_ERROR))
    }
}

/// The public text of an extraction failure: typed prompt validation and the fixed caller
/// texts as they are, and the stage's fixed reason for anything that may carry detail.
fn extraction_reason(error: &ExtractionError, stage: &str) -> String {
    match error {
        ExtractionError::Prompt(
            PromptError::Syntax { .. } | PromptError::Missing(_) | PromptError::Undefined(_),
        )
        | ExtractionError::Unavailable
        | ExtractionError::Rejected
        | ExtractionError::Type { .. } => error.to_string(),
        ExtractionError::Prompt(PromptError::Store(_))
        | ExtractionError::Generation
        | ExtractionError::Exhausted(_) => stage.to_owned(),
    }
}

enum Prepared {
    Outcome(Outcome),
    Update(Box<GraphUpdate>, Vec<String>),
}

impl GraphRun {
    async fn prepare_update(&self, memory: &Memory) -> Prepared {
        let raw = match self.generation.entities(&memory.content).await {
            Ok(entities) => entities,
            Err(error) => {
                let status = if error.transient() {
                    Status::Retryable
                } else {
                    Status::Deterministic
                };
                return Prepared::Outcome(Outcome::failure(
                    status,
                    extraction_reason(&error, "Graph extraction failed"),
                ));
            }
        };
        let scope = GraphScope::new(memory.owner, memory.global);
        let entities = writer::normalize_entities(scope, &raw);
        if entities.is_empty() {
            return Prepared::Outcome(Outcome {
                status: Status::NoEntities,
                errors: Vec::new(),
            });
        }
        let mut errors = Vec::new();
        let relations = match self.generation.relations(&memory.content, &raw).await {
            Ok(relations) => writer::normalize_relations(scope, &entities, relations),
            Err(error) => {
                errors.push(format!(
                    "relationship_extraction:{}",
                    extraction_reason(&error, "Relationship extraction failed")
                ));
                Vec::new()
            }
        };
        let keys = entities
            .iter()
            .map(|entity| entity.key.clone())
            .collect::<Vec<_>>();
        let existing = match writer::graph_operation(self.config.clone(), move |client| {
            writer::existing_relations(client, scope, &keys)
        })
        .await
        {
            Ok(existing) => existing,
            Err(error) => {
                errors.push(format!("relation_cleanup:{error}"));
                Vec::new()
            }
        };
        let mut outdated = Vec::new();
        if !existing.is_empty() {
            let names: HashMap<_, _> = entities
                .iter()
                .map(|entity| (entity.key.as_str(), entity.name.as_str()))
                .collect();
            let to_display = |key: &str| names.get(key).copied().unwrap_or_default().to_owned();
            let new: Vec<_> = relations
                .iter()
                .map(|r| Relation {
                    source: to_display(&r.source),
                    kind: r.kind.clone(),
                    destination: to_display(&r.destination),
                })
                .collect();
            let display: Vec<_> = existing
                .iter()
                .map(|relation| relation.display.clone())
                .collect();
            match self.generation.outdated(&display, &new).await {
                Ok(selected) => outdated.extend(
                    selected
                        .into_iter()
                        .map(|index| existing[index].stored.clone()),
                ),
                Err(error) => errors.push(format!("relation_cleanup:{error}")),
            }
        }
        let weighted = self
            .values
            .get("memory.graph_edge_weighting")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Prepared::Update(
            Box::new(GraphUpdate {
                memory: memory.id,
                owner: memory.owner,
                scope,
                entities,
                relations,
                outdated,
                vectors: Vectors::new(),
                weighted,
            }),
            errors,
        )
    }
}

/// The report of a rebuild that selects no memory, as `run_graph` writes it.
pub(super) fn empty_run(reservation: Option<&Reservation>) -> Value {
    let progress = Progress::new(0);
    if let Some(reservation) = reservation {
        reservation.progress(&progress.snapshot());
    }
    progress.finish()
}

pub(super) fn serving_generation(store: &MemoryStore) -> Result<Option<Arc<ServingGeneration>>> {
    let Some(slot) = store.serving_slot() else {
        return Ok(None);
    };
    let generation = slot.current().ok_or(StoreError::Projection(
        "Memory embedding serving generation unavailable",
    ))?;
    generation.lease.assert_serving()?;
    Ok(Some(generation))
}

pub(super) fn cooccurrence_settings(values: &Map<String, Value>, weighted: bool) -> Cooccurrence {
    Cooccurrence {
        weighted,
        alpha: values
            .get("memory.cooccur_alpha")
            .and_then(Value::as_f64)
            .unwrap_or(0.5)
            .clamp(0.0, 1.0),
        cap: values
            .get("memory.cooccur_support_cap")
            .and_then(Value::as_u64)
            .unwrap_or(5),
    }
}

const CURRENT: &str = "SELECT xmin::text FROM memories WHERE id = $1 AND project_id = $2
    AND updated_at::text = $3 AND coalesce(is_global, false) = $4 AND content = $5
    AND deleted_at IS NULL AND graph_status = 'pending' FOR UPDATE";

fn changed() -> Outcome {
    Outcome::failure(Status::Retryable, "Memory changed during graph extraction")
}

/// Hold the memory row through the last remote effect, but keep the deployment fence
/// out of network I/O. A takeover during the row wait must stop the remote work.
async fn apply_locked(
    pool: &Pool,
    session: &mut DedicatedSession,
    memory: &Memory,
    work: impl Future<Output = Outcome>,
) -> Result<Option<(String, Outcome)>> {
    orphans::ensure_authority_on(pool, session).await?;
    let tx = session.external_work_transaction().await?;
    tx.batch_execute("SET LOCAL lock_timeout = '5s'; SET LOCAL statement_timeout = '5s'")
        .await?;
    let current = tx
        .query_opt(
            CURRENT,
            &[
                &memory.id,
                &memory.owner,
                &memory.revision,
                &memory.global,
                &memory.content,
            ],
        )
        .await?;
    let Some(row) = current else {
        return Ok(None);
    };
    let version = row.try_get(0)?;
    pool.check_external_authority(&tx).await?;
    let outcome = work.await;
    tx.commit().await?;
    Ok(Some((version, outcome)))
}

/// A successor can reset the same revision to pending. Compare the tuple version too,
/// so that an older result cannot clear that work or count its attempt twice.
async fn settle(
    pool: &Pool,
    session: &mut DedicatedSession,
    memory: &Memory,
    version: &str,
    mut outcome: Outcome,
    max: i32,
) -> Result<Outcome> {
    let persisted = pool
        .fenced_transaction_on_until(
            session,
            tokio::time::Instant::now() + std::time::Duration::from_secs(5),
            async |tx| {
                let current = tx
                    .query_opt(
                        CURRENT,
                        &[
                            &memory.id,
                            &memory.owner,
                            &memory.revision,
                            &memory.global,
                            &memory.content,
                        ],
                    )
                    .await?;
                if current.as_ref().map(|row| row.get::<_, &str>(0)) != Some(version) {
                    return Ok(false);
                }
                persist_status(tx, memory, outcome.status, max).await?;
                Ok::<_, StoreError>(true)
            },
        )
        .await;
    match persisted {
        Ok(false) => return Ok(changed()),
        Ok(true) => {}
        Err(
            error @ StoreError::Transaction(gobby_core::postgres_pool::TransactionError::Server(_)),
        ) if !outcome.status.completed() && !session.client().is_closed() => {
            tracing::warn!(
                error_class = crate::mcp::surface::class(&error),
                "Failed to persist graph retry state: database operation failed"
            );
            outcome
                .errors
                .push("Failed to persist graph retry state: database operation failed".to_owned());
        }
        Err(error) => return Err(error),
    }
    Ok(outcome)
}

async fn persist_status(
    tx: &Transaction<'_>,
    memory: &Memory,
    status: Status,
    max: i32,
) -> Result<()> {
    match status {
        Status::Success | Status::NoEntities => {
            tx.execute("UPDATE memories SET graph_status = 'completed', graph_processed = true, graph_attempts = 0 WHERE id = $1", &[&memory.id]).await?;
        }
        Status::Deterministic => {
            tx.execute("UPDATE memories SET graph_status = CASE WHEN graph_attempts + 1 >= $2 THEN 'failed' ELSE 'pending' END,
                graph_processed = graph_attempts + 1 >= $2, graph_attempts = graph_attempts + 1 WHERE id = $1", &[&memory.id, &max]).await?;
        }
        Status::Partial | Status::Retryable => {
            tx.execute("UPDATE memories SET graph_status = 'pending', graph_processed = false WHERE id = $1", &[&memory.id]).await?;
        }
    }
    Ok(())
}

struct Progress {
    total: usize,
    done: usize,
    processed: usize,
    counts: Map<String, Value>,
    failures: Vec<Value>,
}

impl Progress {
    fn new(total: usize) -> Self {
        let counts = Status::ALL
            .into_iter()
            .map(|status| (status.key().to_owned(), json!(0)))
            .collect();
        Self {
            total,
            done: 0,
            processed: 0,
            counts,
            failures: Vec::new(),
        }
    }

    fn record(&mut self, memory: &Memory, outcome: Outcome) {
        self.done += 1;
        let count = self
            .counts
            .entry(outcome.status.key().to_owned())
            .or_insert(json!(0));
        *count = json!(count.as_u64().unwrap_or(0) + 1);
        if outcome.status.completed() {
            self.processed += 1;
        } else {
            self.failures
                .push(json!({"memory_id": memory.id, "project_id": memory.owner,
                "status": outcome.status.key(), "errors": outcome.errors}));
        }
        if self.done.is_multiple_of(50) || self.done == self.total {
            tracing::info!(target: "gobby.memory", "KG extraction progress: {}/{}", self.done, self.total);
        }
    }

    fn snapshot(&self) -> Value {
        json!({"memories_total": self.total, "memories_completed": self.done,
            "memories_marked_processed": self.processed, "status_counts": self.counts,
            "errors": self.failures.len(), "failed_memories": self.failures})
    }

    fn finish(self) -> Value {
        json!({"success": true, "memories_processed": self.total, "memories_marked_pending": self.total,
            "memories_marked_processed": self.processed, "memories_extracted": self.counts["success"],
            "noop_no_entities": self.counts["noop_no_entities"], "status_counts": self.counts,
            "errors": self.failures.len(), "failed_memories": self.failures})
    }
}
