#[path = "maintenance/graph.rs"]
mod graph;
#[path = "http/graph_jobs.rs"]
mod graph_jobs;
#[path = "http/maintenance.rs"]
mod http;
#[path = "jobs.rs"]
mod jobs;
#[path = "maintenance/orphans.rs"]
mod orphans;
#[path = "maintenance/qdrant.rs"]
mod qdrant;
#[path = "graph/rebuild.rs"]
mod rebuild;
#[path = "maintenance/reindex.rs"]
mod reindex;

use std::{
    collections::BTreeSet,
    sync::{Arc, OnceLock, atomic::AtomicBool},
    time::Duration,
};

use axum::Router;
use gobby_core::{
    embedding_generation::EmbeddingGenerationState,
    family::FamilyContext,
    postgres_pool::FenceCapture,
    project_fence::{ProjectFenceError, ProjectWriteFence},
};
use serde_json::{Value, json};
use uuid::Uuid;

use self::{jobs::Jobs, qdrant::Vectors, reindex::Reindex};
use super::clustering;
use crate::{
    config::SearchSettings,
    dream::DreamStoredVectors,
    graph::prompts::PromptError,
    store::{ListFilter, MemoryStore, RECORD, Result, StoreError, Visibility, decode},
    write::{
        projection::{
            VectorRepairError, mark_recreated, rebuild_links, reconcile_vector, repair_vector,
        },
        store::append,
    },
};
pub(crate) use http::{maintenance_claims, maintenance_router, status_claims};

/// Points deleted under one confirmation. A lease lost after it costs at most this many.
const DELETE_BATCH: usize = 500;

#[derive(Debug, thiserror::Error)]
enum InvalidateError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Prompt(#[from] PromptError),
}

enum GraphClearMode {
    Strict,
    BestEffort,
}

/// Install one in a family context's extensions before composing maintenance surfaces.
#[derive(Default)]
pub struct MaintenanceCoordination {
    jobs: Arc<Jobs>,
    pub(crate) graph_exclusion: Arc<tokio::sync::Mutex<()>>,
    // Access only while holding graph_exclusion.
    pub(crate) graph_scopes_repaired: AtomicBool,
}

pub(crate) type MaintenanceBinding = Arc<OnceLock<Arc<Maintenance>>>;

pub(crate) struct Maintenance {
    store: MemoryStore,
    context: FamilyContext,
    jobs: Arc<Jobs>,
    graph_exclusion: Arc<tokio::sync::Mutex<()>>,
    reindex: Reindex,
}

impl Maintenance {
    pub(crate) fn new(context: &FamilyContext) -> Option<Arc<Self>> {
        let store = MemoryStore::new(context.serve_pool()?, context.clone());
        let coordination = context.extension::<MaintenanceCoordination>()?;
        Some(Arc::new(Self {
            store,
            context: context.clone(),
            jobs: Arc::clone(&coordination.jobs),
            graph_exclusion: Arc::clone(&coordination.graph_exclusion),
            reindex: Reindex::default(),
        }))
    }

    async fn backfill_unscoped_lessons(&self, project: Option<Uuid>) -> Result<usize> {
        let fence = ProjectWriteFence::new(self.store.shared_pool());
        let generation = EmbeddingGenerationState::new(self.store.shared_pool());
        fence
            .writer_on_session(project, async |session| {
                self.store
                    .pool()
                    .fenced_transaction_on(session, async |tx| {
                        let stamped = tx
                            .query(
                                r#"UPDATE memories
                                   SET tags = tags || '["scope:unscoped"]'::jsonb, updated_at = now()
                                   WHERE deleted_at IS NULL AND memory_type = 'pattern'
                                     AND ($1::uuid IS NULL OR (project_id = $1 AND NOT is_global))
                                     AND tags @> '["review-lesson", "confirmed"]'::jsonb
                                     AND NOT tags ? 'lesson-domain:plan'
                                     AND NOT tags ? 'scope:unscoped'
                                     AND NOT EXISTS (
                                         SELECT 1 FROM jsonb_array_elements_text(tags) AS tag
                                         WHERE starts_with(tag, 'path:')
                                     )
                                   RETURNING id"#,
                                &[&project],
                            )
                            .await?;
                        for row in &stamped {
                            append(tx, &generation, row.try_get(0)?, false).await?;
                        }
                        Ok(stamped.len())
                    })
                    .await
            })
            .await
            .map_err(|error| match error {
                ProjectFenceError::MissingProject(_) => StoreError::NotFound,
                _ => StoreError::Projection("Review lesson backfill project admission failed"),
            })?
    }

