use std::{
    collections::{BTreeMap, HashSet},
    time::Duration,
};

use gobby_core::{embedding_generation::EmbeddingServingBinding, falkor::GraphClient};
use icu_casemap::CaseMapper;
use serde_json::{Value, json};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use crate::{
    config::GraphRead,
    search::{embed, open_graph, run_cypher},
    store::{Result, StoreError},
};

use super::{
    cosine,
    extraction::{ExtractedEntity, Relation},
};

const GRAPH_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const GLOBAL_PROJECT: Uuid = Uuid::from_u128(2);
const UNAVAILABLE: StoreError = StoreError::Projection("Knowledge graph storage unavailable");

#[derive(Clone, Copy)]
pub(super) struct GraphScope {
    pub(super) project: Uuid,
    pub(super) global: bool,
}

impl GraphScope {
    pub(super) fn new(project: Uuid, global: bool) -> Self {
        Self {
            project: if global { GLOBAL_PROJECT } else { project },
            global,
        }
    }

    fn key(self, name: &str) -> Option<String> {
        let normalized: String = name.nfkc().collect();
        let normalized = display_name(&normalized);
        if normalized.is_empty() {
            return None;
        }
        let normalized = CaseMapper::new().fold_string(&normalized);
        let (kind, scope) = if self.global {
            ('g', "__global__".to_owned())
        } else {
            ('p', self.project.to_string())
        };
        Some(format!(
            "{kind}:{}:{scope}|n:{}:{normalized}",
            scope.len(),
            normalized.chars().count()
        ))
    }

    pub(super) fn params(self) -> Value {
        json!({"project": self.project.to_string(), "global": self.global})
    }
}

fn display_name(name: &str) -> String {
    name.split(|ch: char| ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) struct Entity {
    pub(super) key: String,
    pub(super) name: String,
    pub(super) kind: String,
}

pub(super) fn normalize_entities(scope: GraphScope, raw: &[ExtractedEntity]) -> Vec<Entity> {
    let mut seen = HashSet::new();
    raw.iter()
        .filter_map(|raw| {
            let name = display_name(&raw.name);
            let key = scope.key(&name)?;
            seen.insert(key.clone()).then(|| Entity {
                key,
                name,
                kind: raw.kind.clone(),
            })
        })
        .collect()
}

pub(super) fn normalize_relations(
    scope: GraphScope,
    entities: &[Entity],
    raw: Vec<Relation>,
) -> Vec<Relation> {
    let keys: HashSet<_> = entities.iter().map(|entity| entity.key.as_str()).collect();
    let mut seen = HashSet::new();
    raw.into_iter()
        .filter_map(|raw| {
            let source = scope.key(&raw.source)?;
            let destination = scope.key(&raw.destination)?;
            if !keys.contains(source.as_str()) || !keys.contains(destination.as_str()) {
                return None;
            }
            let mut kind: String = raw
                .kind
                .chars()
                .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { '_' })
                .collect();
            if kind.starts_with(|ch: char| ch.is_ascii_digit()) {
                kind.insert(0, '_');
            }
            let relation = Relation {
                source,
                kind,
                destination,
            };
            (identifier(&relation.kind)
                && relation.kind != "CO_OCCURS"
                && seen.insert(relation.clone()))
            .then_some(relation)
        })
        .collect()
}

fn identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

pub(super) type Vectors = BTreeMap<String, Vec<f32>>;

pub(super) async fn graph_operation<T: Send + 'static>(
    config: GraphRead,
    operation: impl FnOnce(&mut GraphClient) -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(move || {
        let mut graph = open_graph(&config, GRAPH_TIMEOUT).map_err(|_| UNAVAILABLE)?;
        operation(&mut graph)
    })
    .await
    .map_err(|_| UNAVAILABLE)?
}

pub(super) fn query(graph: &mut GraphClient, cypher: &str, params: &Value) -> Result<Vec<Value>> {
    run_cypher(graph, cypher, params, Some(GRAPH_TIMEOUT)).map_err(|_| UNAVAILABLE)
}

pub(super) fn cluster_vectors(
    graph: &mut GraphClient,
    scope: GraphScope,
) -> Result<Vec<(String, Value)>> {
    let rows = query(
        graph,
        "MATCH (e:_Entity)
         WHERE e.is_global = true
            OR (NOT $global AND e.project_id = $project AND e.is_global = false)
         RETURN e.entity_key AS entity_key, e.embedding AS embedding ORDER BY entity_key",
        &scope.params(),
    )?;
    Ok(rows
        .into_iter()
        .filter_map(|mut row| {
            let key = row["entity_key"].as_str().filter(|key| !key.is_empty())?;
            Some((key.to_owned(), row["embedding"].take()))
        })
        .collect())
}

