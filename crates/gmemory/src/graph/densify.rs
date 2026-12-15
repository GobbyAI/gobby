use std::collections::BTreeSet;

use gobby_core::falkor::GraphClient;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::store::Result;

use super::{
    cosine,
    writer::{GLOBAL_PROJECT, GraphScope, Vectors, query},
};

const BATCH: usize = 200;
const MAX_ENTITIES: usize = 8;

#[derive(Clone, Copy)]
pub(super) struct Cooccurrence {
    pub(super) weighted: bool,
    pub(super) alpha: f64,
    pub(super) cap: u64,
}

impl Cooccurrence {
    pub(super) fn densify(self, graph: &mut GraphClient, project: Option<Uuid>) -> Result<Value> {
        let scope = GraphScope::new(project.unwrap_or(GLOBAL_PROJECT), project.is_none());
        let edges_before = edge_count(graph, scope)?;
        let rows = query(
            graph,
            "MATCH (e:_Entity)-[:MENTIONED_IN]->(m:Memory)
            WHERE e.is_global = $global AND m.is_global = $global
              AND ($global OR (e.project_id = $project AND m.project_id = $project))
            RETURN id(m) AS memory, collect(DISTINCT e.entity_key) AS keys",
            &scope.params(),
        )?;
        let mut pairs = BTreeSet::new();
        for row in &rows {
            let keys: BTreeSet<_> = row["keys"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|key| !key.is_empty())
                .collect();
            pairs.extend(memory_pairs(keys.into_iter()));
        }
        let pairs_total = pairs.len();
        let vectors = if self.weighted {
            embedded_keys(graph, scope)?
        } else {
            BTreeSet::new()
        };
        if self.weighted {
            pairs.retain(|(a, b)| vectors.contains(a) && vectors.contains(b));
        }
        let pairs: Vec<_> = pairs.into_iter().collect();
        self.merge(graph, scope, &pairs, None)?;
        Ok(json!({"project_id": project, "weighted": self.weighted,
            "memories_scanned": rows.len(), "entities_with_embedding": vectors.len(),
            "pairs_total": pairs_total, "pairs_skipped_no_embedding": pairs_total - pairs.len(),
            "pairs_merged": pairs.len(), "batches": pairs.len().div_ceil(BATCH),
            "edges_before": edges_before, "edges_after": edge_count(graph, scope)?}))
    }