    /// Ends with an error, and writes nothing more, once the pass no longer holds the write fence
    /// it started with. A dry run writes nothing and needs no fence.
    async fn reconcile(self: &Arc<Self>, dry_run: bool) -> Result<Value> {
        if dry_run {
            return self.reconcile_pass(true).await;
        }
        let pool = self.store.pool();
        FenceCapture::current_for(pool)
            .unwrap_or_else(|| pool.capture_fence())
            .scope(async {
                orphans::ensure_authority(pool).await?;
                self.reconcile_pass(false).await
            })
            .await
    }

    async fn reconcile_pass(self: &Arc<Self>, dry_run: bool) -> Result<Value> {
        let rows = self.rows(None).await?;
        let ids = row_ids(&rows);
        let intent_ids: BTreeSet<_> = rows
            .iter()
            .filter(|row| row["vector_needs_reindex"] == true)
            .filter_map(|row| row["id"].as_str().map(str::to_owned))
            .collect();
        let mut report = json!({
            "dry_run": dry_run,
            "storage_count": ids.len(),
            "qdrant": {
                "orphans_found": 0, "orphans_deleted": 0, "missing_found": 0, "missing_embedded": 0,
                "stale_found": 0, "stale_reindexed": 0, "errors": 0,
            },
            "falkordb": {
                "orphan_memories_found": 0, "orphan_memories_deleted": 0,
                "orphan_entities_deleted": 0, "errors": 0,
            },
            "projection_intents": {
                "found": intent_ids.len(), "attempted": 0, "converged": 0,
                "remaining": intent_ids.len(), "errors": 0,
            },
        });
        match Vectors::capture(&self.store) {
            Ok(Some(vectors)) => {
                self.reconcile_vectors(&vectors, &rows, &ids, &intent_ids, dry_run, &mut report)
                    .await?;
            }
            Ok(None) => {}
            Err(_) => vector_error(&mut report["qdrant"], "Vector reconciliation failed"),
        }
        self.reconcile_graph(&ids, dry_run, &mut report["falkordb"])
            .await?;
        if !dry_run && self.store.settings().graph_store().is_some() {
            match self.reembed_entities().await {
                Ok(count) => report["falkordb"]["entity_vectors_reembedded"] = json!(count),
                Err(error @ StoreError::Transaction(_)) => return Err(error),
                Err(_) => {
                    tracing::warn!("Graph entity vector repair failed");
                    report["falkordb"]["error"] = json!("Entity vector re-embedding failed");
                }
            }
        }
        Ok(report)
    }

