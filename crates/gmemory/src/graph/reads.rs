use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use gobby_core::falkor::GraphClient;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{GraphQueryError, VECTOR_QUERY, nonempty};
use crate::{
    config::GraphRead,
    search::{embed, open_graph, run_cypher},
    store::{MemoryStore, Result as StoreResult},
};

type Result<T> = std::result::Result<T, ReadError>;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const BACKING: &str = "UNWIND $keys AS entity_key
    MATCH (e:_Entity {entity_key: entity_key})-[:MENTIONED_IN]->(m:Memory)
    WHERE ((e.project_id = $project_id AND e.is_global = false) OR e.is_global = true)
      AND ((m.project_id = $project_id AND m.is_global = false) OR m.is_global = true)
    RETURN e.entity_key AS entity_key, collect(DISTINCT m.memory_id) AS memory_ids";
const SUBSTRING: &str = "MATCH (n:_Entity) WHERE toLower(n.name) CONTAINS toLower($query)
    AND ((n.project_id = $project_id AND n.is_global = false) OR n.is_global = true)
    RETURN n.entity_key AS entity_key, n.name AS name, n.entity_type AS entity_type,
           n.project_id AS project_id, labels(n) AS labels, properties(n) AS props
    LIMIT $limit";

/// Why a graph read produced no answer.
#[derive(Debug)]
pub(crate) enum ReadError {
    /// The graph store could not be reached.
    Unreachable(GraphQueryError),
    /// A reachable graph store failed the read.
    Failed(GraphQueryError),
    /// The database lookup of the entities' active memories failed.
    Backing,
    /// The requested entity is absent or outside the caller's scope.
    NotFound,
}

impl From<GraphQueryError> for ReadError {
    fn from(error: GraphQueryError) -> Self {
        match error {
            GraphQueryError::Rejected => Self::Failed(error),
            GraphQueryError::Timeout | GraphQueryError::Unavailable => Self::Unreachable(error),
        }
    }
}

/// Which graph rows a read may show.
pub(crate) enum Scope {
    /// The caller's selector: one project's own rows, or global rows when absent.
    Selector(Option<String>),
    /// A confined caller: its project's rows and global rows.
    Confined(String),
}

impl Scope {
    fn project(&self) -> Option<&str> {
        match self {
            Self::Selector(project) => project.as_deref(),
            Self::Confined(project) => Some(project),
        }
    }

    fn params(&self) -> Value {
        json!({
            "project_id": self.project(),
            "is_global": self.project().is_none(),
            "include_global": matches!(self, Self::Confined(_)),
        })
    }
}

/// The entity `n` predicate over `$is_global`, `$include_global` and `$project_id`.
const ENTITY_SCOPE: &str = "((($is_global OR $include_global) AND n.is_global = true)
               OR (NOT $is_global AND n.project_id = $project_id AND n.is_global = false))";

#[derive(Default)]
struct EntityGraph {
    entities: Vec<Value>,
    relationships: Vec<Value>,
}

pub(crate) async fn entities(
    store: &MemoryStore,
    config: GraphRead,
    scope: Scope,
    limit: i64,
    relationship_limit: i64,
) -> Result<Value> {
    visualize(store, config, scope, move |client, scope| {
        let mut params = scope.params();
        params["limit"] = json!(limit);
        let rows = run_cypher(
            client,
            &format!(
                "MATCH (n:_Entity) WHERE {ENTITY_SCOPE}
             RETURN n.entity_key AS entity_key, n.name AS name, n.entity_type AS entity_type,
                    n.project_id AS project_id, properties(n) AS props
             ORDER BY n.updated_at DESC LIMIT $limit"
            ),
            &params,
            None,
        )?;
        let mut graph = EntityGraph::default();
        let mut seen = HashSet::new();
        for row in &rows {
            if let (Some(key), Some(name)) = (nonempty(row, "entity_key"), nonempty(row, "name"))
                && seen.insert(key)
            {
                graph.entities.push(entity(
                    key,
                    name,
                    &row["props"],
                    &row["entity_type"],
                    &row["project_id"],
                ));
            }
        }
        if !seen.is_empty() {
            let rows = run_cypher(
                client,
                "MATCH (a:_Entity)-[r]->(b:_Entity)
                 WHERE a.entity_key IN $keys AND b.entity_key IN $keys
                 RETURN a.entity_key AS source_key, b.entity_key AS target_key,
                        type(r) AS rel_type, properties(r) AS props
                 ORDER BY r.updated_at DESC LIMIT $limit",
                &json!({"keys": seen, "limit": relationship_limit}),
                None,
            )?;
            for row in &rows {
                if let (Some(source), Some(target)) =
                    (nonempty(row, "source_key"), nonempty(row, "target_key"))
                    && seen.contains(source)
                    && seen.contains(target)
                {
                    graph
                        .relationships
                        .push(relationship(source, target, row, "props"));
                }
            }
        }
        Ok(graph)
    })
    .await
}