    pub(super) fn merge(
        self,
        graph: &mut GraphClient,
        scope: GraphScope,
        pairs: &[(String, String)],
        vectors: Option<&Vectors>,
    ) -> Result<()> {
        let mut params = scope.params();
        // Compact replies do not decode vec32 properties. Return the scalar similarity.
        let similarity_column = if self.weighted && vectors.is_none() {
            ", CASE WHEN a.embedding_dim IS NULL OR b.embedding_dim IS NULL OR a.embedding_dim = b.embedding_dim
                THEN 1.0 - vec.cosineDistance(a.embedding, b.embedding) ELSE 0.0 END AS similarity"
        } else {
            ""
        };
        for batch in pairs.chunks(BATCH) {
            params["pairs"] = json!(batch);
            let rows = query(
                graph,
                &format!("UNWIND $pairs AS pair
                WITH pair[0] AS source, pair[1] AS destination
                MATCH (a:_Entity {{entity_key: source}}), (b:_Entity {{entity_key: destination}})
                WHERE a.is_global = $global AND b.is_global = $global
                  AND ($global OR (a.project_id = $project AND b.project_id = $project))
                OPTIONAL MATCH (a)-[:MENTIONED_IN]->(m:Memory)<-[:MENTIONED_IN]-(b)
                RETURN source AS a, destination AS b, count(DISTINCT CASE WHEN m.is_global = $global
                         AND ($global OR m.project_id = $project) THEN m END) AS support{similarity_column}"),
                &params,
            )?;
            let mut updates = Vec::new();
            let mut deletes = Vec::new();
            for row in rows {
                let (Some(a), Some(b), Some(support)) = (
                    row["a"].as_str(),
                    row["b"].as_str(),
                    row["support"].as_u64(),
                ) else {
                    continue;
                };
                if support == 0 {
                    deletes.push(json!([a, b]));
                } else {
                    let weight = self.weighted.then(|| {
                        let similarity = match vectors {
                            Some(vectors) => vectors
                                .get(a)
                                .zip(vectors.get(b))
                                .and_then(|(left, right)| cosine(left, right)),
                            None => row["similarity"].as_f64(),
                        }
                        .unwrap_or(0.0)
                        .clamp(0.0, 1.0);
                        let cap = self.cap.max(1);
                        let normalized = support.min(cap) as f64 / cap as f64;
                        self.alpha * similarity + (1.0 - self.alpha) * normalized
                    });
                    updates.push(json!([a, b, support, weight.unwrap_or(0.0)]));
                }
            }
            if !updates.is_empty() {
                params["rows"] = json!(updates);
                let weight = if self.weighted {
                    ", r.weight = weight"
                } else {
                    ""
                };
                query(
                    graph,
                    &format!(
                        "UNWIND $rows AS row
                    WITH row[0] AS source, row[1] AS destination, row[2] AS support, row[3] AS weight
                    MATCH (a:_Entity {{entity_key: source}}), (b:_Entity {{entity_key: destination}})
                    WHERE a.is_global = $global AND b.is_global = $global
                      AND ($global OR (a.project_id = $project AND b.project_id = $project))
                    MERGE (a)-[r:CO_OCCURS]->(b)
                    SET r.support = support, r.updated_at = timestamp(){weight}"
                    ),
                    &params,
                )?;
            }
            if !deletes.is_empty() {
                params["rows"] = json!(deletes);
                query(graph, "UNWIND $rows AS row
                    WITH row[0] AS source, row[1] AS destination
                    MATCH (a:_Entity {entity_key: source})-[r:CO_OCCURS]->(b:_Entity {entity_key: destination})
                    WHERE a.is_global = $global AND b.is_global = $global
                      AND ($global OR (a.project_id = $project AND b.project_id = $project))
                    DELETE r", &params)?;
            }
        }
        Ok(())
    }
}

pub(super) fn memory_pairs<'a>(keys: impl Iterator<Item = &'a str>) -> Vec<(String, String)> {
    let mut keys: Vec<_> = keys.take(MAX_ENTITIES).collect();
    keys.sort_unstable();
    let mut pairs = Vec::new();
    for (index, a) in keys.iter().enumerate() {
        pairs.extend(
            keys[index + 1..]
                .iter()
                .map(|b| ((*a).to_owned(), (*b).to_owned())),
        );
    }
    pairs
}

fn embedded_keys(graph: &mut GraphClient, scope: GraphScope) -> Result<BTreeSet<String>> {
    let rows = query(
        graph,
        "MATCH (e:_Entity) WHERE e.embedding IS NOT NULL AND e.is_global = $global
        AND ($global OR e.project_id = $project) RETURN DISTINCT e.entity_key AS key",
        &scope.params(),
    )?;
    Ok(rows
        .iter()
        .filter_map(|row| row["key"].as_str().map(str::to_owned))
        .collect())
}

fn edge_count(graph: &mut GraphClient, scope: GraphScope) -> Result<u64> {
    let rows = query(
        graph,
        "MATCH (a:_Entity)-[r:CO_OCCURS]->(b:_Entity)
        WHERE a.is_global = $global AND b.is_global = $global
          AND ($global OR (a.project_id = $project AND b.project_id = $project))
        RETURN count(r) AS total",
        &scope.params(),
    )?;
    Ok(rows
        .first()
        .and_then(|row| row["total"].as_u64())
        .unwrap_or(0))
}