    async fn reconcile_vectors(
        &self,
        vectors: &Vectors,
        rows: &[Value],
        ids: &BTreeSet<String>,
        intent_ids: &BTreeSet<String>,
        dry_run: bool,
        report: &mut Value,
    ) -> Result<()> {
        let pool = self.store.pool();
        let mut repaired = BTreeSet::new();
        if !dry_run {
            let mut errors = 0;
            for row in rows
                .iter()
                .filter(|row| row["vector_needs_reindex"] == true)
            {
                orphans::ensure_authority(pool).await?;
                match reconcile_vector(&self.store, row).await {
                    Ok(true) => {
                        if let Some(id) = row["id"].as_str() {
                            repaired.insert(id);
                        }
                    }
                    Ok(false) => {}
                    Err(_) => {
                        tracing::warn!("Memory projection-intent repair failed");
                        errors += 1;
                    }
                }
            }
            report["projection_intents"]["attempted"] = json!(intent_ids.len());
            report["projection_intents"]["converged"] = json!(repaired.len());
            report["projection_intents"]["remaining"] = json!(intent_ids.len() - repaired.len());
            report["projection_intents"]["errors"] = json!(errors);
        }
        let qdrant = &mut report["qdrant"];
        let points = match vectors.ids(None).await {
            Ok(points) => points,
            Err(_) => {
                vector_error(qdrant, "Vector reconciliation failed");
                return Ok(());
            }
        };
        let candidates: Vec<_> = points.difference(ids).cloned().collect();
        let missing: BTreeSet<_> = ids.difference(&points).map(String::as_str).collect();
        qdrant["total"] = json!(points.len());
        qdrant["orphans_found"] = json!(candidates.len());
        qdrant["missing_found"] = json!(missing.len());
        qdrant["stale_found"] = json!(intent_ids.len());
        qdrant["stale_reindexed"] = json!(repaired.len());
        if dry_run {
            return Ok(());
        }
        let mut found = candidates.len();
        let mut deleted = 0;
        for batch in candidates.chunks(DELETE_BATCH) {
            let orphaned = orphans::confirm(pool, batch).await?;
            found -= batch.len() - orphaned.len();
            if orphaned.is_empty() {
                continue;
            }
            let (count, removed) = (orphaned.len(), orphans::uuids(&orphaned));
            let result = vectors.delete_ids(&self.store, None, orphaned).await;
            // A failed delete may still have removed points, so mark in both cases.
            mark_recreated(pool, &removed).await?;
            if result.is_err() {
                tracing::warn!("Memory vector orphan cleanup failed");
                break;
            }
            deleted += count;
        }
        qdrant["orphans_found"] = json!(found);
        qdrant["orphans_deleted"] = json!(deleted);
        let errors = found - deleted;
        let mut missing_embedded = 0;
        let mut failures = Vec::new();
        for row in rows {
            let Some(id) = row["id"].as_str() else {
                continue;
            };
            if !missing.contains(id) {
                continue;
            }
            orphans::ensure_authority(pool).await?;
            let reason = match repair_vector(&self.store, row).await {
                Ok(true) => {
                    missing_embedded += 1;
                    continue;
                }
                Ok(false) | Err(VectorRepairError::Backfill) => "Memory vector backfill failed",
                Err(VectorRepairError::Upsert) => {
                    "vector upsert failed: vector store operation failed"
                }
                Err(VectorRepairError::Load(_)) => {
                    tracing::warn!("Memory vector refill failed");
                    "memory load failed: database operation failed"
                }
                Err(VectorRepairError::Store(_)) => {
                    tracing::warn!("Memory vector refill failed");
                    "Memory vector backfill failed"
                }
            };
            failures.push(json!({"memory_id": id, "error": reason}));
        }
        qdrant["missing_embedded"] = json!(missing_embedded);
        qdrant["errors"] = json!(errors + failures.len());
        if !failures.is_empty() {
            qdrant["reindex_failures"] = json!(failures);
        }
        Ok(())
    }

    async fn rows(&self, project: Option<Uuid>) -> Result<Vec<Value>> {
        let connection = self.store.pool().get().await?;
        let sql = format!(
            "SELECT {RECORD}::text AS record FROM memories m
             WHERE m.deleted_at IS NULL AND ($1::uuid IS NULL OR m.project_id = $1)
             ORDER BY m.id"
        );
        connection
            .query(&sql, &[&project])
            .await?
            .iter()
            .map(|row| decode(row, "record"))
            .collect()
    }

