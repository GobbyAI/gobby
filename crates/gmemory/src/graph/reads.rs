use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use gobby_core::{falkor::GraphClient, project::GLOBAL_PROJECT_ID};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{GraphQueryError, VECTOR_QUERY, nonempty};
use crate::{
    config::GraphRead,
    mcp::surface::class,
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
/// Every memory link of the entities, whatever scope the graph stores: PostgreSQL decides.
const MEMORY_LINKS: &str = "UNWIND $keys AS entity_key
    MATCH (:_Entity {entity_key: entity_key})-[:MENTIONED_IN]->(m:Memory)
    RETURN entity_key, collect(DISTINCT m.memory_id) AS memory_ids";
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
}

impl From<GraphQueryError> for ReadError {
    fn from(error: GraphQueryError) -> Self {
        match error {
            GraphQueryError::Rejected => Self::Failed(error),
            GraphQueryError::Timeout | GraphQueryError::Unavailable => Self::Unreachable(error),
        }
    }
}

/// The entity scope parameters for the caller's selector: one project's own rows, or global
/// rows when absent.
fn params(project: Option<&str>) -> Value {
    json!({"project_id": project, "is_global": project.is_none()})
}

/// The entity `n` predicate over `$is_global` and `$project_id`.
const ENTITY_SCOPE: &str = "(($is_global AND n.is_global = true)
               OR (NOT $is_global AND n.project_id = $project_id AND n.is_global = false))";

#[derive(Default)]
struct EntityGraph {
    entities: Vec<Value>,
    relationships: Vec<Value>,
}