pub(crate) async fn neighbors(
    store: &MemoryStore,
    config: GraphRead,
    scope: Scope,
    key: String,
) -> Result<Value> {
    visualize(store, config, scope, move |client, scope| {
        let mut params = scope.params();
        params["key"] = json!(key);
        let rows = run_cypher(
            client,
            &format!(
                "MATCH (n:_Entity {{entity_key: $key}})-[r]-(b:_Entity)
             WHERE {ENTITY_SCOPE}
               AND (b.is_global = true OR (b.project_id = $project_id AND b.is_global = false))
             RETURN n.entity_key AS source_key, b.entity_key AS target_key,
                    b.name AS target_name, properties(b) AS target_props,
                    type(r) AS rel_type, properties(r) AS rel_props,
                    startNode(r) = n AS is_outgoing
             LIMIT 50"
            ),
            &params,
            None,
        )?;
        let mut graph = EntityGraph::default();
        let mut seen = HashSet::new();
        for row in &rows {
            if let (Some(target), Some(name)) =
                (nonempty(row, "target_key"), nonempty(row, "target_name"))
                && seen.insert(target)
            {
                graph.entities.push(entity(
                    target,
                    name,
                    &row["target_props"],
                    &Value::Null,
                    &Value::Null,
                ));
            }
            if let (Some(source), Some(target)) =
                (nonempty(row, "source_key"), nonempty(row, "target_key"))
            {
                let (from, to) = if row["is_outgoing"].as_bool().unwrap_or(true) {
                    (source, target)
                } else {
                    (target, source)
                };
                graph
                    .relationships
                    .push(relationship(from, to, row, "rel_props"));
            }
        }
        if !seen.contains(key.as_str()) {
            let center = run_cypher(
                client,
                &format!(
                    "MATCH (n:_Entity {{entity_key: $key}}) WHERE {ENTITY_SCOPE}
                 RETURN n.name AS name, properties(n) AS props LIMIT 1"
                ),
                &params,
                None,
            )?;
            match center.first() {
                Some(row) => graph.entities.push(entity(
                    &key,
                    nonempty(row, "name").unwrap_or(&key),
                    &row["props"],
                    &Value::Null,
                    &Value::Null,
                )),
                // A confined caller gets one refusal for an absent and a foreign center.
                None if matches!(scope, Scope::Confined(_)) => return Err(ReadError::NotFound),
                None => {}
            }
        }
        Ok(graph)
    })
    .await
}

async fn visualize(
    store: &MemoryStore,
    config: GraphRead,
    scope: Scope,
    read: impl FnOnce(&mut GraphClient, &Scope) -> Result<EntityGraph> + Send + 'static,
) -> Result<Value> {
    // A confined caller never sees entities whose active backing could not be checked.
    let confined = matches!(scope, Scope::Confined(_));
    let (mut graph, backing, project_id) = blocking(move || {
        let mut client = open_graph(&config, CONNECT_TIMEOUT).map_err(ReadError::Unreachable)?;
        let graph = read(&mut client, &scope)?;
        let project_id = scope.project().map(str::to_owned);
        let keys: Vec<_> = graph
            .entities
            .iter()
            .filter_map(|row| nonempty(row, "entity_key"))
            .collect();
        let backing = if keys.is_empty() {
            Ok(Vec::new())
        } else {
            run_cypher(
                &mut client,
                BACKING,
                &json!({"keys": keys, "project_id": project_id}),
                None,
            )
        };
        Ok((graph, backing, project_id))
    })
    .await?;
    match backing {
        Ok(backing) => {
            if let Err(error) =
                filter_active(store, project_id.as_deref(), &mut graph, &backing).await
            {
                log::warn!("Active backing lookup failed for memory graph: {error}");
                if confined {
                    return Err(ReadError::Backing);
                }
            }
        }
        Err(failure) => {
            log::warn!("Graph backing lookup failed for memory graph");
            if confined {
                return Err(failure.into());
            }
        }
    }
    Ok(json!({"entities": graph.entities, "relationships": graph.relationships}))
}

