use std::collections::{BTreeMap, BTreeSet};

use anyhow::Context as _;
use gobby_core::falkor::GraphClient;
use serde_json::Value;

use crate::config::Context;
use crate::graph::typed_query::{TypedQuery, TypedValue};

use super::super::GraphReadError;
use super::super::connection::with_required_core_graph;

const GRAPH_FILE_HASH_PAGE_SIZE: usize = 5_000;

pub type GraphFileHashes = BTreeMap<String, BTreeSet<String>>;

/// A project's graph versions per path: the content hashes its DEFINES edges carry and, apart,
/// those its IMPORTS edges carry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectGraphHashes {
    pub defines: GraphFileHashes,
    pub imports: GraphFileHashes,
}

impl ProjectGraphHashes {
    /// Every graph version per path, whichever edge type carries it.
    pub fn versions(&self) -> GraphFileHashes {
        let mut versions = self.defines.clone();
        for (path, hashes) in &self.imports {
            versions
                .entry(path.clone())
                .or_default()
                .extend(hashes.iter().cloned());
        }
        versions
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphFileHashRead {
    Available(ProjectGraphHashes),
    Skipped { reason: String },
}

fn graph_file_hashes_query(project_id: &str, skip: usize) -> anyhow::Result<TypedQuery> {
    Ok(TypedQuery::with_params(
        "MATCH (f:CodeFile {project: $project})-[d:DEFINES]->()
         RETURN f.path AS path, collect(DISTINCT d.content_hash) AS hashes
         ORDER BY path SKIP $skip LIMIT 5000",
        [
            ("project", TypedValue::String(project_id.to_string())),
            ("skip", TypedValue::Integer(i64::try_from(skip)?)),
        ],
    )?)
}

fn graph_import_hashes_query(project_id: &str, skip: usize) -> anyhow::Result<TypedQuery> {
    Ok(TypedQuery::with_params(
        "MATCH (f:CodeFile {project: $project})-[i:IMPORTS]->()
         RETURN f.path AS path, collect(DISTINCT i.content_hash) AS hashes
         ORDER BY path SKIP $skip LIMIT 5000",
        [
            ("project", TypedValue::String(project_id.to_string())),
            ("skip", TypedValue::Integer(i64::try_from(skip)?)),
        ],
    )?)
}

/// Reads every page of one per-path hash query; `edge` names its edge type in errors.
fn read_paged_hashes(
    client: &mut GraphClient,
    project_id: &str,
    edge: &str,
    page_query: fn(&str, usize) -> anyhow::Result<TypedQuery>,
) -> anyhow::Result<GraphFileHashes> {
    let mut files = GraphFileHashes::new();
    let mut skip = 0usize;
    loop {
        let query = page_query(project_id, skip)?;
        let rows = client.query(&query.cypher, Some(query.params))?;
        let row_count = rows.len();
        for row in rows {
            let path = row
                .get("path")
                .and_then(Value::as_str)
                .context("graph reconcile row is missing CodeFile path")?;
            let hashes = row
                .get("hashes")
                .and_then(Value::as_array)
                .with_context(|| format!("graph reconcile row is missing {edge} hashes"))?;
            files.entry(path.to_string()).or_default().extend(
                hashes
                    .iter()
                    .filter_map(Value::as_str)
                    .map(ToOwned::to_owned),
            );
        }
        if row_count < GRAPH_FILE_HASH_PAGE_SIZE {
            break;
        }
        skip = skip.saturating_add(GRAPH_FILE_HASH_PAGE_SIZE);
    }
    Ok(files)
}

/// Reads the project's graph versions per path from its DEFINES edges and, apart, from its
/// IMPORTS edges, or reports why the graph could not be read.
pub fn read_project_file_hashes(ctx: &Context) -> anyhow::Result<GraphFileHashRead> {
    let result = with_required_core_graph(ctx, |client| {
        Ok(ProjectGraphHashes {
            defines: read_paged_hashes(
                client,
                &ctx.project_id,
                "DEFINES",
                graph_file_hashes_query,
            )?,
            imports: read_paged_hashes(
                client,
                &ctx.project_id,
                "IMPORTS",
                graph_import_hashes_query,
            )?,
        })
    });

    match result {
        Ok(files) => Ok(GraphFileHashRead::Available(files)),
        Err(error)
            if matches!(
                error.downcast_ref::<GraphReadError>(),
                Some(GraphReadError::NotConfigured | GraphReadError::Unreachable { .. })
            ) =>
        {
            Ok(GraphFileHashRead::Skipped {
                reason: error.to_string(),
            })
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconcile_query_is_project_scoped_and_resultset_bounded() {
        let query = graph_file_hashes_query("project-1", 5_000).expect("query");
        assert!(query.cypher.contains("CodeFile {project: $project}"));
        assert!(query.cypher.contains("collect(DISTINCT d.content_hash)"));
        assert!(query.cypher.contains("SKIP $skip LIMIT 5000"));
        assert_eq!(
            query.params.get("project").map(String::as_str),
            Some("'project-1'")
        );
        assert_eq!(query.params.get("skip").map(String::as_str), Some("5000"));
    }

    #[test]
    fn import_hash_query_is_project_scoped_and_resultset_bounded() {
        let query = graph_import_hashes_query("project-1", 5_000).expect("query");
        assert!(
            query
                .cypher
                .contains("CodeFile {project: $project})-[i:IMPORTS]")
        );
        assert!(query.cypher.contains("collect(DISTINCT i.content_hash)"));
        assert!(query.cypher.contains("SKIP $skip LIMIT 5000"));
        assert_eq!(
            query.params.get("project").map(String::as_str),
            Some("'project-1'")
        );
        assert_eq!(query.params.get("skip").map(String::as_str), Some("5000"));
    }

    #[test]
    fn versions_join_defines_and_imports_hashes_per_path() {
        let hashes = ProjectGraphHashes {
            defines: GraphFileHashes::from([(
                "a.rs".to_string(),
                BTreeSet::from(["hash-a".to_string()]),
            )]),
            imports: GraphFileHashes::from([
                ("a.rs".to_string(), BTreeSet::from(["hash-b".to_string()])),
                ("b.rs".to_string(), BTreeSet::from(["hash-c".to_string()])),
            ]),
        };
        assert_eq!(
            hashes.versions(),
            GraphFileHashes::from([
                (
                    "a.rs".to_string(),
                    BTreeSet::from(["hash-a".to_string(), "hash-b".to_string()])
                ),
                ("b.rs".to_string(), BTreeSet::from(["hash-c".to_string()])),
            ]),
            "a path's versions are the union of its DEFINES and IMPORTS hashes"
        );
    }
}
