use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, Error};

#[derive(Clone, Copy)]
pub enum DependencyDirection {
    Blockers,
    Blocking,
    Both,
}

pub async fn dependency_tree(
    client: &Client,
    task_id: &str,
    direction: DependencyDirection,
    depth: usize,
) -> Result<Value, Error> {
    tree(client, task_id, direction, depth, false, None).await
}

/// The tree with each node's ref, title and type. With a project, an edge to a task of
/// another project is left out before the walk, so nothing behind it is reached either.
pub async fn enriched_dependency_tree(
    client: &Client,
    task_id: &str,
    direction: DependencyDirection,
    depth: usize,
    project: Option<&str>,
) -> Result<Value, Error> {
    tree(client, task_id, direction, depth, true, project).await
}

/// The walk's SQL. `scoped` holds each edge's far end to the project `$6`.
fn tree_sql(scoped: bool) -> String {
    let far_end = |column: &str| {
        if !scoped {
            return String::new();
        }
        format!(
            "
                  AND EXISTS (SELECT 1 FROM tasks far WHERE far.id = d.{column}
                    AND far.project_id = $6::text::uuid)"
        )
    };
    let (blockers, blocking) = (far_end("depends_on"), far_end("task_id"));
    format!(
        "WITH RECURSIVE walk(id, upstream, path, depth) AS (
            SELECT $1::text::uuid, NULL::bool, ARRAY[]::integer[], 0::bigint
            UNION ALL
            SELECT edge.target, edge.upstream, w.path || edge.id, w.depth + 1
            FROM walk w
            CROSS JOIN LATERAL (
                SELECT d.depends_on AS target, true AS upstream, d.id
                FROM task_dependencies d
                WHERE d.task_id = w.id AND $2::bool AND w.upstream IS DISTINCT FROM false
                  AND d.dep_type = 'blocks'{blockers}
                UNION ALL
                SELECT d.task_id AS target, false AS upstream, d.id
                FROM task_dependencies d
                WHERE d.depends_on = w.id AND $3::bool AND w.upstream IS DISTINCT FROM true
                  AND d.dep_type = 'blocks'{blocking}
            ) edge
            WHERE w.depth < $4
        )
        SELECT w.id::text, w.upstream, w.path, w.depth, t.seq_num, t.title, t.task_type
        FROM walk w LEFT JOIN tasks t ON $5::bool AND t.id = w.id
        ORDER BY w.depth DESC, w.path, w.upstream"
    )
}

async fn tree(
    client: &Client,
    task_id: &str,
    direction: DependencyDirection,
    depth: usize,
    enrich: bool,
    project: Option<&str>,
) -> Result<Value, Error> {
    let upstream = !matches!(direction, DependencyDirection::Blocking);
    let downstream = !matches!(direction, DependencyDirection::Blockers);
    let max_depth = i64::try_from(depth).unwrap_or(i64::MAX);
    let sql = tree_sql(project.is_some());
    let mut params: Vec<&(dyn ToSql + Sync)> =
        vec![&task_id, &upstream, &downstream, &max_depth, &enrich];
    if let Some(project) = &project {
        params.push(project);
    }
    let rows = client.query(&sql, &params).await?;
    type Branches = (Vec<Value>, Vec<Value>);
    let mut pending: HashMap<(Option<bool>, Vec<i32>), Branches> = HashMap::new();
    let mut root = Value::Null;
    for row in rows {
        let id: String = row.try_get(0)?;
        let upstream: Option<bool> = row.try_get(1)?;
        let mut path: Vec<i32> = row.try_get(2)?;
        let level: i64 = row.try_get(3)?;
        let mut node = json!({"id": if path.is_empty() { task_id } else { &id }});
        if level == max_depth {
            node["_truncated"] = json!(true);
        }
        let (blockers, blocking) = pending
            .remove(&(upstream, path.clone()))
            .unwrap_or_default();
        if !blockers.is_empty() {
            node["blockers"] = Value::Array(blockers);
        }
        if !blocking.is_empty() {
            node["blocking"] = Value::Array(blocking);
        }
        // Python names each node once the tree is built (`tasks_dependency_routes.py:60-84`),
        // so its identity follows the tree keys.
        if let Some(title) = row.try_get::<_, Option<String>>(5)? {
            let reference = row
                .try_get::<_, Option<i32>>(4)?
                .filter(|sequence| *sequence != 0)
                .map_or_else(|| id[..8].to_owned(), |sequence| format!("#{sequence}"));
            node["ref"] = json!(reference);
            node["title"] = json!(title);
            node["task_type"] = json!(row.try_get::<_, Option<String>>(6)?);
        }
        if path.pop().is_none() {
            root = node;
        } else {
            let direction = if path.is_empty() { None } else { upstream };
            let (blockers, blocking) = pending.entry((direction, path)).or_default();
            if upstream == Some(true) {
                blockers.push(node);
            } else {
                blocking.push(node);
            }
        }
    }
    Ok(root)
}

