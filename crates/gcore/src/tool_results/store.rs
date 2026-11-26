//! Persistence and intent search for offloaded tool results: Python's
//! `gobby.storage.tool_results.ToolResultStore.save`, `_chunk_content`, the offloader's
//! `_bounded_intent`, and the `tool_result_chunks` BM25 query of `gobby.search.keyword`.
//!
//! Every statement binds its inputs as `$n` parameters. The rows stay shared with Python
//! (D19): Python's reader pages and Python's cleaner removes the rows written here.

use thiserror::Error;
use tokio_postgres::GenericClient;

use crate::tool_results::config::MapConfigSource;
use crate::tool_results::envelope::IntentMatch;

/// The longest intent searched: Python's `MAX_PG_SEARCH_QUERY_CHARS` (`keyword.py`).
pub const MAX_INTENT_CHARS: usize = 0;

/// One stored chunk: Python's `(start_offset, end_offset, text)`, in character offsets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    /// The chunk's first character offset.
    pub start: usize,
    /// The chunk's end character offset.
    pub end: usize,
    /// The chunk's text.
    pub text: String,
}

/// One result to store, with Python's `ToolResultStore.save` arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SaveRequest<'a> {
    /// The owning project; an empty id is refused.
    pub project_id: &'a str,
    /// The calling session, when one is known.
    pub session_id: Option<&'a str>,
    pub server_name: &'a str,
    pub tool_name: &'a str,
    /// The serialized result text.
    pub content: &'a str,
    /// `"json"` or `"text"`.
    pub content_kind: &'a str,
    /// The serialized result's length in characters.
    pub total_chars: usize,
    /// The configured `tool_result_offload.chunk_chars`.
    pub chunk_chars: usize,
}

/// A stored result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredResult {
    /// The new `tool_results.id`.
    pub result_id: String,
    /// The stored content's length in characters.
    pub stored_chars: usize,
}

/// Why a store operation failed; the caller then answers the store-failure envelope.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StoreError {
    /// The operation is not implemented yet.
    #[error("tool result storage is not bound")]
    NotYetBound,
    /// The save carried no project.
    #[error("project context is unavailable")]
    EmptyProject,
    /// The database refused a statement.
    #[error("tool result storage failed: {0}")]
    Database(String),
}

/// `_bounded_intent`: the intent cut to `MAX_INTENT_CHARS` characters and sanitized for
/// `pg_search`, or `None` when nothing searchable remains.
pub fn bounded_intent(_intent: Option<&str>) -> Option<String> {
    None
}

/// `_chunk_content`: line-boundary chunks of at most `chunk_chars` characters, with an
/// oversized line hard-split.
pub fn chunk_content(_text: &str, _chunk_chars: usize) -> Vec<Chunk> {
    Vec::new()
}

/// Writes one `tool_results` row and its chunks in one transaction.
pub async fn save(
    _client: &mut impl GenericClient,
    _req: &SaveRequest<'_>,
) -> Result<StoredResult, StoreError> {
    Err(StoreError::NotYetBound)
}

/// The BM25 matches of `intent` among the chunks of `result_id`, best first, with scores
/// normalized to the best hit.
pub async fn intent_matches(
    _client: &impl GenericClient,
    _result_id: &str,
    _intent: &str,
    _limit: usize,
) -> Result<Vec<IntentMatch>, StoreError> {
    Err(StoreError::NotYetBound)
}

/// The stored `tool_result_offload.*` rows of `config_store`, as a config source.
pub async fn read_config(_client: &impl GenericClient) -> Result<MapConfigSource, StoreError> {
    Err(StoreError::NotYetBound)
}
