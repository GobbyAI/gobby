mod connection;
mod lifecycle;
mod payload;
mod read;
#[cfg(test)]
mod tests;
mod write;

pub use connection::require_graph_reads;
pub(crate) use connection::with_required_core_graph;
pub use lifecycle::{
    GraphLifecycleAction, GraphLifecycleOutput, GraphLifecycleRequest, GraphReadError,
    GraphReadRequest,
};
pub use payload::{GraphBlastRadiusTarget, GraphPayload};
pub use read::{
    DEFAULT_SYMBOL_PATH_MAX_DEPTH, GraphFileHashRead, GraphFileHashes, MAX_SYMBOL_PATH_DEPTH,
    ProjectGraphHashes, WrittenEdgeKinds, blast_radius, blast_radius_graph, count_callees,
    count_callers, count_usages, file_graph, find_callee_ids_batch, find_callees, find_caller_ids,
    find_caller_ids_batch, find_callers, find_usage_ids, find_usages, get_imports,
    project_overview_graph, read_project_file_hashes, resolve_external_call_target,
    shortest_symbol_path, symbol_neighbors,
};
#[cfg(test)]
pub(crate) use read::{MAX_GRAPH_LIMIT, collect_paged_graph_results};
pub(crate) use read::{blast_radius_payload, file_payload, neighbors_payload, overview_payload};
pub(crate) use write::{
    BatchGate, BatchOutcome, LazySnapshotHold, NODE_LABELS, SnapshotHold, SnapshotHoldFailure,
    cleanup_deleted_files, cleanup_orphans_gated, clear_project, delete_content_version,
};
pub use write::{
    CodeGraph, GraphOrphanCleanup, cleanup_orphans, sync_file_graph, sync_no_fact_file,
    with_code_graph,
};
#[cfg(test)]
pub(crate) use write::{Unsuspended, hold_observer};

pub(crate) use lifecycle::extract_summary_text;
#[cfg(test)]
pub(crate) use read::{
    get_imports_query, resolve_external_call_target_query, symbol_callee_edges_query,
    symbol_path_steps_query,
};

#[cfg(test)]
pub(crate) use lifecycle::{
    build_lifecycle_url, compact_detail, format_http_error, parse_success_payload,
    require_daemon_url, run_lifecycle_action,
};
#[cfg(test)]
use payload::{
    GraphLink, GraphNode, extracted_code_edge_metadata, row_string_owned,
    row_to_projection_metadata, row_usize,
};
#[cfg(test)]
use read::{
    blast_radius_file_import_query, dedupe_limited_blast_rows, file_calls_query,
    find_callees_batch, find_callers_batch,
};
#[cfg(test)]
use write::{
    PROJECT_INDEXED_PROPERTIES, cleanup_orphans_queries, clear_all_code_index_query,
    clear_project_queries, count_file_projection_nodes_query, delete_content_version_queries,
    delete_empty_file_node_query, delete_file_graph_queries, delete_file_node_query,
    delete_stale_file_graph_queries, import_graph_items, partition_call_graph_items,
    project_file_path_queries, project_scopes_query,
};
