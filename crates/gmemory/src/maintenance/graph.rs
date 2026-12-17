use std::{collections::BTreeSet, sync::Arc, time::Duration};

use gobby_core::falkor::GraphClient;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{GraphClearMode, Maintenance};
use crate::{
    config::GraphRead,
    graph::GraphQueryError,
    search::{open_graph, run_cypher},
    store::{Result, StoreError},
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
    ) {
        let Some(config) = self.store.settings().graph_store() else {
            return;
        };
        let guard = if dry_run {
            None
        } else {
            Some(Arc::clone(&self.graph_exclusion).lock_owned().await)
        };
        let ids = ids.clone();
        match query(config, move |client| {
            // A cancelled waiter does not stop the blocking graph sweep.
            let _guard = guard;
            let rows = run_cypher(
                client,
                "MATCH (m:Memory) RETURN DISTINCT m.memory_id AS id",
                &json!({}),
                None,
            )?;
            let total = rows.len();
            let orphaned: Vec<_> = rows
                .iter()
                .filter_map(|row| row["id"].as_str())
                .filter(|id| !ids.contains(*id))
                .collect();
            let mut deleted = 0;
            let mut entities = 0;
            if !dry_run && !orphaned.is_empty() {
                for batch in orphaned.chunks(PAGE) {
                    deleted += count(
                        client,
                        "MATCH (m:Memory) WHERE m.memory_id IN $ids
                         WITH collect(m) AS nodes, count(m) AS total
                         UNWIND nodes AS m DETACH DELETE m RETURN total",
                        &json!({"ids": batch}),
                    )?;
                }
                entities = count(
                    client,
                    "MATCH (e:_Entity) WHERE NOT (e)-[:MENTIONED_IN]->(:Memory)
                     AND NOT (e)-[:RELATES_TO_CODE]->(:CodeSymbol)
                     WITH collect(e) AS nodes, count(e) AS total
                     UNWIND nodes AS e DETACH DELETE e RETURN total",
                    &json!({}),
                )?;
            }
            Ok((total, orphaned.len(), deleted, entities))
        })
        .await
        {
            Ok((total, orphaned, deleted, entities)) => {
                report["total"] = json!(total);
                report["orphan_memories_found"] = json!(orphaned);
                report["orphan_memories_deleted"] = json!(deleted);
                report["orphan_entities_deleted"] = json!(entities);
                if !dry_run {
                    report["errors"] = json!(orphaned.saturating_sub(deleted));
                }
            }
            Err(error) => {
                log::warn!("Memory graph reconciliation failed: {error}");
                report["error"] = json!("Graph reconciliation failed");
            }
        }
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
            (Err(error), GraphClearMode::BestEffort) => {
                log::warn!("Memory graph clear failed: {error}");
                json!({"memories_deleted": 0, "entities_deleted": 0})
            }
            (result, _) => result?,
        };
        let connection = self.store.pool().get().await?;
        let pending = connection.execute(
            "UPDATE memories SET graph_processed = FALSE, graph_attempts = 0, graph_status = 'pending'
             WHERE deleted_at IS NULL AND ($1::uuid IS NULL OR project_id = $1)",
            &[&project],
        ).await?;
        report["graph_cleared"] = result;
        Ok(pending)
    }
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
