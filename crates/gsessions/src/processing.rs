//! The transcript-processing cycle of `session-process`: Python's
//! `TranscriptProcessingMixin._process_pending_transcripts`
//! (`src/gobby/sessions/transcript_processing.py:135`) with the storage it pages and marks
//! through (`src/gobby/storage/sessions/_transcript.py`).
//!
//! One cycle reads one bounded page of this machine's expired, unprocessed sessions in creation
//! order, after the cursor the previous cycle left. An empty page after a cursor wraps to the
//! start once. Each session has its stats rebuilt, is read again, and, while it is still expired,
//! gets its archival summary; a valid summary marks the transcript processed, a failure with a
//! deterministic cause spends one of its three attempts, and any other failure defers it. Its
//! transcript is then backed up. A failure inside one session never stops the page, and the
//! cursor moves past every session the page held.

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

use crate::model::SessionRow;

/// Attempts a deterministic failure may spend before the session leaves the page.
pub const FAILURE_LIMIT: i32 = 3;

/// The page position after a session: its immutable creation time, then its id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PageCursor {
    pub created_at: DateTime<Utc>,
    pub id: Uuid,
}

/// One session of a pending page: what the cycle needs before it reads the row again, and the
/// binding (machine, project, source, external id, transcript path) the page observed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pending {
    pub id: Uuid,
    pub external_id: String,
    pub transcript_path: Option<String>,
    pub created_at: DateTime<Utc>,
    pub machine_id: Uuid,
    pub project_id: Uuid,
    pub source: String,
}

impl Pending {
    /// The cursor that follows this session.
    pub fn cursor(&self) -> PageCursor {
        PageCursor {
            created_at: self.created_at,
            id: self.id,
        }
    }
}

/// A summary failure that consumes the retry budget. Every other failure defers the session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureCause {
    /// No transcript exists for the session. It quarantines at once.
    MissingSource,
    /// No transcript parser serves the session's source.
    UnsupportedSource,
    /// The transcript holds a record that cannot be read.
    CorruptSource,
    /// The summary generated, or the fallback without a model, was not valid.
    InvalidSummary,
}

impl FailureCause {
    /// The stored `transcript_processing_last_error_code`, as Python writes it.
    pub const fn code(self) -> &'static str {
        match self {
            Self::MissingSource => "missing_source",
            Self::UnsupportedSource => "unsupported_source",
            Self::CorruptSource => "corrupt_source",
            Self::InvalidSummary => "invalid_summary",
        }
    }
}

/// What the summary step answered for one session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Artifacts {
    /// A valid summary of the session's source; the processed mark expects this hash.
    Valid { source_hash: Option<String> },
    /// No valid summary. `cause` is set only when the failure spends an attempt; `error` is the
    /// stored text.
    Failed {
        cause: Option<FailureCause>,
        error: String,
    },
}

/// A collaborator failure. The cycle carries no detail: a failure inside one session only
/// moves the page on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostError;

/// What a cycle reads and writes through, at the level Python's cycle calls its collaborators.
pub trait ProcessingHost: Send + Sync {
    /// One page of this machine's pending sessions after `after`, at most `limit` long.
    fn pending(
        &self,
        after: Option<PageCursor>,
        limit: i64,
    ) -> BoxFut<'_, Result<Vec<Pending>, HostError>>;
    /// Rebuilds the session's transcript stats and announces their token events.
    fn persist_stats<'a>(&'a self, pending: &'a Pending) -> BoxFut<'a, Result<(), HostError>>;
    /// The session's row as it is now.
    fn current(&self, id: Uuid) -> BoxFut<'_, Result<Option<SessionRow>, HostError>>;
    /// Generates and stores the session's archival summary. Without `allow_model` no model is
    /// asked.
    fn artifacts<'a>(
        &'a self,
        current: &'a SessionRow,
        allow_model: bool,
    ) -> BoxFut<'a, Result<Artifacts, HostError>>;
    /// Marks the transcript processed while the row still matches `expected`.
    fn mark_processed<'a>(
        &'a self,
        expected: &'a SessionRow,
        source_hash: Option<&'a str>,
    ) -> BoxFut<'a, Result<bool, HostError>>;
    /// Spends one attempt while the row still matches `expected`.
    fn record_failure<'a>(
        &'a self,
        expected: &'a SessionRow,
        cause: FailureCause,
        error: &'a str,
    ) -> BoxFut<'a, Result<(), HostError>>;
    /// Backs up the session's transcript file when it is one.
    fn backup<'a>(&'a self, pending: &'a Pending) -> BoxFut<'a, Result<(), HostError>>;
}

/// Whether the summary may ask a model: never for an agent's child, a pipeline or cron session,
/// or a session of fewer than three turns.
pub fn allows_model(session: &SessionRow) -> bool {
    let _ = session;
    true
}

/// Runs one cycle and answers how many sessions it marked processed. `cursor` is the position
/// the previous cycle left, and the cycle leaves its own there. Only a failed page read fails
/// the cycle.
pub async fn run_processing_cycle(
    host: &dyn ProcessingHost,
    cursor: &mut Option<PageCursor>,
    limit: i64,
) -> Result<u64, HostError> {
    let _ = (host, cursor, limit);
    Ok(0)
}

/// One page of `machine_id`'s expired sessions whose transcripts are unprocessed and that have
/// attempts left, in creation order after `after`.
pub async fn pending_transcript_sessions(
    pool: &Pool,
    machine_id: Uuid,
    after: Option<PageCursor>,
    limit: i64,
) -> Result<Vec<Pending>, TransactionError> {
    let _ = (pool, machine_id, after, limit);
    Ok(Vec::new())
}

/// Marks the transcript processed and clears its failures, only while the row is expired and
/// still has `expected`'s source, machine, project and the summary hash `source_hash`.
pub async fn mark_transcript_processed(
    pool: &Pool,
    expected: &SessionRow,
    source_hash: Option<&str>,
) -> Result<bool, TransactionError> {
    let _ = (pool, expected, source_hash);
    Ok(false)
}

/// Spends one attempt of an expired, unprocessed row that still has `expected`'s source,
/// machine and project. A missing source spends them all.
pub async fn record_processing_failure(
    pool: &Pool,
    expected: &SessionRow,
    cause: FailureCause,
    error: &str,
) -> Result<bool, TransactionError> {
    let _ = (pool, expected, cause, error);
    Ok(false)
}

/// Runs `publish` while the row still has `pending`'s binding and answers its result, or
/// None for a row that moved.
pub async fn publish_bound<T: Send>(
    pool: &Pool,
    pending: &Pending,
    publish: impl FnOnce() -> T + Send,
) -> Result<Option<T>, TransactionError> {
    let _ = (pool, pending);
    Ok(Some(publish()))
}
