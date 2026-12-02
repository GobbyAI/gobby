use std::collections::HashSet;

use crate::graph::typed_query;
use crate::models::{GraphResult, ProjectionProvenance};
use gobby_core::falkor::Row;

use super::super::payload::{row_string_owned, row_to_projection_metadata, row_usize};

pub(super) const CALL_TARGET_PREDICATE: &str =
    "target:CodeSymbol OR target:UnresolvedCallee OR target:ExternalSymbol";
pub(super) const NEIGHBOR_PREDICATE: &str =
    "neighbor:CodeSymbol OR neighbor:UnresolvedCallee OR neighbor:ExternalSymbol";

/// Bind `id_expr` to `alias` through the per-label `{id, project}` indexes.
///
/// An unlabeled `(x {id: $id, project: $project})` pattern has no index to
/// use, so FalkorDB scans every node in the graph before filtering; three
/// label-qualified `OPTIONAL MATCH` probes resolve the same node in
/// microseconds and leave it bound for the traversal that follows.
pub(super) fn anchored_call_node(alias: &str, id_expr: &str) -> String {
    format!(
        "OPTIONAL MATCH (anchor_symbol:CodeSymbol {{id: {id_expr}, project: $project}}) \
         OPTIONAL MATCH (anchor_unresolved:UnresolvedCallee {{id: {id_expr}, project: $project}}) \
         OPTIONAL MATCH (anchor_external:ExternalSymbol {{id: {id_expr}, project: $project}}) \
         WITH coalesce(anchor_symbol, anchor_unresolved, anchor_external) AS {alias} \
         WHERE {alias} IS NOT NULL"
    )
}

/// `anchored_call_node`, admitting the symbol only at an admitted file version.
pub(super) fn admitted_symbol_anchor(alias: &str, id_expr: &str) -> String {
    format!(
        "OPTIONAL MATCH (anchor_symbol:CodeSymbol {{id: {id_expr}, project: $project}}) \
         WHERE (anchor_symbol.file_path + '|' + anchor_symbol.file_content_hash) IN $admitted_versions \
         OPTIONAL MATCH (anchor_unresolved:UnresolvedCallee {{id: {id_expr}, project: $project}}) \
         OPTIONAL MATCH (anchor_external:ExternalSymbol {{id: {id_expr}, project: $project}}) \
         WITH coalesce(anchor_symbol, anchor_unresolved, anchor_external) AS {alias} \
         WHERE {alias} IS NOT NULL"
    )
}
pub(super) const TARGET_TYPE_CASE: &str = "CASE \
     WHEN target:CodeSymbol THEN coalesce(target.kind, 'function') \
     WHEN target:ExternalSymbol THEN 'external' \
     ELSE 'unresolved' \
     END";
pub(super) const NEIGHBOR_TYPE_CASE: &str = "CASE \
     WHEN neighbor:CodeSymbol THEN coalesce(neighbor.kind, 'function') \
     WHEN neighbor:ExternalSymbol THEN 'external' \
     ELSE 'unresolved' \
     END";
pub(super) const CONFIDENCE_LABEL_CASE: &str = "CASE \
     WHEN 'AMBIGUOUS' IN provenances THEN 'AMBIGUOUS' \
     WHEN 'INFERRED' IN provenances THEN 'INFERRED' \
     ELSE 'EXTRACTED' \
     END";
pub(super) const NODE_TYPE_CASE: &str = "CASE \
     WHEN n:CodeFile THEN 'file' \
     WHEN n:CodeModule THEN 'module' \
     WHEN n:CodeSymbol THEN coalesce(n.kind, 'function') \
     WHEN n:ExternalSymbol THEN 'external' \
     ELSE 'unresolved' \
     END";
/// The link metadata columns of relationship `r`. CALLS and DEFINES store none of it, so a
/// missing value is derived: provenance, confidence and source system are gcode's extraction
/// constants; CALLS takes its source path and line from `file` and `line` and its source symbol
/// from the caller; DEFINES takes its source path from the file and its line and symbol from the
/// defined symbol. A stored value always wins, and other relationship types derive nothing.
pub(super) const LINK_METADATA_RETURN: &str = "\
     coalesce(r.provenance, \
              CASE WHEN type(r) IN ['CALLS', 'DEFINES'] THEN 'EXTRACTED' END) AS provenance, \
     coalesce(r.confidence, \
              CASE WHEN type(r) IN ['CALLS', 'DEFINES'] THEN 1.0 END) AS confidence, \
     coalesce(r.source_system, \
              CASE WHEN type(r) IN ['CALLS', 'DEFINES'] THEN 'gcode' END) AS source_system, \
     coalesce(r.source_file_path, \
              CASE type(r) WHEN 'CALLS' THEN r.file WHEN 'DEFINES' THEN startNode(r).path END) \
         AS metadata_source_file_path, \
     coalesce(r.source_line, \
              CASE type(r) WHEN 'CALLS' THEN r.line WHEN 'DEFINES' THEN endNode(r).line_start END) \
         AS source_line, \
     coalesce(r.source_symbol_id, \
              CASE type(r) WHEN 'CALLS' THEN startNode(r).id WHEN 'DEFINES' THEN endNode(r).id END) \
         AS source_symbol_id, \
     r.matching_method AS matching_method";
