use std::{collections::BTreeSet, sync::Arc, time::Duration};

use gobby_core::{
    falkor::GraphClient,
    postgres_pool::{FenceCapture, Pool},
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{GraphClearMode, Maintenance, orphans};
use crate::{
    config::GraphRead,
    graph::GraphQueryError,
    search::{open_graph, run_cypher},
    store::{Result, StoreError},
    write::projection::mark_recreated,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const PAGE: usize = 500;
const GRAPH_ERROR: StoreError = StoreError::Projection("Graph reconciliation failed");

impl Maintenance {
    pub(super) async fn reconcile_graph(
        &self,
        ids: &BTreeSet<String>,
        dry_run: bool,
        report: &mut Value,
    ) -> Result<()> {
        let Some(config) = self.store.settings().graph_store() else {
            return Ok(());
        };
        let guard = if dry_run {
            None
        } else {
            Some(Arc::clone(&self.graph_exclusion).lock_owned().await)
        };
        let pool = self.store.shared_pool();
        let ids = ids.clone();
        // A cancelled waiter does not stop the sweep, which holds the exclusion until it ends.
        let swept = tokio::spawn(FenceCapture::carry(async move {
            let _guard = guard;
            sweep(&pool, &config, &ids, dry_run).await
        }))
        .await
        .unwrap_or(Err(GRAPH_ERROR));
        match swept {
            Ok(swept) => {
                report["total"] = json!(swept.total);
                report["orphan_memories_found"] = json!(swept.orphaned);
                report["orphan_memories_deleted"] = json!(swept.deleted);
                report["orphan_entities_deleted"] = json!(swept.entities);
                if !dry_run {
                    report["errors"] = json!(swept.orphaned.saturating_sub(swept.deleted));
                }
            }
            Err(error @ StoreError::Transaction(_)) => return Err(error),
            Err(_) => {
                log::warn!("Memory graph reconciliation failed");
                report["error"] = json!("Graph reconciliation failed");
            }
        }
        Ok(())
    }

    pub(super) async fn clear_graph(
        &self,
        project: Option<Uuid>,
        report: &mut Value,
        mode: GraphClearMode,
    ) -> Result<u64> {
        let Some(config) = self.store.settings().graph_store() else {
            return Ok(0);
        };
        orphans::ensure_authority(self.store.pool()).await?;
        let result = query(config, move |client| {
            let Some(project) = project else {
                let params = json!({});
                let memories = count(client, "MATCH (m:Memory) RETURN count(m) AS total", &params)?;
                let entities = count(client, "MATCH (e:_Entity) RETURN count(e) AS total", &params)?;
                run_cypher(client, "MATCH (n) WHERE n:Memory OR n:_Entity DETACH DELETE n", &params, None)?;
                return Ok(json!({"memories_deleted": memories, "entities_deleted": entities}));
            };
            let params = json!({"project": project.to_string()});
            let memories = count(client,
                "MATCH (m:Memory {project_id: $project})
                 WITH collect(m) AS nodes, count(m) AS total
                 UNWIND nodes AS m DETACH DELETE m RETURN total", &params)?;
            let entities = count(client,
                "MATCH (e:_Entity) WHERE e.project_id = $project AND e.is_global = false
                 AND NOT (e)-[:MENTIONED_IN]->(:Memory) AND NOT (e)-[:RELATES_TO_CODE]->(:CodeSymbol)
                 WITH collect(e) AS nodes, count(e) AS total
                 UNWIND nodes AS e DETACH DELETE e RETURN total", &params)?;
            Ok(json!({"memories_deleted": memories, "entities_deleted": entities}))
        }).await;
        let result = match (result, mode) {
            (Err(_), GraphClearMode::BestEffort) => {
                log::warn!("Memory graph clear failed");
                json!({"memories_deleted": 0, "entities_deleted": 0})
            }
            (result, _) => result?,
        };
        let pending = self.store.pool().fenced_transaction(None, async |tx| {
        tx.execute(
            "UPDATE memories SET graph_processed = FALSE, graph_attempts = 0, graph_status = 'pending'
             WHERE deleted_at IS NULL AND ($1::uuid IS NULL OR project_id = $1)",
            &[&project],
        ).await
        }).await?;
        report["graph_cleared"] = result;
        Ok(pending)
    }
}

struct Sweep {
    total: usize,
    orphaned: usize,
    deleted: usize,
    entities: usize,
}

async fn sweep(
    pool: &Pool,
    config: &GraphRead,
    ids: &BTreeSet<String>,
    dry_run: bool,
) -> Result<Sweep> {
    let rows = query(config.clone(), |client| {
        run_cypher(
            client,
            "MATCH (m:Memory) RETURN DISTINCT m.memory_id AS id",
            &json!({}),
            None,
        )
    })
    .await?;
    let candidates: Vec<_> = rows
        .iter()
        .filter_map(|row| row["id"].as_str())
        .filter(|id| !ids.contains(*id))
        .map(str::to_owned)
        .collect();
    let mut swept = Sweep {
        total: rows.len(),
        orphaned: candidates.len(),
        deleted: 0,
        entities: 0,
    };
    if dry_run {
        return Ok(swept);
    }
    for batch in candidates.chunks(PAGE) {
        let orphaned = orphans::confirm(pool, batch).await?;
        swept.orphaned -= batch.len() - orphaned.len();
        if orphaned.is_empty() {
            continue;
        }
        let params = json!({"ids": orphaned});
        let deleted = query(config.clone(), move |client| {
            count(
                client,
                "MATCH (m:Memory) WHERE m.memory_id IN $ids
                 WITH collect(m) AS nodes, count(m) AS total
                 UNWIND nodes AS m DETACH DELETE m RETURN total",
                &params,
            )
        })
        .await;
        // A failed delete may still have removed nodes, so mark before reporting it.
        mark_recreated(pool, &orphans::uuids(&orphaned)).await?;
        swept.deleted += deleted?;
    }
    if swept.orphaned > 0 {
        orphans::ensure_authority(pool).await?;
        swept.entities = query(config.clone(), |client| {
            count(
                client,
                "MATCH (e:_Entity) WHERE NOT (e)-[:MENTIONED_IN]->(:Memory)
                 AND NOT (e)-[:RELATES_TO_CODE]->(:CodeSymbol)
                 WITH collect(e) AS nodes, count(e) AS total
                 UNWIND nodes AS e DETACH DELETE e RETURN total",
                &json!({}),
            )
        })
        .await?;
    }
    Ok(swept)
}

fn count(
    client: &mut GraphClient,
    cypher: &str,
    params: &Value,
) -> std::result::Result<usize, GraphQueryError> {
    let rows = run_cypher(client, cypher, params, None)?;
    let Some(row) = rows.first() else {
        return Ok(0);
    };
    let value = row["total"].as_u64().ok_or(GraphQueryError::Unavailable)?;
    usize::try_from(value).map_err(|_| GraphQueryError::Unavailable)
}

async fn query<T: Send + 'static>(
    config: GraphRead,
    read: impl FnOnce(&mut GraphClient) -> std::result::Result<T, GraphQueryError> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(move || {
        let mut client = open_graph(&config, CONNECT_TIMEOUT).map_err(|_| GRAPH_ERROR)?;
        read(&mut client).map_err(|_| GRAPH_ERROR)
    })
    .await
    .map_err(|_| GRAPH_ERROR)?
}
