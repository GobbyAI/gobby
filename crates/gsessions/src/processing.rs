//! The transcript-processing cycle of `session-process`: Python's
//! `TranscriptProcessingMixin._process_pending_transcripts`
//! (`src/gobby/sessions/transcript_processing.py:135`) with the storage it pages and marks
//! through (`src/gobby/storage/sessions/_transcript.py`).
//!
//! One cycle reads one bounded page of this machine's expired, unprocessed sessions in creation
//! order, after the cursor the previous cycle left. An empty page after a cursor wraps to the
//! start once. Each session has its stats rebuilt, is read again, and, while it is still expired
//! and still has the machine, project, source, external id and transcript path the page
//! observed, gets its archival summary; a valid summary marks the transcript processed, a failure
//! with a deterministic cause spends one of its three attempts, and any other failure defers it.
//! Its transcript is then backed up. A row that moved after the page gets none of these, and its
//! stats are written only while it still has that binding. A failure inside one session never
//! stops the page, and the cursor moves past every session the page held.

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

use crate::model::SessionRow;
use crate::store::{RowLock, SessionSelector, session_rows};

/// Attempts a deterministic failure may spend before the session leaves the page.
pub const FAILURE_LIMIT: i32 = 3;

/// The page position after a session: its immutable creation time, then its id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PageCursor {
    pub created_at: DateTime<Utc>,
    pub id: Uuid,
}

/// One session of a pending page: what the cycle needs before it reads the row again.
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

    /// Whether `row` is this session with the machine, project, source, external id and
    /// transcript path the page observed.
    pub fn binds(&self, row: &SessionRow) -> bool {
        row.id == self.id
            && row.machine_id == self.machine_id
            && row.project_id == self.project_id
            && row.source == self.source
            && row.external_id == self.external_id
            && row.transcript_path == self.transcript_path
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
    /// Rebuilds the session's transcript stats and announces their token events, only while
    /// the row still has the page's binding.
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
    /// Backs up the session's transcript file when it is one and the row still has the page's
    /// binding.
    fn backup<'a>(&'a self, pending: &'a Pending) -> BoxFut<'a, Result<(), HostError>>;
}

/// Whether the summary may ask a model: never for an agent's child, a pipeline or cron session,
/// or a session of fewer than three turns.
pub fn allows_model(session: &SessionRow) -> bool {
    session.agent_depth.unwrap_or(0) <= 0
        && !matches!(session.source.as_str(), "pipeline" | "cron")
        && session.turn_count.unwrap_or(0) >= 3
}

/// Runs one cycle and answers how many sessions it marked processed. `cursor` is the position
/// the previous cycle left, and the cycle leaves its own there. Only a failed page read fails
/// the cycle.
pub async fn run_processing_cycle(
    host: &dyn ProcessingHost,
    cursor: &mut Option<PageCursor>,
    limit: i64,
) -> Result<u64, HostError> {
    let mut page = host.pending(*cursor, limit).await?;
    if page.is_empty() && cursor.is_some() {
        *cursor = None;
        page = host.pending(None, limit).await?;
    }
    let mut marked = 0;
    for pending in &page {
        // A failure inside one session is transient: the page moves on past it.
        if process_session(host, pending).await == Ok(true) {
            marked += 1;
        }
        *cursor = Some(pending.cursor());
    }
    Ok(marked)
}

/// One session of the page; answers whether it was marked processed.
async fn process_session(host: &dyn ProcessingHost, pending: &Pending) -> Result<bool, HostError> {
    // Stats reconstruction is independent of the archival summary.
    let _ = host.persist_stats(pending).await;
    let Some(current) = host.current(pending.id).await? else {
        return Ok(false);
    };
    // A row that moved after the page gets no summary, mark, failure or backup.
    if current.status.as_deref() != Some("expired") || !pending.binds(&current) {
        return Ok(false);
    }
    let marked = match host.artifacts(&current, allows_model(&current)).await? {
        Artifacts::Valid { source_hash } => {
            host.mark_processed(&current, source_hash.as_deref())
                .await?
        }
        Artifacts::Failed { cause, error } => {
            if let Some(cause) = cause {
                host.record_failure(&current, cause, &error).await?;
            }
            false
        }
    };
    host.backup(pending).await?;
    Ok(marked)
}

/// One page of `machine_id`'s expired sessions whose transcripts are unprocessed and that have
/// attempts left, in creation order after `after`.
pub async fn pending_transcript_sessions(
    pool: &Pool,
    machine_id: Uuid,
    after: Option<PageCursor>,
    limit: i64,
) -> Result<Vec<Pending>, TransactionError> {
    if limit <= 0 {
        return Ok(Vec::new());
    }
    let (after_created, after_id) = (after.map(|at| at.created_at), after.map(|at| at.id));
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        let rows = tx
            .query(
                "SELECT id, external_id, transcript_path, created_at, machine_id, project_id,
                        source
                 FROM sessions
                 WHERE status = 'expired' AND transcript_processed = FALSE
                   AND transcript_processing_failure_count < $2 AND machine_id = $1
                   AND ($3::timestamptz IS NULL OR (created_at, id) > ($3, $4::uuid))
                 ORDER BY created_at ASC, id ASC
                 LIMIT $5",
                &[
                    &machine_id,
                    &FAILURE_LIMIT,
                    &after_created,
                    &after_id,
                    &limit,
                ],
            )
            .await?;
        Ok(rows
            .iter()
            .map(|row| Pending {
                id: row.get(0),
                external_id: row.get(1),
                transcript_path: row.get(2),
                created_at: row.get(3),
                machine_id: row.get(4),
                project_id: row.get(5),
                source: row.get(6),
            })
            .collect())
    })
    .await
}

