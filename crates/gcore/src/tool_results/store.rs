//! Persistence, scoped retrieval and intent search for offloaded tool results: Python's
//! `gobby.storage.tool_results.ToolResultStore.save`, `_chunk_content`, the offloader's
//! `_bounded_intent`, and the `tool_result_chunks` BM25 query of `gobby.search.keyword`.
//!
//! Every statement binds its inputs as `$n` parameters. The rows stay shared with Python.

use std::collections::BTreeMap;

use thiserror::Error;
use tokio_postgres::{Client, GenericClient, IsolationLevel};
use uuid::Uuid;

use crate::postgres_pool::{Pool, TransactionError};
use crate::search::{BM25_SCORE_FUNCTION, sanitize_pg_search_query};
use crate::tool_results::config::{KEY_PREFIX, MapConfigSource};
use crate::tool_results::envelope::IntentMatch;

/// The longest intent searched: Python's `MAX_PG_SEARCH_QUERY_CHARS` (`keyword.py`).
pub const MAX_INTENT_CHARS: usize = 1_000;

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

/// A bounded page and the original and retained lengths, all in characters.
pub struct ResultPage {
    pub content: String,
    pub total_chars: i64,
    pub stored_chars: i32,
}

/// Why a store operation failed; the caller then answers the store-failure envelope.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum StoreError {
    /// The store has no database binding to run on.
    #[error("tool result storage is not bound")]
    NotYetBound,
    /// The save carried no project.
    #[error("project context is unavailable")]
    EmptyProject,
    /// The database or its write fence refused, or a value does not fit its column.
    #[error("tool result storage failed: {0}")]
    Database(String),
}

impl From<tokio_postgres::Error> for StoreError {
    fn from(error: tokio_postgres::Error) -> Self {
        match error.as_db_error() {
            Some(db) => Self::Database(db.to_string()),
            None => Self::Database(error.to_string()),
        }
    }
}

impl From<TransactionError> for StoreError {
    fn from(error: TransactionError) -> Self {
        match error {
            TransactionError::Server(error) => error.into(),
            other => Self::Database(other.to_string()),
        }
    }
}

/// `value` in its integer column's type, or a `Database` error naming the column.
fn column_value<T: TryFrom<usize>>(value: usize, column: &str) -> Result<T, StoreError> {
    T::try_from(value)
        .map_err(|_| StoreError::Database(format!("{column} {value} exceeds its column")))
}

/// `_bounded_intent`: the intent cut to `MAX_INTENT_CHARS` characters and sanitized for
/// `pg_search`, or `None` when nothing searchable remains.
pub fn bounded_intent(intent: Option<&str>) -> Option<String> {
    let intent = intent?;
    let cut = intent
        .char_indices()
        .nth(MAX_INTENT_CHARS)
        .map_or(intent, |(end, _)| &intent[..end]);
    let sanitized = sanitize_pg_search_query(cut);
    (!sanitized.is_empty()).then_some(sanitized)
}