pub(super) fn write_clusters(
    graph: &mut GraphClient,
    scope: GraphScope,
    labels: &BTreeMap<String, Option<usize>>,
) -> Result<()> {
    // Match Python's write batch so each query carries at most 500 entity keys.
    const BATCH: usize = 500;
    let mut assignments = Vec::new();
    let mut removals = Vec::new();
    for (key, label) in labels {
        match label {
            Some(id) => assignments.push(json!([key, id])),
            None => removals.push(key),
        }
    }
    for batch in assignments.chunks(BATCH) {
        let mut params = scope.params();
        params["rows"] = json!(batch);
        query(
            graph,
            "UNWIND $rows AS row WITH row
             MATCH (e:_Entity {entity_key: row[0]})
             WHERE ($global AND e.is_global = true)
                OR (NOT $global AND e.project_id = $project AND e.is_global = false)
             SET e.cluster_id = row[1]",
            &params,
        )?;
    }
    for batch in removals.chunks(BATCH) {
        let mut params = scope.params();
        params["keys"] = json!(batch);
        query(
            graph,
            "UNWIND $keys AS key WITH key
             MATCH (e:_Entity {entity_key: key})
             WHERE ($global AND e.is_global = true)
                OR (NOT $global AND e.project_id = $project AND e.is_global = false)
             REMOVE e.cluster_id",
            &params,
        )?;
    }
    Ok(())
}

pub(super) async fn embedding(binding: &EmbeddingServingBinding, name: String) -> Result<Vec<f32>> {
    let mut config = binding.config.clone();
    config.query_prefix = None;
    let dim = binding.dim;
    tokio::task::spawn_blocking(move || embed(&config, &name, dim))
        .await
        .map_err(|_| StoreError::Embedding)?
        .ok_or(StoreError::Embedding)
}

pub(super) struct ExistingRelation {
    pub(super) stored: Relation,
    pub(super) display: Relation,
}

pub(super) fn existing_relations(
    graph: &mut GraphClient,
    scope: GraphScope,
    keys: &[String],
) -> Result<Vec<ExistingRelation>> {
    let mut params = scope.params();
    params["keys"] = json!(keys);
    let rows = query(
        graph,
        "MATCH (a:_Entity)-[r]->(b:_Entity)
        WHERE (a.entity_key IN $keys OR b.entity_key IN $keys) AND type(r) <> 'CO_OCCURS'
          AND a.project_id = $project AND a.is_global = $global
          AND b.project_id = $project AND b.is_global = $global
        RETURN DISTINCT a.entity_key AS a, b.entity_key AS b, type(r) AS kind,
                        a.name AS source, b.name AS destination
        ORDER BY a, b, kind",
        &params,
    )?;
    Ok(rows
        .iter()
        .filter_map(|row| {
            let kind = row["kind"].as_str()?.to_owned();
            Some(ExistingRelation {
                stored: Relation {
                    source: row["a"].as_str()?.to_owned(),
                    kind: kind.clone(),
                    destination: row["b"].as_str()?.to_owned(),
                },
                display: Relation {
                    source: row["source"].as_str()?.to_owned(),
                    kind,
                    destination: row["destination"].as_str()?.to_owned(),
                },
            })
        })
        .collect())
}

pub(super) struct GraphUpdate {
    pub(super) memory: Uuid,
    pub(super) owner: Uuid,
    pub(super) scope: GraphScope,
    pub(super) entities: Vec<Entity>,
    pub(super) relations: Vec<Relation>,
    pub(super) outdated: Vec<Relation>,
    pub(super) vectors: Vectors,
    pub(super) weighted: bool,
}