pub(crate) const MAX_GRAPH_LIMIT: usize = 100;
pub(crate) fn row_to_graph_result(row: &Row) -> GraphResult {
    GraphResult {
        id: row
            .get("caller_id")
            .or_else(|| row.get("callee_id"))
            .or_else(|| row.get("source_id"))
            .or_else(|| row.get("node_id"))
            .or_else(|| row.get("symbol_id"))
            .or_else(|| row.get("id"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        name: row
            .get("caller_name")
            .or_else(|| row.get("callee_name"))
            .or_else(|| row.get("source_name"))
            .or_else(|| row.get("node_name"))
            .or_else(|| row.get("symbol_name"))
            .or_else(|| row.get("name"))
            .or_else(|| row.get("module_name"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        file_path: row
            .get("file")
            .or_else(|| row.get("file_path"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        line: row
            .get("line")
            .and_then(|v| v.as_u64())
            .and_then(|value| usize::try_from(value).ok())
            .unwrap_or(0),
        confidence: row
            .get("confidence_label")
            .or_else(|| row.get("provenance"))
            .and_then(|v| v.as_str())
            .and_then(ProjectionProvenance::from_wire_value)
            .unwrap_or_default(),
        relation: row
            .get("relation")
            .or_else(|| row.get("rel_type"))
            .and_then(|v| v.as_str())
            .map(String::from),
        distance: row
            .get("distance")
            .and_then(|v| v.as_u64())
            .and_then(|d| usize::try_from(d).ok()),
        metadata: row_to_projection_metadata(row),
        node_kind: row
            .get("node_kind")
            .or_else(|| row.get("kind"))
            .and_then(|v| v.as_str())
            .map(str::to_string),
    }
}
pub(super) fn clamp_limit(limit: usize) -> usize {
    typed_query::clamp_limit(limit, MAX_GRAPH_LIMIT)
}

pub(super) fn clamp_offset(offset: usize) -> usize {
    offset
}
pub(in crate::graph::code_graph) fn dedupe_limited_blast_rows(
    mut rows: Vec<Row>,
    limit: usize,
) -> Vec<Row> {
    rows.sort_by(|left, right| {
        row_usize(left, &["distance"])
            .unwrap_or(usize::MAX)
            .cmp(&row_usize(right, &["distance"]).unwrap_or(usize::MAX))
            .then_with(|| {
                row_string_owned(left, &["node_name"])
                    .unwrap_or_default()
                    .cmp(&row_string_owned(right, &["node_name"]).unwrap_or_default())
            })
            .then_with(|| {
                row_string_owned(left, &["node_id"])
                    .unwrap_or_default()
                    .cmp(&row_string_owned(right, &["node_id"]).unwrap_or_default())
            })
    });

    let mut seen = HashSet::new();
    rows.retain(|row| {
        let Some(node_id) = row_string_owned(row, &["node_id"]) else {
            return false;
        };
        seen.insert(node_id)
    });
    rows.truncate(clamp_limit(limit));
    rows
}

#[cfg(test)]
mod falkor_store;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn graph_result_confidence_defaults_to_extracted_without_metadata() {
        let row = Row::from([
            ("caller_id".to_string(), json!("caller-1")),
            ("caller_name".to_string(), json!("run")),
            ("file".to_string(), json!("src/lib.rs")),
            ("line".to_string(), json!(12)),
        ]);

        let result = row_to_graph_result(&row);

        assert_eq!(result.confidence, ProjectionProvenance::Extracted);
        assert!(result.metadata.is_none());
    }

    #[test]
    fn graph_result_confidence_uses_provenance_label_with_metadata_score() {
        let row = Row::from([
            ("source_id".to_string(), json!("caller-1")),
            ("source_name".to_string(), json!("run")),
            ("file".to_string(), json!("src/lib.rs")),
            ("line".to_string(), json!(12)),
            ("rel_type".to_string(), json!("CALLS")),
            ("provenance".to_string(), json!("INFERRED")),
            ("confidence".to_string(), json!(0.72)),
            ("source_system".to_string(), json!("semantic")),
        ]);

        let result = row_to_graph_result(&row);

        assert_eq!(result.confidence, ProjectionProvenance::Inferred);
        assert_eq!(
            result
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.confidence),
            Some(0.72)
        );
    }
}
