//! Hub-side pieces of the scheduled symbol summary pass: the pending-symbol
//! query, the guarded writes, the source read and the prompt text.

use std::path::Path;

use postgres::Client;

#[cfg(all(test, gcode_postgres_tests))]
mod db_tests;
#[cfg(test)]
mod tests;

/// Symbol kinds the summary pass covers (Python's `get_unsummarized_symbols` default).
pub const SUMMARY_KINDS: [&str; 3] = ["function", "class", "method"];
/// Longest stored summary, in characters (Python's `SUMMARY_MAX_CHARS`).
pub const SUMMARY_MAX_CHARS: usize = 500;
/// Longest source excerpt a prompt carries, in characters (Python's `_MAX_SOURCE_CHARS`).
pub const MAX_SOURCE_CHARS: usize = 2000;
/// Seconds a failed attempt waits before retry (Python's `SYNC_FAILURE_COOLOFF_SECONDS`).
pub const ATTEMPT_COOLOFF_SECONDS: i32 = 300;

/// One symbol the summary pass may summarize.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSymbol {
    pub id: String,
    pub file_path: String,
    pub name: String,
    pub kind: String,
    pub signature: Option<String>,
    pub line_start: i32,
    pub line_end: i32,
    pub content_hash: String,
}

/// Current symbols of `project_id` on `machine_id` that have no summary and no
/// attempt inside the cooloff, newest first.
pub fn unsummarized_symbols(
    _conn: &mut Client,
    _machine_id: &str,
    _project_id: &str,
    _limit: i64,
) -> anyhow::Result<Vec<PendingSymbol>> {
    Ok(Vec::new())
}

/// Store a sanitized summary while the symbol's content hash still matches.
pub fn update_symbol_summary(
    _conn: &mut Client,
    _symbol_id: &str,
    _content_hash: &str,
    _summary: &str,
) -> anyhow::Result<bool> {
    Ok(false)
}

/// Stamp an attempt on each `(symbol id, content hash)` that is still unsummarized.
pub fn mark_summaries_attempted(
    _conn: &mut Client,
    _symbols: &[(String, String)],
) -> anyhow::Result<u64> {
    Ok(0)
}

/// The symbol's lines from its file under `root`, or `None` when unreadable.
pub fn read_symbol_source(_root: &Path, _symbol: &PendingSymbol) -> Option<String> {
    None
}

/// The one-sentence summary prompt for `symbol` over `source`.
pub fn summary_prompt(_symbol: &PendingSymbol, _source: &str) -> String {
    String::new()
}

/// Indexed source prepared for the fenced, data-only prompt block.
pub fn sanitize_source_for_prompt(_source: &str, _max_chars: usize) -> String {
    String::new()
}

/// A generated summary normalized for storage, or `None` when nothing usable remains.
pub fn sanitize_symbol_summary(_summary: &str) -> Option<String> {
    None
}