impl GraphUpdate {
    pub(super) fn write(&self, graph: &mut GraphClient, errors: &mut Vec<String>) -> Result<()> {
        let mut params = self.scope.params();
        for relation in &self.outdated {
            if identifier(&relation.kind) && relation.kind != "CO_OCCURS" {
                params["source"] = json!(relation.source);
                params["destination"] = json!(relation.destination);
                query(graph, &format!("MATCH (a:_Entity {{entity_key: $source}})-[r:{}]->(b:_Entity {{entity_key: $destination}})
                    WHERE a.project_id = $project AND a.is_global = $global
                      AND b.project_id = $project AND b.is_global = $global DELETE r", relation.kind), &params)?;
            }
        }
        for entity in &self.entities {
            let mut label = entity.kind.to_ascii_lowercase();
            if let Some(first) = label.get_mut(..1) {
                first.make_ascii_uppercase();
            }
            if !identifier(&label) || matches!(label.as_str(), "Memory" | "Codesymbol" | "_entity")
            {
                errors.push("merge_node:Invalid entity label".to_owned());
                continue;
            }
            params["key"] = json!(entity.key);
            params["name"] = json!(entity.name);
            params["kind"] = json!(entity.kind);
            query(
                graph,
                &format!(
                    "MERGE (e:_Entity {{entity_key: $key}})
                ON CREATE SET e.created_at = timestamp()
                SET e.name = $name, e.entity_type = $kind, e.project_id = $project,
                    e.is_global = $global, e.updated_at = timestamp(), e:{label}"
                ),
                &params,
            )?;
            if let Some(vector) = self.vectors.get(&entity.key) {
                set_vector(graph, &entity.key, vector)?;
            }
        }
        for relation in &self.relations {
            self.write_relation(graph, relation, &mut params)?;
        }
        params["memory"] = json!(self.memory.to_string());
        params["owner"] = json!(self.owner.to_string());
        params["keys"] = json!(
            self.entities
                .iter()
                .map(|entity| &entity.key)
                .collect::<Vec<_>>()
        );
        query(
            graph,
            "MERGE (m:Memory {memory_id: $memory})
            ON CREATE SET m.created_at = timestamp()
            SET m.project_id = $owner, m.is_global = $global, m.updated_at = timestamp()
            WITH m UNWIND $keys AS key WITH m, key
            MATCH (e:_Entity {entity_key: key})
            WHERE e.project_id = $project AND e.is_global = $global
            MERGE (e)-[:MENTIONED_IN]->(m)",
            &params,
        )?;
        Ok(())
    }

    fn write_relation(
        &self,
        graph: &mut GraphClient,
        relation: &Relation,
        params: &mut Value,
    ) -> Result<()> {
        params["source"] = json!(relation.source);
        params["destination"] = json!(relation.destination);
        let weight = self
            .weighted
            .then(|| {
                cosine(
                    self.vectors.get(&relation.source)?,
                    self.vectors.get(&relation.destination)?,
                )
            })
            .flatten();
        let set_weight = if let Some(weight) = weight {
            params["weight"] = json!(weight.max(0.0));
            " SET r.weight = $weight, r.count = coalesce(r.count, 0) + 1, r.updated_at = timestamp()"
        } else {
            ""
        };
        query(graph, &format!("MATCH (a:_Entity {{entity_key: $source}}), (b:_Entity {{entity_key: $destination}})
            WHERE a.project_id = $project AND a.is_global = $global
              AND b.project_id = $project AND b.is_global = $global
            MERGE (a)-[r:{}]->(b){set_weight}", relation.kind), params)?;
        Ok(())
    }
}

pub(super) fn set_vector(graph: &mut GraphClient, key: &str, vector: &[f32]) -> Result<()> {
    query(
        graph,
        "MATCH (e:_Entity {entity_key: $key})
        SET e.embedding = vecf32($vector), e.embedding_dim = $dim",
        &json!({"key": key, "vector": vector, "dim": vector.len()}),
    )?;
    Ok(())
}

pub(super) fn ensure_vector_index(graph: &mut GraphClient, dim: u32) -> Result<()> {
    let params = [("dim".to_owned(), dim.to_string())].into_iter().collect();
    match graph.query_with_socket_budget(
        "CREATE VECTOR INDEX FOR (e:_Entity) ON (e.embedding)
        OPTIONS {dimension: $dim, similarityFunction: 'cosine'}",
        Some(params),
        GRAPH_TIMEOUT,
    ) {
        Ok(_) => Ok(()),
        Err(error)
            if error
                .to_string()
                .to_ascii_lowercase()
                .contains("already indexed")
                || error
                    .to_string()
                    .to_ascii_lowercase()
                    .contains("already exists") =>
        {
            Ok(())
        }
        Err(_) => Err(UNAVAILABLE),
    }
}

pub(super) fn drop_vector_index(graph: &mut GraphClient) -> Result<()> {
    match graph.query_with_socket_budget(
        "DROP VECTOR INDEX FOR (e:_Entity) ON (e.embedding)",
        None,
        GRAPH_TIMEOUT,
    ) {
        Ok(_) => Ok(()),
        Err(error)
            if error
                .to_string()
                .to_ascii_lowercase()
                .contains("not indexed")
                || error
                    .to_string()
                    .to_ascii_lowercase()
                    .contains("does not exist") =>
        {
            Ok(())
        }
        Err(_) => Err(UNAVAILABLE),
    }
}