pub(crate) async fn entities(
    store: &MemoryStore,
    config: GraphRead,
    project: Option<String>,
    limit: i64,
    relationship_limit: i64,
) -> Result<Value> {
    visualize(store, config, project, move |client, project| {
        let mut params = params(project);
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
    project: Option<String>,
    key: String,
) -> Result<Value> {
    visualize(store, config, project, move |client, project| {
        let mut params = params(project);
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
            if let Some(row) = center.first() {
                graph.entities.push(entity(
                    &key,
                    nonempty(row, "name").unwrap_or(&key),
                    &row["props"],
                    &Value::Null,
                    &Value::Null,
                ));
            }
        }
        Ok(graph)
    })
    .await
}

async fn visualize(
    store: &MemoryStore,
    config: GraphRead,
    project_id: Option<String>,
    read: impl FnOnce(&mut GraphClient, Option<&str>) -> Result<EntityGraph> + Send + 'static,
) -> Result<Value> {
    let (mut graph, backing, project_id) = blocking(move || {
        let mut client = open_graph(&config, CONNECT_TIMEOUT).map_err(ReadError::Unreachable)?;
        let graph = read(&mut client, project_id.as_deref())?;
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
    // No caller sees entities whose active backing could not be checked: the memory store
    // decides visibility. Python serves the unfiltered graph here; Rust refuses instead.
    match backing {
        Ok(backing) => {
            if let Err(error) =
                filter_active(store, project_id.as_deref(), &mut graph, &backing).await
            {
                tracing::warn!(
                    error_class = class(&error),
                    "Active backing lookup failed for memory graph"
                );
                return Err(ReadError::Backing);
            }
        }
        Err(cause) => {
            tracing::warn!(error_class = ?cause, "Graph backing lookup failed for memory graph");
            return Err(ReadError::Backing);
        }
    }
    Ok(json!({"entities": graph.entities, "relationships": graph.relationships}))
}

fn memory_links(rows: &[Value]) -> HashMap<&str, Vec<Uuid>> {
    rows.iter()
        .filter_map(|row| {
            let key = nonempty(row, "entity_key")?;
            let ids = row["memory_ids"]
                .as_array()?
                .iter()
                .filter_map(|value| Uuid::parse_str(value.as_str()?).ok())
                .collect();
            Some((key, ids))
        })
        .collect()
}

async fn filter_active(
    store: &MemoryStore,
    project_id: Option<&str>,
    graph: &mut EntityGraph,
    backing: &[Value],
) -> StoreResult<()> {
    let links = memory_links(backing);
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

/// Whitespace as Python's `str.isspace` sees it: Unicode White_Space plus the information
/// separators U+001C..U+001F.
fn is_python_space(ch: char) -> bool {
    ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch)
}

fn preview(content: &str) -> Option<String> {
    const LIMIT: usize = 200;
    let collapsed = content
        .split(is_python_space)
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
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

pub(crate) async fn counts(config: GraphRead, project_id: Option<String>) -> Result<Value> {
    blocking(move || {
        const NODE: &str = "WHERE n.project_id = $project_id OR n.project = $project_id";
        // Each count's pattern, its selector filter, and the counted variable.
        let counts: [(&str, &str, &str, &str); 8] = [
            ("total_nodes", "MATCH (n)", NODE, "n"),
            ("memory_nodes", "MATCH (n:Memory)", NODE, "n"),
            ("entity_nodes", "MATCH (n:_Entity)", NODE, "n"),
            ("code_symbol_nodes", "MATCH (n:CodeSymbol)", "WHERE n.project = $project_id", "n"),
            ("relationships", "MATCH (a)-[r]->(b)",
                "WHERE a.project_id = $project_id OR b.project_id = $project_id OR a.project = $project_id OR b.project = $project_id", "r"),
            ("entity_relationships", "MATCH (a:_Entity)-[r]->(b:_Entity)",
                "WHERE a.project_id = $project_id AND b.project_id = $project_id", "r"),
            ("mentioned_in_relationships", "MATCH (e:_Entity)-[r:MENTIONED_IN]->(m:Memory)",
                "WHERE e.project_id = $project_id AND m.project_id = $project_id", "r"),
            ("relates_to_code_relationships", "MATCH (e:_Entity)-[r:RELATES_TO_CODE]->(c:CodeSymbol)",
                "WHERE e.project_id = $project_id OR c.project_id = $project_id OR c.project = $project_id", "r"),
        ];
        let mut client = open_graph(&config, CONNECT_TIMEOUT).map_err(ReadError::Unreachable)?;
        let params = if project_id.is_some() { json!({"project_id": project_id}) } else { json!({}) };
        let mut result = json!({"graph": config.name, "project_id": project_id});
        for (key, pattern, selector, counted) in counts {
            let filter = if project_id.is_some() { selector } else { "" };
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

/// Entities in `project_id` plus global ones; without a project, global ones only. Python asks
/// for global entities too, but its filter drops them (reader.py:957-962).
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
    let Ok(config) = config.resolve(store.family_context()).await else {
        tracing::warn!("Knowledge graph search credential unavailable");
        return json!({"success": true, "results": []});
    };
    let vector = settings
        .vector(store.pool())
        .await
        .and_then(|vector| vector.embedding);
    let caller = project_id;
    let project_id = project_id.map(str::to_owned);
    let query = query.to_owned();
    let found = blocking(move || {
        let mut client = open_graph(&config, CONNECT_TIMEOUT).map_err(ReadError::Unreachable)?;
        // Beside the caller's entities both queries return global ones, which the writers store
        // under the fixed global project.
        let allowed = |row: &Value| {
            row["project_id"].is_null()
                || row["project_id"] == GLOBAL_PROJECT_ID
                || row["project_id"].as_str() == project_id.as_deref()
        };
        let mut rows = Vec::new();
        if let Some(embedding) =
            vector.and_then(|binding| embed(&binding.config, &query, binding.dim))
            && let Ok(similar) = run_cypher(
                &mut client,
                VECTOR_QUERY,
                &json!({
                    "embedding": embedding, "dim": embedding.len(), "project_id": project_id,
                    "include_global": true, "limit": limit, "min_score": 0.3,
                }),
                None,
            )
        {
            rows = similar;
            rows.retain(|row| {
                allowed(row)
                    && nonempty(row, "entity_key").is_some()
                    && nonempty(row, "name").is_some()
            });
            for row in &mut rows {
                if nonempty(row, "entity_type").is_none() {
                    row["entity_type"] = json!("entity");
                }
            }
        }
        if rows.is_empty() {
            rows = run_cypher(
                &mut client,
                SUBSTRING,
                &json!({
                    "query": query, "project_id": project_id, "limit": limit,
                }),
                None,
            )?;
            rows.retain(allowed);
        }
        let keys: Vec<_> = rows
            .iter()
            .filter_map(|row| nonempty(row, "entity_key"))
            .collect();
        let links = if keys.is_empty() {
            Vec::new()
        } else {
            run_cypher(&mut client, MEMORY_LINKS, &json!({"keys": keys}), None)?
        };
        Ok((rows, links))
    })
    .await;
    let (mut rows, links) = match found {
        Ok(found) => found,
        Err(cause) => {
            tracing::warn!(error_class = ?cause, "Knowledge graph search failed");
            return json!({"success": true, "results": []});
        }
    };
    if let Err(error) = keep_visible(store, caller, &mut rows, &links).await {
        tracing::warn!(
            error_class = class(&error),
            "Memory scope lookup failed for knowledge graph search"
        );
        return json!({"success": true, "results": []});
    }
    json!({"success": true, "results": rows})
}

/// Keeps the entities PostgreSQL lets the caller see. The caller's own entity goes only when it
/// has memories and all of them belong elsewhere; without one it stays, as in Python. Any other
/// entity needs a current memory that is global.
async fn keep_visible(
    store: &MemoryStore,
    project_id: Option<&str>,
    rows: &mut Vec<Value>,
    links: &[Value],
) -> StoreResult<()> {
    let links = memory_links(links);
    let ids: Vec<Uuid> = links.values().flatten().copied().collect();
    let mut scopes: HashMap<Uuid, (bool, bool)> = HashMap::new();
    if !ids.is_empty() {
        let connection = store.pool().get().await?;
        for row in connection
            .query(
                "SELECT id, is_global AND deleted_at IS NULL AS shared,
                        is_global OR COALESCE(project_id = $2::text::uuid, false) AS visible
                 FROM memories WHERE id = ANY($1)",
                &[&ids, &project_id],
            )
            .await?
        {
            scopes.insert(
                row.try_get("id")?,
                (row.try_get("shared")?, row.try_get("visible")?),
            );
        }
    }
    rows.retain(|row| {
        let known: Vec<_> = nonempty(row, "entity_key")
            .and_then(|key| links.get(key))
            .into_iter()
            .flatten()
            .filter_map(|id| scopes.get(id))
            .collect();
        if project_id.is_some() && row["project_id"].as_str() == project_id {
            known.is_empty() || known.iter().any(|(_, visible)| *visible)
        } else {
            known.iter().any(|(shared, _)| *shared)
        }
    });
    Ok(())
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| ReadError::Failed(GraphQueryError::Unavailable))?
}

#[cfg(test)]
#[path = "reads/tests.rs"]
mod tests;