    async fn rebuild_crossrefs(&self, project: Option<&str>, limit: Option<i64>) -> Result<Value> {
        const PAGE: i64 = 500;
        let mut processed = 0;
        let mut created = 0;
        let mut failed = 0;
        let mut offset = 0;
        let page_size = limit.unwrap_or(PAGE);
        loop {
            let page = self
                .store
                .list(ListFilter {
                    project_id: project,
                    memory_type: None,
                    limit: page_size,
                    offset,
                    visibility: Visibility::Active,
                })
                .await?;
            let rows = page["memories"]
                .as_array()
                .ok_or(StoreError::Projection("Memory list missing"))?;
            for row in rows {
                processed += 1;
                match rebuild_links(&self.store, row).await {
                    Ok(count) => created += count,
                    Err(_) => {
                        tracing::warn!("Memory cross-reference rebuild failed");
                        failed += 1;
                    }
                }
            }
            if limit.is_some() || rows.len() < PAGE as usize {
                break;
            }
            offset += PAGE;
        }
        let mut report = json!({"memories_processed": processed, "crossrefs_created": created});
        // Python only logs failures; without one the report equals Python's.
        if failed > 0 {
            report["crossrefs_failed"] = json!(failed);
        }
        Ok(report)
    }

    async fn project(&self, reference: &str) -> Result<Uuid> {
        self.existing_project(reference)
            .await?
            .ok_or_else(|| absent_project(reference))
    }

    /// `None` when no project row has this id. A malformed id and a deleted project,
    /// which can still own memories, are refused.
    async fn existing_project(&self, reference: &str) -> Result<Option<Uuid>> {
        let id = Uuid::parse_str(reference).map_err(|_| absent_project(reference))?;
        let connection = self.store.pool().get().await?;
        let row = connection
            .query_opt(
                "SELECT deleted_at IS NULL FROM projects WHERE id = $1",
                &[&id],
            )
            .await?;
        match row {
            None => Ok(None),
            Some(row) if row.try_get(0)? => Ok(Some(id)),
            Some(_) => Err(absent_project(reference)),
        }
    }

    /// Python's report for a project that does not exist. It names the configured stores;
    /// nothing is cleared and no rebuild starts.
    fn absent_invalidation(&self) -> Value {
        let mut report = json!({"crossrefs_cleared": 0, "rebuild_status": "started"});
        if self.store.settings().graph_store().is_some() {
            report["graph_cleared"] = json!({"memories_deleted": 0, "entities_deleted": 0});
        }
        match Vectors::capture(&self.store) {
            Ok(Some(_)) => report["vectors_cleared"] = json!(true),
            Ok(None) => {}
            Err(_) => vector_error_into_clear(&mut report),
        }
        report
    }