async fn filter_active(
    store: &MemoryStore,
    project_id: Option<&str>,
    graph: &mut EntityGraph,
    backing: &[Value],
) -> StoreResult<()> {
    let links: HashMap<&str, Vec<Uuid>> = backing
        .iter()
        .filter_map(|row| {
            let key = nonempty(row, "entity_key")?;
            let ids = row["memory_ids"]
                .as_array()?
                .iter()
                .filter_map(|value| Uuid::parse_str(value.as_str()?).ok())
                .collect();
            Some((key, ids))
        })
        .collect();
    let ids: Vec<Uuid> = links
        .values()
        .flatten()
        .copied()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let mut previews = HashMap::new();
    if !ids.is_empty() {
        let connection = store.pool().get().await?;
        let rows = connection
            .query(
                "SELECT id, content FROM memories
             WHERE id = ANY($1) AND deleted_at IS NULL
               AND ($2::text IS NULL OR project_id = $2::text::uuid OR is_global)
             ORDER BY updated_at DESC NULLS LAST",
                &[&ids, &project_id],
            )
            .await?;
        for (rank, row) in rows.iter().enumerate() {
            previews.insert(
                row.try_get::<_, Uuid>("id")?,
                (rank, row.try_get::<_, &str>("content")?.to_owned()),
            );
        }
    }
    let mut visible = HashSet::new();
    graph.entities.retain_mut(|row| {
        let Some(key) = nonempty(row, "entity_key") else {
            return false;
        };
        let active: Vec<_> = links
            .get(key)
            .into_iter()
            .flatten()
            .filter_map(|id| previews.get(id))
            .collect();
        let Some((_, content)) = active.iter().copied().min_by_key(|(rank, _)| *rank) else {
            return false;
        };
        visible.insert(key.to_owned());
        row["memory_count"] = json!(active.len());
        row["memory_preview"] = json!(preview(content));
        true
    });
    graph.relationships.retain(|row| {
        ["source_key", "target_key"]
            .iter()
            .all(|key| nonempty(row, key).is_some_and(|id| visible.contains(id)))
    });
    Ok(())
}

fn preview(content: &str) -> Option<String> {
    const LIMIT: usize = 200;
    let collapsed = content.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    if let Some((end, _)) = collapsed.char_indices().nth(LIMIT) {
        let last = collapsed[..end].char_indices().next_back()?.0;
        return Some(format!("{}…", collapsed[..last].trim_end()));
    }
    Some(collapsed)
}

fn entity(key: &str, name: &str, props: &Value, entity_type: &Value, project: &Value) -> Value {
    json!({
        "entity_key": key, "name": name,
        "entity_type": entity_type.as_str().filter(|kind| !kind.is_empty())
            .or_else(|| nonempty(props, "entity_type")).unwrap_or("entity"),
        "project_id": if project.is_null() { &props["project_id"] } else { project },
        "properties": clean_props(props),
    })
}

fn relationship(source: &str, target: &str, row: &Value, props: &str) -> Value {
    json!({
        "source_key": source, "target_key": target,
        "type": nonempty(row, "rel_type").unwrap_or("RELATED"),
        "properties": clean_props(&row[props]),
    })
}

fn clean_props(props: &Value) -> Value {
    Value::Object(
        props
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(key, value)| {
                key.as_str() != "embedding"
                    && value.as_array().is_none_or(|items| items.len() <= 20)
            })
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    )
}

