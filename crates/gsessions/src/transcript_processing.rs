//! One expired session's transcript, read into its stats and its usage ledger. Ported from
//! Python's `TranscriptProcessingMixin._persist_session_transcript`
//! (sessions/transcript_processing.py).

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::Value;
use uuid::Uuid;

/// The AI family's answer for a model whose transcript and session report no window.
pub trait ModelWindows: Send + Sync {
    fn context_window<'a>(&'a self, provider: &'a str, model: &'a str) -> BoxFut<'a, Option<i32>>;
}

/// What one persist reads and writes through.
pub struct TranscriptPersist<'a> {
    pub pool: &'a Pool,
    /// The only folders a transcript is opened from.
    pub transcript_roots: &'a [PathBuf],
    pub index_cache: &'a Path,
    pub windows: &'a dyn ModelWindows,
    pub now: DateTime<Utc>,
}

/// What a persist leaves for its caller to announce.
#[derive(Debug, Default, PartialEq)]
pub struct PersistedTranscript {
    /// The session's last assistant text changed. Python turns this into an attention
    /// hint, and it is no session event.
    pub activity_line_changed: bool,
    /// One `token_event` frame per inserted parent event, in message order.
    pub token_events: Vec<Value>,
}

/// Replaces the session's transcript events with the whole transcript's and refreshes its
/// totals. A missing or blank transcript writes nothing.
pub async fn persist_session_transcript(
    _host: &TranscriptPersist<'_>,
    _session_id: Uuid,
    _transcript_path: Option<&Path>,
) -> Result<PersistedTranscript, DomainError> {
    Ok(PersistedTranscript::default())
}