/// Python's `str.splitlines` terminators, `\r\n` aside.
fn is_line_break(ch: char) -> bool {
    matches!(
        ch,
        '\n' | '\r'
            | '\u{0b}'
            | '\u{0c}'
            | '\u{1c}'
            | '\u{1d}'
            | '\u{1e}'
            | '\u{85}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

/// `str.splitlines(keepends=True)`.
fn split_lines_keepends(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        if !is_line_break(ch) {
            continue;
        }
        let mut end = at + ch.len_utf8();
        if ch == '\r' && chars.next_if(|(_, next)| *next == '\n').is_some() {
            end += 1;
        }
        lines.push(&text[start..end]);
        start = end;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// `_chunk_content`'s chunks so far and its line buffer.
struct Chunker {
    chunks: Vec<Chunk>,
    buffered: String,
    buffered_chars: usize,
    buffered_start: usize,
}

impl Chunker {
    /// `flush_buffer`.
    fn flush(&mut self) {
        if self.buffered_chars == 0 {
            return;
        }
        let end = self.buffered_start + self.buffered_chars;
        self.chunks.push(Chunk {
            start: self.buffered_start,
            end,
            text: std::mem::take(&mut self.buffered),
        });
        self.buffered_chars = 0;
        self.buffered_start = end;
    }
}

/// `_chunk_content`: line-boundary chunks of at most `chunk_chars` characters, with an
/// oversized line hard-split. The configuration bounds `chunk_chars` at 200 or more; a zero
/// is read as one, where Python would raise.
pub fn chunk_content(text: &str, chunk_chars: usize) -> Vec<Chunk> {
    let size = chunk_chars.max(1);
    let mut chunker = Chunker {
        chunks: Vec::new(),
        buffered: String::new(),
        buffered_chars: 0,
        buffered_start: 0,
    };
    for line in split_lines_keepends(text) {
        let line_chars = line.chars().count();
        if line_chars <= size {
            if chunker.buffered_chars > 0 && chunker.buffered_chars + line_chars > size {
                chunker.flush();
            }
            chunker.buffered.push_str(line);
            chunker.buffered_chars += line_chars;
            continue;
        }

        chunker.flush();
        let line_start = chunker.buffered_start;
        // `bounds[k]` is the byte offset of the line's character `k`.
        let bounds: Vec<usize> = line
            .char_indices()
            .map(|(at, _)| at)
            .chain(std::iter::once(line.len()))
            .collect();
        let full_chunks_end = line_chars - line_chars % size;
        for relative_start in (0..full_chunks_end).step_by(size) {
            let relative_end = relative_start + size;
            chunker.chunks.push(Chunk {
                start: line_start + relative_start,
                end: line_start + relative_end,
                text: line[bounds[relative_start]..bounds[relative_end]].to_string(),
            });
        }
        chunker.buffered_start = line_start + full_chunks_end;
        chunker.buffered = line[bounds[full_chunks_end]..].to_string();
        chunker.buffered_chars = line_chars - full_chunks_end;
    }
    chunker.flush();
    chunker.chunks
}

/// Writes one `tool_results` row and its chunks in one transaction of `pool`, which the
/// pool's write fence guards.
pub async fn save(pool: &Pool, req: &SaveRequest<'_>) -> Result<StoredResult, StoreError> {
    if req.project_id.is_empty() {
        return Err(StoreError::EmptyProject);
    }
    let stored_chars = req.content.chars().count();
    let total_chars: i64 = column_value(req.total_chars, "total_chars")?;
    let stored_column: i32 = column_value(stored_chars, "stored_chars")?;
    let chunks = chunk_content(req.content, req.chunk_chars);
    let result_id = Uuid::new_v4();

    let mut ordinals: Vec<i32> = Vec::with_capacity(chunks.len());
    let mut starts: Vec<i32> = Vec::with_capacity(chunks.len());
    let mut ends: Vec<i32> = Vec::with_capacity(chunks.len());
    let mut texts: Vec<&str> = Vec::with_capacity(chunks.len());
    for (ordinal, chunk) in chunks.iter().enumerate() {
        ordinals.push(column_value(ordinal, "ordinal")?);
        starts.push(column_value(chunk.start, "start_offset")?);
        ends.push(column_value(chunk.end, "end_offset")?);
        texts.push(&chunk.text);
    }

    pool.transaction(None, async |txn| {
        txn.execute(
            "INSERT INTO tool_results (id, project_id, session_id, server_name, tool_name, \
             content, content_kind, total_chars, stored_chars) VALUES ($1, $2::text::uuid, \
             $3::text::uuid, $4, $5, $6, $7, $8, $9)",
            &[
                &result_id,
                &req.project_id,
                &req.session_id,
                &req.server_name,
                &req.tool_name,
                &req.content,
                &req.content_kind,
                &total_chars,
                &stored_column,
            ],
        )
        .await?;
        txn.execute(
            "INSERT INTO tool_result_chunks (id, result_id, ordinal, start_offset, end_offset, \
             content) SELECT gen_random_uuid(), $1::uuid, chunk.* \
             FROM unnest($2::int4[], $3::int4[], $4::int4[], $5::text[]) AS chunk",
            &[&result_id, &ordinals, &starts, &ends, &texts],
        )
        .await?;
        Ok::<_, StoreError>(())
    })
    .await?;
    Ok(StoredResult {
        result_id: result_id.to_string(),
        stored_chars,
    })
}

/// Python's `normalize_positive_scores`: each score over the best, or all zero when the best
/// is not positive.
fn normalize_positive_scores(raw: &[f64]) -> Vec<f64> {
    let best = raw.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if best <= 0.0 {
        return vec![0.0; raw.len()];
    }
    raw.iter().map(|score| score / best).collect()
}

/// A stored chunk offset as `usize`, or a `Database` error naming the column.
fn offset(value: i32, column: &str) -> Result<usize, StoreError> {
    usize::try_from(value)
        .map_err(|_| StoreError::Database(format!("{column} {value} is negative")))
}

/// Read a page only while the result belongs to the caller's project and is retained.
pub async fn result_page(
    client: &impl GenericClient,
    id: Uuid,
    project: Uuid,
    retention_days: i32,
    offset: u64,
    limit: i32,
) -> Result<Option<ResultPage>, StoreError> {
    // A very large offset is already past the largest possible `stored_chars`.
    let offset = i64::try_from(offset).unwrap_or(i64::MAX);
    let row = client
        .query_opt(
            "SELECT CASE WHEN $3 >= stored_chars::bigint THEN '' \
                 ELSE SUBSTRING(content FROM ($3 + 1)::integer FOR $4) END, \
                 total_chars, stored_chars FROM tool_results \
             WHERE id = $1 AND project_id = $2 \
               AND created_at >= NOW() - make_interval(days => $5)",
            &[&id, &project, &offset, &limit, &retention_days],
        )
        .await?;
    Ok(row.map(|row| ResultPage {
        content: row.get(0),
        total_chars: row.get(1),
        stored_chars: row.get(2),
    }))
}

/// Search a retained result and its chunks in one project-scoped read view.
pub async fn result_search(
    client: &mut Client,
    id: Uuid,
    project: Uuid,
    retention_days: i32,
    query: &str,
    limit: usize,
) -> Result<Option<(i64, Vec<IntentMatch>)>, StoreError> {
    let txn = client
        .build_transaction()
        .read_only(true)
        .isolation_level(IsolationLevel::RepeatableRead)
        .start()
        .await?;
    let row = txn
        .query_opt(
            "SELECT total_chars FROM tool_results WHERE id = $1 AND project_id = $2 \
             AND created_at >= NOW() - make_interval(days => $3)",
            &[&id, &project, &retention_days],
        )
        .await?;
    let Some(row) = row else {
        txn.commit().await?;
        return Ok(None);
    };
    // Keep pg_search execution in this transaction's leader, as in Python's keyword backend.
    txn.batch_execute("SET LOCAL max_parallel_workers_per_gather = 0")
        .await?;
    let matches = intent_matches(&txn, &id.to_string(), query, limit).await?;
    txn.commit().await?;
    Ok(Some((row.get(0), matches)))
}

/// Delete expired results under the active write fence. The foreign key removes their chunks.
pub async fn cleanup_expired(pool: &Pool, retention_days: i32) -> Result<u64, StoreError> {
    pool.fenced_transaction(None, async |txn| {
        Ok(txn
            .execute(
                "DELETE FROM tool_results WHERE created_at < NOW() - make_interval(days => $1)",
                &[&retention_days],
            )
            .await?)
    })
    .await
}

/// The BM25 matches of `intent` among the chunks of `result_id`, best first, with scores
/// normalized to the best hit.
pub async fn intent_matches(
    client: &impl GenericClient,
    result_id: &str,
    intent: &str,
    limit: usize,
) -> Result<Vec<IntentMatch>, StoreError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let query = sanitize_pg_search_query(intent);
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let limit: i64 = column_value(limit, "limit")?;
    let sql = format!(
        "SELECT id, {BM25_SCORE_FUNCTION}(id)::float8 AS score, ordinal, start_offset, \
         end_offset, content FROM tool_result_chunks WHERE (content @@@ $1) \
         AND tool_result_chunks.result_id = $2::text::uuid \
         ORDER BY score DESC, ordinal ASC, id ASC LIMIT $3"
    );
    let rows = client.query(&sql, &[&query, &result_id, &limit]).await?;
    let raw: Vec<f64> = rows.iter().map(|row| row.get("score")).collect();
    rows.iter()
        .zip(normalize_positive_scores(&raw))
        .map(|(row, score)| {
            Ok(IntentMatch {
                ordinal: offset(row.get("ordinal"), "ordinal")?,
                start: offset(row.get("start_offset"), "start_offset")?,
                end: offset(row.get("end_offset"), "end_offset")?,
                score,
                text: row.get("content"),
            })
        })
        .collect()
}

/// The stored `tool_result_offload.*` rows of `config_store`, as a config source.
///
/// The prefix is compared literally with `starts_with`, because a `LIKE` pattern reads the
/// prefix's `_` as any one character and would admit a key such as `tool_resultXoffload.x`.
pub async fn read_config(client: &impl GenericClient) -> Result<MapConfigSource, StoreError> {
    let rows = client
        .query(
            "SELECT key, value FROM config_store WHERE starts_with(key, $1)",
            &[&KEY_PREFIX],
        )
        .await?;
    let values: BTreeMap<String, String> =
        rows.iter().map(|row| (row.get(0), row.get(1))).collect();
    Ok(MapConfigSource::new(values))
}