pub(crate) async fn counts(config: GraphRead, scope: Scope) -> Result<Value> {
    blocking(move || {
        const NODE: &str = "WHERE n.project_id = $project_id OR n.project = $project_id";
        // Each count's pattern, its selector filter, the counted variable, and the
        // endpoints a confined caller must be able to see.
        let counts: [(&str, &str, &str, &str, &[&str]); 8] = [
            ("total_nodes", "MATCH (n)", NODE, "n", &["n"]),
            ("memory_nodes", "MATCH (n:Memory)", NODE, "n", &["n"]),
            ("entity_nodes", "MATCH (n:_Entity)", NODE, "n", &["n"]),
            ("code_symbol_nodes", "MATCH (n:CodeSymbol)", "WHERE n.project = $project_id", "n", &["n"]),
            ("relationships", "MATCH (a)-[r]->(b)",
                "WHERE a.project_id = $project_id OR b.project_id = $project_id OR a.project = $project_id OR b.project = $project_id", "r", &["a", "b"]),
            ("entity_relationships", "MATCH (a:_Entity)-[r]->(b:_Entity)",
                "WHERE a.project_id = $project_id AND b.project_id = $project_id", "r", &["a", "b"]),
            ("mentioned_in_relationships", "MATCH (e:_Entity)-[r:MENTIONED_IN]->(m:Memory)",
                "WHERE e.project_id = $project_id AND m.project_id = $project_id", "r", &["e", "m"]),
            ("relates_to_code_relationships", "MATCH (e:_Entity)-[r:RELATES_TO_CODE]->(c:CodeSymbol)",
                "WHERE e.project_id = $project_id OR c.project_id = $project_id OR c.project = $project_id", "r", &["e", "c"]),
        ];
        let mut client = open_graph(&config, CONNECT_TIMEOUT).map_err(ReadError::Unreachable)?;
        let project_id = scope.project();
        let params = if project_id.is_some() { json!({"project_id": project_id}) } else { json!({}) };
        let mut result = json!({"graph": config.name, "project_id": project_id});
        for (key, pattern, selector, counted, endpoints) in counts {
            let filter = match &scope {
                Scope::Selector(None) => String::new(),
                Scope::Selector(Some(_)) => selector.to_owned(),
                Scope::Confined(_) => format!("WHERE {}", endpoints.iter().map(|node| format!(
                    "({node}.is_global = true OR {node}.project_id = $project_id OR {node}.project = $project_id)"
                )).collect::<Vec<_>>().join(" AND ")),
            };
            let rows = run_cypher(&mut client, &format!("{pattern} {filter} RETURN count({counted}) AS total"), &params, None)?;
            result[key] = json!(rows.first().and_then(|row| row["total"].as_i64()).unwrap_or(0));
        }
        Ok(result)
    }).await
}

pub(super) async fn search(
    store: &MemoryStore,
    project_id: &str,
    query: &str,
    limit: i64,
) -> Value {
    search_in(store, Some(project_id), query, limit).await
}

/// Entities in `project_id` plus global ones. No project keeps global entities only, as
/// Python's `search_graph` does (reader.py:197-203).
pub(crate) async fn search_in(
    store: &MemoryStore,
    project_id: Option<&str>,
    query: &str,
    limit: i64,
) -> Value {
    let mut settings = store.settings();
    let Some(config) = settings.graph() else {
        return json!({"success": true, "results": []});
    };
    let vector = settings
        .vector(store.pool())
        .await
        .and_then(|vector| vector.embedding);
    let project_id = project_id.map(str::to_owned);
    let query = query.to_owned();
    let result = blocking(move || {
        let mut client = open_graph(&config, CONNECT_TIMEOUT).map_err(ReadError::Unreachable)?;
        let allowed = |row: &Value| {
            row["project_id"].is_null() || row["project_id"].as_str() == project_id.as_deref()
        };
        if let Some(embedding) =
            vector.and_then(|binding| embed(&binding.config, &query, binding.dim))
            && let Ok(mut rows) = run_cypher(
                &mut client,
                VECTOR_QUERY,
                &json!({
                    "embedding": embedding, "dim": embedding.len(), "project_id": project_id,
                    "include_global": true, "limit": limit, "min_score": 0.3,
                }),
                None,
            )
        {
            rows.retain(|row| {
                allowed(row)
                    && nonempty(row, "entity_key").is_some()
                    && nonempty(row, "name").is_some()
            });
            if !rows.is_empty() {
                for row in &mut rows {
                    if nonempty(row, "entity_type").is_none() {
                        row["entity_type"] = json!("entity");
                    }
                }
                return Ok(rows);
            }
        }
        let mut rows = run_cypher(
            &mut client,
            SUBSTRING,
            &json!({
                "query": query, "project_id": project_id, "limit": limit,
            }),
            None,
        )?;
        rows.retain(allowed);
        Ok(rows)
    })
    .await;
    match result {
        Ok(results) => json!({"success": true, "results": results}),
        // An unreachable graph store keeps its existing empty answer.
        Err(error @ ReadError::Unreachable(_)) => {
            log::warn!("Knowledge graph search failed: {error:?}");
            json!({"success": true, "results": []})
        }
        Err(error) => {
            log::warn!("Knowledge graph search failed: {error:?}");
            json!({"success": false, "error": "Knowledge graph search failed"})
        }
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| ReadError::Failed(GraphQueryError::Unavailable))?
}
