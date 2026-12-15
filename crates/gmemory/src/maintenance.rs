#[path = "maintenance/graph.rs"]
mod graph;
#[path = "http/maintenance.rs"]
mod http;
#[path = "jobs.rs"]
mod jobs;
#[path = "maintenance/qdrant.rs"]
mod qdrant;
#[path = "maintenance/reindex.rs"]
mod reindex;

use std::{collections::BTreeSet, sync::Arc};

use axum::Router;
use gobby_core::family::FamilyContext;
use serde_json::{Value, json};
use uuid::Uuid;

use self::{jobs::Jobs, qdrant::Vectors, reindex::Reindex};
use crate::{
    store::{ListFilter, MemoryStore, RECORD, Result, StoreError, Visibility, decode},
    write::projection::{rebuild_links, reconcile_vector},
};

struct Maintenance {
    store: MemoryStore,
    jobs: Arc<Jobs>,
    reindex: Reindex,
}

impl Maintenance {
    fn new(context: &FamilyContext) -> Option<Arc<Self>> {
        let store = MemoryStore::new(context.serve_pool()?, context.clone());
        Some(Arc::new(Self {
            store,
            jobs: Arc::new(Jobs::default()),
            reindex: Reindex::default(),
        }))
    }

    async fn reconcile(&self, dry_run: bool) -> Result<Value> {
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
                    .await;
            }
            Ok(None) => {}
            Err(error) => vector_error(
                &mut report["qdrant"],
                "Vector reconciliation failed",
                &error,
            ),
        }
        self.reconcile_graph(&ids, dry_run, &mut report["falkordb"])
            .await;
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
    ) {
        let mut repaired = BTreeSet::new();
        if !dry_run {
            let mut errors = 0;
            for row in rows
                .iter()
                .filter(|row| row["vector_needs_reindex"] == true)
            {
                match reconcile_vector(&self.store, row).await {
                    Ok(true) => {
                        if let Some(id) = row["id"].as_str() {
                            repaired.insert(id);
                        }
                    }
                    Ok(false) => {}
                    Err(error) => {
                        log::warn!("Memory projection-intent repair failed: {error}");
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
            Err(error) => {
                vector_error(qdrant, "Vector reconciliation failed", &error);
                return;
            }
        };
        let orphaned: Vec<_> = points.difference(ids).cloned().collect();
        let missing: BTreeSet<_> = ids.difference(&points).map(String::as_str).collect();
        qdrant["total"] = json!(points.len());
        qdrant["orphans_found"] = json!(orphaned.len());
        qdrant["missing_found"] = json!(missing.len());
        qdrant["stale_found"] = json!(intent_ids.len());
        qdrant["stale_reindexed"] = json!(repaired.len());
        if dry_run {
            return;
        }
        let mut errors = 0;
        if !orphaned.is_empty() {
            let count = orphaned.len();
            match vectors.delete_ids(&self.store, None, orphaned).await {
                Ok(()) => qdrant["orphans_deleted"] = json!(count),
                Err(error) => {
                    log::warn!("Memory vector orphan cleanup failed: {error}");
                    errors += count;
                }
            }
        }
        let mut missing_embedded = 0;
        let mut failures = Vec::new();
        for row in rows {
            let Some(id) = row["id"].as_str() else {
                continue;
            };
            if !missing.contains(id) {
                continue;
            }
            match reconcile_vector(&self.store, row).await {
                Ok(true) => missing_embedded += 1,
                result => {
                    if let Err(error) = result {
                        log::warn!("Memory vector refill failed: {error}");
                    }
                    failures
                        .push(json!({"memory_id": id, "error": "Memory vector backfill failed"}));
                }
            }
        }
        qdrant["missing_embedded"] = json!(missing_embedded);
        qdrant["errors"] = json!(errors + failures.len());
        if !failures.is_empty() {
            qdrant["reindex_failures"] = json!(failures);
        }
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
                    Err(error) => {
                        log::warn!("Memory cross-reference rebuild failed: {error}");
                        failed += 1;
                    }
                }
            }
            if limit.is_some() || rows.len() < PAGE as usize {
                break;
            }
            offset += PAGE;
        }
        Ok(json!({
            "memories_processed": processed, "crossrefs_created": created, "crossrefs_failed": failed,
        }))
    }

    async fn project(&self, reference: &str) -> Result<Uuid> {
        let absent = || StoreError::Rejected(format!("Project {reference} is absent or deleted"));
        let id = Uuid::parse_str(reference).map_err(|_| absent())?;
        let connection = self.store.pool().get().await?;
        if connection
            .query_opt(
                "SELECT id FROM projects WHERE id = $1 AND deleted_at IS NULL",
                &[&id],
            )
            .await?
            .is_some()
        {
            Ok(id)
        } else {
            Err(absent())
        }
    }

    async fn invalidate(self: &Arc<Self>, project: Option<Uuid>) -> Result<Value> {
        let reservation = self.jobs.reserve(project);
        let mut report = json!({"rebuild_status": "started"});
        self.clear_graph(project, &mut report).await?;
        match Vectors::capture(&self.store) {
            Ok(Some(vectors)) => match vectors.clear(&self.store, project).await {
                Ok(()) => {
                    self.reindex.invalidate();
                    report["vectors_cleared"] = json!(true);
                }
                Err(error) => vector_error_into_clear(&mut report, &error),
            },
            Ok(None) => {}
            Err(error) => vector_error_into_clear(&mut report, &error),
        }
        let deleted = async {
            let connection = self.store.pool().get().await?;
            Ok::<_, StoreError>(
                connection
                    .execute(
                        "DELETE FROM memory_crossrefs c WHERE $1::uuid IS NULL OR EXISTS (
                     SELECT 1 FROM memories m WHERE m.project_id = $1
                     AND (m.id = c.source_id OR m.id = c.target_id)
                 )",
                        &[&project],
                    )
                    .await?,
            )
        }
        .await;
        match deleted {
            Ok(count) => report["crossrefs_cleared"] = json!(count),
            Err(error) => {
                log::warn!("Memory cross-reference clear failed: {error}");
                report["crossrefs_cleared"] = json!(0);
                report["crossrefs_error"] = json!("Cross-reference clear failed");
            }
        }
        let reservation = reservation.map(jobs::Reservation::start);
        let service = Arc::clone(self);
        tokio::spawn(async move {
            let embeddings = service.reindex(project).await;
            let project_id = project.map(|id| id.to_string());
            let links = service.rebuild_crossrefs(project_id.as_deref(), None).await;
            let result = match links {
                Ok(links) if embeddings["success"] == true => {
                    Some(json!({"embeddings": embeddings, "crossrefs": links}))
                }
                Ok(_) => None,
                Err(error) => {
                    log::warn!("Background memory rebuild failed: {error}");
                    None
                }
            };
            if let Some(reservation) = reservation {
                reservation.finish(result);
            }
        });
        Ok(report)
    }
}

fn row_ids(rows: &[Value]) -> BTreeSet<String> {
    rows.iter()
        .filter_map(|row| row["id"].as_str().map(str::to_owned))
        .collect()
}

fn vector_error(report: &mut Value, public: &str, error: &StoreError) {
    log::warn!("{public}: {error}");
    report["error"] = json!(public);
    report["errors"] = json!(1);
}

fn vector_error_into_clear(report: &mut Value, error: &StoreError) {
    log::warn!("Memory vector clear failed: {error}");
    report["vectors_cleared"] = json!(false);
    report["vectors_error"] = json!("Vector clear failed");
}

pub(super) fn fixture_router(context: &FamilyContext) -> Router {
    Maintenance::new(context).map_or_else(Router::new, http::router)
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
                Err(error) => {
                    log::warn!("Memory cross-reference rebuild failed: {error}");
                    json!({"success": false, "error": "Cross-reference rebuild failed"})
                }
            })
        }
        "reindex_embeddings" => Some(service.reindex(None).await),
        _ => None,
    }
}