    async fn invalidate(
        self: &Arc<Self>,
        project: Option<Uuid>,
    ) -> std::result::Result<Value, InvalidateError> {
        orphans::ensure_authority(self.store.pool())
            .await
            .map_err(StoreError::from)?;
        let epoch = self.context.config_epoch();
        let graph = match SearchSettings::from_epoch(epoch.clone()).graph_store() {
            Some(graph) => graph.resolve(&self.context).await.map(Some),
            None => Ok(None),
        };
        let graph_run = match &graph {
            Ok(Some(graph)) if self.has_graph_memories(project, true).await? => Some(
                self.prepare_graph_run(graph.clone(), epoch.active_values)
                    .await?,
            ),
            _ => None,
        };
        let reservation = self.jobs.reserve(project);
        let mut report = json!({"rebuild_status": "started"});
        match graph {
            Ok(Some(graph)) => match self
                .clear_graph_exclusive(graph, project, GraphClearMode::BestEffort)
                .await?
            {
                (Some(cleared), _) => report["graph_cleared"] = cleared,
                (None, _) => report["graph_error"] = json!("Graph clear failed"),
            },
            Ok(None) => {}
            Err(_) => report["graph_error"] = json!("Graph clear failed"),
        }
        match Vectors::capture(&self.store) {
            Ok(Some(vectors)) => match vectors.clear(&self.store, project).await {
                Ok(()) => {
                    self.reindex.invalidate();
                    report["vectors_cleared"] = json!(true);
                }
                Err(_) => vector_error_into_clear(&mut report),
            },
            Ok(None) => {}
            Err(_) => vector_error_into_clear(&mut report),
        }
        let deleted = self
            .store
            .pool()
            .fenced_transaction(None, async |tx| {
                tx.execute(
                    "DELETE FROM memory_crossrefs c WHERE $1::uuid IS NULL OR EXISTS (
                     SELECT 1 FROM memories m WHERE m.project_id = $1
                     AND (m.id = c.source_id OR m.id = c.target_id)
                 )",
                    &[&project],
                )
                .await
            })
            .await;
        match deleted {
            Ok(count) => report["crossrefs_cleared"] = json!(count),
            Err(
                error @ (gobby_core::postgres_pool::TransactionError::Stale(_)
                | gobby_core::postgres_pool::TransactionError::Unfenced),
            ) => return Err(StoreError::from(error).into()),
            Err(_) => {
                tracing::warn!("Memory cross-reference clear failed");
                report["crossrefs_cleared"] = json!(0);
                report["crossrefs_error"] = json!("Cross-reference clear failed");
            }
        }
        let reservation = reservation.map(jobs::Reservation::start);
        let service = Arc::clone(self);
        tokio::spawn(FenceCapture::carry(async move {
            let embeddings = service.reindex(project).await;
            let project_id = project.map(|id| id.to_string());
            let links = service.rebuild_crossrefs(project_id.as_deref(), None).await;
            let graph = match graph_run {
                Some(run) => service
                    .run_graph(run, project, reservation.as_ref())
                    .await
                    .map(Some),
                None => Ok(None),
            };
            let result = match links {
                Ok(links) if embeddings["success"] == true => match graph {
                    Ok(Some(graph)) => {
                        Some(json!({"embeddings": embeddings, "crossrefs": links, "graph": graph}))
                    }
                    Ok(None) => Some(json!({"embeddings": embeddings, "crossrefs": links})),
                    Err(_) => {
                        tracing::warn!("Invalidated graph rebuild failed");
                        None
                    }
                },
                Ok(_) => None,
                Err(_) => {
                    tracing::warn!("Background memory rebuild failed");
                    None
                }
            };
            if let Some(reservation) = reservation {
                reservation.finish(result);
            }
        }));
        Ok(report)
    }
}

fn absent_project(reference: &str) -> StoreError {
    StoreError::Rejected(format!("Project {reference} is absent or deleted"))
}

fn row_ids(rows: &[Value]) -> BTreeSet<String> {
    rows.iter()
        .filter_map(|row| row["id"].as_str().map(str::to_owned))
        .collect()
}

fn vector_error(report: &mut Value, public: &'static str) {
    tracing::warn!("{public}");
    report["error"] = json!(public);
    report["errors"] = json!(1);
}

fn vector_error_into_clear(report: &mut Value) {
    tracing::warn!("Memory vector clear failed");
    report["vectors_cleared"] = json!(false);
    report["vectors_error"] = json!("Vector clear failed");
}

pub(super) fn fixture_router(context: &FamilyContext) -> Router {
    fixture_with_queue(context).map_or_else(Router::new, |(router, _)| router)
}

pub(super) fn fixture_with_queue(context: &FamilyContext) -> Option<(Router, GraphQueue)> {
    let service = Maintenance::new(context)?;
    let binding = Arc::new(OnceLock::from(Arc::clone(&service)));
    let router = maintenance_router(binding, None);
    Some((router, GraphQueue(service)))
}