pub async fn dependency_cycles(client: &Client) -> Result<Vec<Vec<String>>, Error> {
    let rows = client
        .query(
            "SELECT task_id::text, depends_on::text FROM task_dependencies
         WHERE dep_type = 'blocks' ORDER BY id",
            &[],
        )
        .await?;
    let mut graph: HashMap<String, Vec<String>> = HashMap::new();
    let mut targets = Vec::new();
    for row in rows {
        let from: String = row.try_get(0)?;
        let to: String = row.try_get(1)?;
        if !graph.contains_key(&from) {
            targets.push(from.clone());
        }
        graph.entry(from).or_default().push(to);
    }
    Ok(find_cycles(&graph, &targets))
}

fn find_cycles(graph: &HashMap<String, Vec<String>>, targets: &[String]) -> Vec<Vec<String>> {
    let mut visited: HashSet<&str> = HashSet::new();
    let mut active: HashMap<&str, usize> = HashMap::new();
    let mut cycles = Vec::new();
    let children = |node: &str| {
        graph
            .get(node)
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
    };
    for root in targets {
        if !visited.insert(root) {
            continue;
        }
        active.insert(root, 0);
        let mut stack = vec![(root.as_str(), children(root))];
        while let Some((node, edges)) = stack.last_mut() {
            match edges.next() {
                None => {
                    active.remove(node);
                    stack.pop();
                }
                Some(next) if visited.insert(next) => {
                    active.insert(next, stack.len());
                    stack.push((next, children(next)));
                }
                Some(next) => {
                    if let Some(&start) = active.get(next.as_str()) {
                        cycles.push(
                            stack[start..]
                                .iter()
                                .map(|(name, _)| (*name).to_owned())
                                .collect(),
                        );
                    }
                }
            }
        }
    }
    cycles
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The query as it was before it took a project.
    const UNSCOPED: &str = "WITH RECURSIVE walk(id, upstream, path, depth) AS (
            SELECT $1::text::uuid, NULL::bool, ARRAY[]::integer[], 0::bigint
            UNION ALL
            SELECT edge.target, edge.upstream, w.path || edge.id, w.depth + 1
            FROM walk w
            CROSS JOIN LATERAL (
                SELECT d.depends_on AS target, true AS upstream, d.id
                FROM task_dependencies d
                WHERE d.task_id = w.id AND $2::bool AND w.upstream IS DISTINCT FROM false
                  AND d.dep_type = 'blocks'
                UNION ALL
                SELECT d.task_id AS target, false AS upstream, d.id
                FROM task_dependencies d
                WHERE d.depends_on = w.id AND $3::bool AND w.upstream IS DISTINCT FROM true
                  AND d.dep_type = 'blocks'
            ) edge
            WHERE w.depth < $4
        )
        SELECT w.id::text, w.upstream, w.path, w.depth, t.seq_num, t.title, t.task_type
        FROM walk w LEFT JOIN tasks t ON $5::bool AND t.id = w.id
        ORDER BY w.depth DESC, w.path, w.upstream";

    #[test]
    fn the_tree_query_without_a_project_is_unchanged() {
        assert_eq!(tree_sql(false), UNSCOPED);
        assert_eq!(tree_sql(true).matches("far.project_id = $6").count(), 2);
    }
}