/// Marks the transcript processed and clears its failures, only while the row is expired and
/// still has `expected`'s source, machine, project and the summary hash `source_hash`.
pub async fn mark_transcript_processed(
    pool: &Pool,
    expected: &SessionRow,
    source_hash: Option<&str>,
) -> Result<bool, TransactionError> {
    pool.transaction(None, async |tx| -> Result<bool, TransactionError> {
        let updated = tx
            .execute(
                "UPDATE sessions SET transcript_processed = TRUE,
                     transcript_processing_failure_count = 0,
                     transcript_processing_last_error_code = NULL,
                     transcript_processing_last_error = NULL,
                     transcript_processing_last_failed_at = NULL,
                     updated_at = now()
                 WHERE id = $1 AND status = 'expired'
                   AND source = $2 AND external_id = $3
                   AND transcript_path IS NOT DISTINCT FROM $4
                   AND last_activity IS NOT DISTINCT FROM $5 AND status = $6
                   AND machine_id = $7 AND project_id = $8
                   AND summary_source_context_hash IS NOT DISTINCT FROM $9",
                &[
                    &expected.id,
                    &expected.source,
                    &expected.external_id,
                    &expected.transcript_path,
                    &expected.last_activity,
                    &expected.status,
                    &expected.machine_id,
                    &expected.project_id,
                    &source_hash,
                ],
            )
            .await?;
        Ok(updated > 0)
    })
    .await
}

/// The longest stored failure text, in characters, as Python slices it.
const ERROR_CHARS: usize = 2000;

/// Spends one attempt of an expired, unprocessed row that still has `expected`'s source,
/// machine, project and summary context hash, so a stale result never spends against a newer
/// context. A missing source spends them all.
pub async fn record_processing_failure(
    pool: &Pool,
    expected: &SessionRow,
    cause: FailureCause,
    error: &str,
) -> Result<bool, TransactionError> {
    let error: String = error.chars().take(ERROR_CHARS).collect();
    let quarantine = cause == FailureCause::MissingSource;
    pool.transaction(None, async |tx| -> Result<bool, TransactionError> {
        let updated = tx
            .execute(
                "UPDATE sessions SET
                     transcript_processing_failure_count = CASE WHEN $9
                         THEN GREATEST(transcript_processing_failure_count, $10)
                         ELSE transcript_processing_failure_count + 1 END,
                     transcript_processing_last_error_code = $11,
                     transcript_processing_last_error = $12,
                     transcript_processing_last_failed_at = now()
                 WHERE id = $1 AND status = 'expired' AND transcript_processed = FALSE
                   AND source = $2 AND external_id = $3
                   AND transcript_path IS NOT DISTINCT FROM $4
                   AND last_activity IS NOT DISTINCT FROM $5 AND status = $6
                   AND machine_id = $7 AND project_id = $8
                   AND summary_source_context_hash IS NOT DISTINCT FROM $13",
                &[
                    &expected.id,
                    &expected.source,
                    &expected.external_id,
                    &expected.transcript_path,
                    &expected.last_activity,
                    &expected.status,
                    &expected.machine_id,
                    &expected.project_id,
                    &quarantine,
                    &FAILURE_LIMIT,
                    &cause.code(),
                    &error,
                    &expected.summary_source_context_hash,
                ],
            )
            .await?;
        Ok(updated > 0)
    })
    .await
}

/// Runs `publish` while the row still has `pending`'s binding and answers its result, or
/// None for a row that moved. The row stays locked from the check through `publish`, which
/// runs synchronously with no await after the check: a caller cancelled before the check
/// publishes nothing, and one cancelled later has already published under the lock.
pub async fn publish_bound<T: Send>(
    pool: &Pool,
    pending: &Pending,
    publish: impl FnOnce() -> T + Send,
) -> Result<Option<T>, TransactionError> {
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        Ok(locked_binds(tx, pending).await?.then(publish))
    })
    .await
}

/// Locks the row until `tx` ends and answers whether it still has `pending`'s binding.
pub(crate) async fn locked_binds(
    tx: &Transaction<'_>,
    pending: &Pending,
) -> Result<bool, TransactionError> {
    let rows = session_rows(
        tx,
        SessionSelector::SessionIds(&[pending.id]),
        RowLock::ForUpdate,
    )
    .await?;
    Ok(rows.first().is_some_and(|row| pending.binds(row)))
}