/// The collection now serving, for one dream run. `None` when no vector store is configured.
pub(crate) fn dream_vectors(
    context: &FamilyContext,
    timeout: Duration,
) -> Result<Option<DreamStoredVectors>> {
    let Some(pool) = context.serve_pool() else {
        return Ok(None);
    };
    let captured = Vectors::capture(&MemoryStore::new(pool, context.clone()))?;
    Ok(captured.map(|vectors| vectors.into_dream(timeout)))
}

pub struct GraphQueue(Arc<Maintenance>);

impl GraphQueue {
    pub fn from_context(context: &FamilyContext) -> Option<Self> {
        Maintenance::new(context).map(Self)
    }

    pub(crate) async fn reconcile_applied(context: &FamilyContext) -> Result<Value> {
        if context.serve_pool().is_none() {
            return Ok(json!({}));
        }
        let maintenance = Maintenance::new(context).ok_or(StoreError::Projection(
            "Memory maintenance coordination is unavailable",
        ))?;
        maintenance.reconcile(false).await
    }

    /// Run one graph queue pass. A clear or rebuild takes priority over the next item.
    pub async fn run_once(&self) -> std::result::Result<usize, &'static str> {
        self.0.run_queue().await.map_err(|_| {
            tracing::warn!("Graph queue pass failed");
            "Graph queue pass failed"
        })
    }
}

pub(super) async fn fixture_tool(
    context: &FamilyContext,
    tool: &str,
    arguments: &Value,
) -> Option<Value> {
    let service = Maintenance::new(context)?;
    match tool {
        "rebuild_crossrefs" => {
            let project = arguments["project_id"].as_str();
            let limit = arguments["limit"].as_i64().unwrap_or(500);
            let result = service.rebuild_crossrefs(project, Some(limit)).await;
            Some(match result {
                Ok(mut report) => {
                    report["success"] = json!(true);
                    report
                }
                Err(_) => {
                    tracing::warn!("Memory cross-reference rebuild failed");
                    json!({"success": false, "error": "Cross-reference rebuild failed"})
                }
            })
        }
        "reindex_embeddings" => Some(service.reindex(None).await),
        "rebuild_knowledge_graph" => Some(service.rebuild_graph_fixture(arguments).await),
        "densify_knowledge_graph_cooccurrence" => Some(service.densify_fixture(arguments).await),
        "recluster_knowledge_graph_entities" => Some(service.recluster_fixture(arguments).await),
        _ => None,
    }
}

pub(super) async fn fixture_project_reindex(
    context: &FamilyContext,
    project: Uuid,
) -> Option<Value> {
    Some(Maintenance::new(context)?.reindex(Some(project)).await)
}

impl Maintenance {
    async fn rebuild_graph_fixture(self: &Arc<Self>, arguments: &Value) -> Value {
        // Python treats an empty project as every project (rebuild.py:225-228).
        let project = match arguments["project_id"].as_str().filter(|id| !id.is_empty()) {
            Some(id) => match Uuid::parse_str(id) {
                Ok(project) => Some(project),
                Err(_) => {
                    return json!({"success": false, "error": "Knowledge graph rebuild failed"});
                }
            },
            None => None,
        };
        // A caller without a limit keeps the rebuild's own cap.
        let limit = arguments["limit"].as_i64();
        let result = match self.prepare_graph().await {
            Ok(Some(run)) => {
                let run = match limit {
                    Some(limit) => run.with_limit(limit),
                    None => run,
                };
                self.run_graph(run, project, None).await
            }
            Ok(None) => {
                return json!({"success": false, "error": "KnowledgeGraphService not initialized"});
            }
            Err(_) => return json!({"success": false, "error": "Knowledge graph rebuild failed"}),
        };
        match result {
            Ok(report) => json!({"success": true, "result": report}),
            Err(_) => json!({"success": false, "error": "Knowledge graph rebuild failed"}),
        }
    }
}

