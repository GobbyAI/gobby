use std::{collections::BTreeMap, time::Instant};

use serde_json::Value;

/// A project-scoped candidate entity and its stored embedding.
pub struct EntityVector<'a> {
    pub key: &'a str,
    pub project_id: Option<&'a str>,
    pub vector: &'a [f32],
}

/// Rank vectors of the active dimension from a selected project and its globals.
pub fn rank_entity_vectors<'a>(
    _query: &[f32],
    _entities: &[EntityVector<'a>],
    _project_id: Option<&str>,
    _include_global: bool,
    _limit: usize,
    _min_score: f64,
) -> Vec<(&'a str, f64)> {
    Vec::new()
}

/// Combine direct links and already-scoped expansion candidates for search.
pub fn merge_graph_memories(
    _direct: &[(&str, f64)],
    _related: &[&str],
    _seed_max_score: f64,
    _limit: usize,
) -> Vec<(String, f64)> {
    Vec::new()
}
/// A graph query failure classified at the transport boundary.
#[derive(Debug, PartialEq, Eq)]
pub enum GraphQueryError {
    Timeout,
    Unavailable,
}

/// Inputs to the scoped entity search and related-memory expansion.
pub struct GraphSearch<'a> {
    pub embedding: &'a [f32],
    pub project_id: Option<&'a str>,
    pub include_global: bool,
    pub limit: usize,
    pub min_score: f64,
    pub expand_clusters: bool,
}

/// Ranked graph hits and the admitting edge diagnostics for traversed hits.
#[derive(Default)]
pub struct GraphSearchResult {
    pub scored: Vec<(String, f64)>,
    pub component_map: BTreeMap<String, Value>,
}

/// Owns the traversal state across memory searches.
#[derive(Default)]
pub struct GraphReader {}

impl GraphReader {
    pub fn search(
        &mut self,
        _request: &GraphSearch<'_>,
        _now: Instant,
        _query: impl FnMut(&str, &Value) -> Result<Vec<Value>, GraphQueryError>,
    ) -> GraphSearchResult {
        GraphSearchResult::default()
    }
}