impl Maintenance {
    async fn recluster_fixture(&self, arguments: &Value) -> Value {
        let Some(graph) = self.store.settings().graph_store() else {
            return json!({"success": false, "error": "Knowledge graph service not available"});
        };
        let project = match arguments.get("project_id") {
            None | Some(Value::Null) => None,
            Some(value) => match value.as_str().and_then(|id| Uuid::parse_str(id).ok()) {
                Some(project) => Some(project),
                None => return json!({"success": false, "error": "Invalid project ID"}),
            },
        };
        // The dormant fixture can override the production config to exercise the parameter matrix.
        let values = self.context.config_epoch().active_values;
        let settings = clustering::Settings::new(
            arguments
                .get("min_cluster_size")
                .or_else(|| values.get("memory.cluster_min_cluster_size")),
            arguments
                .get("min_samples")
                .or_else(|| values.get("memory.cluster_min_samples")),
        );
        let Ok(graph) = graph.resolve(&self.context).await else {
            return json!({"success": false, "error": "Entity reclustering failed"});
        };
        let result = match settings {
            Ok(settings) => {
                clustering::recluster(self.store.shared_pool(), graph, project, settings).await
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(report) => report,
            Err(
                error @ (clustering::Error::MinClusterSize
                | clustering::Error::MinSamples
                | clustering::Error::TooManySamples { .. }
                | clustering::Error::ProjectPurging(_)
                | clustering::Error::MissingProject(_)),
            ) => json!({"success": false, "error": error.to_string()}),
            Err(_) => json!({"success": false, "error": "Entity reclustering failed"}),
        }
    }
}

#[cfg(test)]
mod fence_tests {
    use super::*;
    use crate::fence_tests::{Fixture, PROJECT, context};
    use gobby_core::family::ConfigEpoch;

    #[tokio::test]
    async fn invalidate() {
        let fixture = Fixture::new().await;
        let service = Maintenance::new(&fixture.context).unwrap();
        let count = fixture
            .check("SELECT count(*)::text FROM memory_crossrefs", async || {
                let _ = service.invalidate(Some(PROJECT)).await;
            })
            .await;
        assert_eq!(count, "0");
    }

    #[tokio::test]
    async fn clear_graph() {
        use gobby_core::{postgres_pool::TransactionError, write_fence::StaleAuthority};
        use std::cell::RefCell;

        let fixture = Fixture::new().await;
        // Exercise the best-effort path against a private endpoint that closes every connection.
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let settings = json!({
            "databases.falkordb.host": "127.0.0.1",
            "databases.falkordb.port": listener.local_addr().unwrap().port(),
            "databases.falkordb.password": "fixture"
        });
        let server = tokio::spawn(async move { while listener.accept().await.is_ok() {} });
        let service = Maintenance::new(&context(
            &fixture.pool,
            ConfigEpoch {
                revision: 1,
                active_values: Arc::new(settings.as_object().unwrap().clone()),
            },
        ))
        .unwrap();
        let outcomes = RefCell::new(Vec::new());
        let processed = fixture
            .check(
                "SELECT graph_processed::text FROM memories WHERE content = 'Source'",
                async || {
                    let graph = service.store.settings().graph_store().unwrap();
                    let outcome = service
                        .clear_graph(graph, Some(PROJECT), GraphClearMode::BestEffort)
                        .await;
                    outcomes.borrow_mut().push(outcome);
                },
            )
            .await;
        server.abort();
        let outcomes = outcomes.into_inner();
        assert!(
            matches!(
                outcomes.as_slice(),
                [
                    Err(StoreError::Transaction(TransactionError::Stale(
                        StaleAuthority {
                            expected: Some(1),
                            found: Some(2),
                        }
                    ))),
                    Err(StoreError::Transaction(TransactionError::Stale(
                        StaleAuthority {
                            expected: None,
                            found: None,
                        }
                    ))),
                    Ok((None, _)),
                ]
            ),
            "expected stale refusal, revoked refusal, then best-effort clear: {outcomes:?}"
        );
        assert_eq!(processed, "false");
    }
}
