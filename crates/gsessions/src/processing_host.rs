//! The production collaborators of the transcript-processing cycle (`crate::processing`): the
//! page and mark storage, the transcript persist, the summary core and the transcript backup,
//! all writing through the pool the binding supplies. The persist and the backup act only while
//! the row still has the machine, project, source, external id and transcript path its page
//! observed.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use gobby_core::family::{ConfigEpoch, FamilyContext, FramePublisher};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use serde_json::Value;
use tokio::sync::watch;
use uuid::Uuid;

use crate::family::{local_machine_at, publish_frame, status_sink};
use crate::model::SessionRow;
use crate::mutate::StatusSink;
use crate::ports::{SummaryModel, SummaryModelFailure, SummaryModelPort, SummaryModelRequest};
use crate::processing::{
    Artifacts, FailureCause, HostError, PageCursor, Pending, ProcessingHost,
    mark_transcript_processed, pending_transcript_sessions, publish_bound,
    record_processing_failure,
};
use crate::store::{RowLock, SessionSelector, session_rows};
use crate::summaries::{CoreCause, SummaryDeps, SummaryFlights};
use crate::transcript_processing::{ModelWindows, TranscriptPersist, persist_pending_transcript};
use crate::transcript_restore::stage_confined_backup;
use crate::transcript_service::TranscriptHost;

const BATCH_KEY: &str = "session_lifecycle.transcript_processing_batch_size";
const INTERVAL_KEY: &str = "session_lifecycle.transcript_processing_interval_minutes";

/// Python's `generation_error` when the summary has no model to ask.
const NO_MODEL: &str = "Session summary LLM feature config not available";

/// The setting's integer value within `1..=max`; a missing, non-integer, nonpositive or
/// out-of-range value is the default.
fn setting_or(epoch: &ConfigEpoch, key: &str, max: i64, default: i64) -> i64 {
    epoch
        .active_values
        .get(key)
        .and_then(Value::as_i64)
        .filter(|value| (1..=max).contains(value))
        .unwrap_or(default)
}

/// The page size each cycle reads, `session_lifecycle.transcript_processing_batch_size`: any
/// positive integer, default 10.
pub fn batch_size(epoch: &ConfigEpoch) -> i64 {
    setting_or(epoch, BATCH_KEY, i64::MAX, 10)
}

/// The sleep after each cycle, `session_lifecycle.transcript_processing_interval_minutes`: 1 to
/// 1,440 minutes, default 5, as the chat attachment sweep bounds its minute cadence.
pub fn interval(epoch: &ConfigEpoch) -> Duration {
    Duration::from_secs(setting_or(epoch, INTERVAL_KEY, 24 * 60, 5).unsigned_abs() * 60)
}

/// What the binding supplies beyond the family context.
pub struct ProcessingParts {
    /// The pool every write goes through: the binding's lease-fenced pool.
    pub pool: Arc<Pool>,
    /// The model window lookup the transcript persist takes.
    pub windows: Arc<dyn ModelWindows>,
    /// The transcript index cache the persist stores its index in.
    pub index_cache: PathBuf,
}

/// The cycle's collaborators for one bound step.
pub struct ProcessingServices {
    parts: ProcessingParts,
    home: PathBuf,
    transcripts: Option<Arc<TranscriptHost>>,
    config: watch::Receiver<ConfigEpoch>,
    publisher: Arc<dyn FramePublisher>,
    sink: StatusSink,
    summary_model: Option<Arc<SummaryModelPort>>,
}

impl ProcessingServices {
    /// Takes the transcript host, summary model, configuration, status sink, frame publisher
    /// and machine identity from the family context. Without a summary model port, no model is
    /// asked: the summary then succeeds only from a source that needs none.
    pub fn from_context(ctx: &FamilyContext, parts: ProcessingParts) -> Self {
        Self {
            parts,
            home: ctx.home().to_path_buf(),
            transcripts: ctx.extension::<TranscriptHost>(),
            config: ctx.subscribe_config(),
            publisher: ctx.publisher(),
            sink: status_sink(ctx),
            summary_model: ctx.extension::<SummaryModelPort>(),
        }
    }

    /// The configured page size, `session_lifecycle.transcript_processing_batch_size`.
    pub fn batch_size(&self) -> i64 {
        batch_size(&self.epoch())
    }

    fn epoch(&self) -> ConfigEpoch {
        self.config.borrow().clone()
    }

    fn pool(&self) -> &Pool {
        &self.parts.pool
    }
}

/// The model of a summary the cycle allows no model for, and of one with no model port: it
/// answers unavailable and generates nothing.
struct AbsentModel;

impl SummaryModel for AbsentModel {
    fn generate(
        &self,
        _request: SummaryModelRequest,
    ) -> BoxFut<'_, Result<String, SummaryModelFailure>> {
        Box::pin(async { Err(SummaryModelFailure::Unavailable(NO_MODEL.to_owned())) })
    }
}

fn host_error<E>(_error: E) -> HostError {
    HostError
}

impl ProcessingHost for ProcessingServices {
    fn pending(
        &self,
        after: Option<PageCursor>,
        limit: i64,
    ) -> BoxFut<'_, Result<Vec<Pending>, HostError>> {
        Box::pin(async move {
            let machine = local_machine_at(&self.home).ok_or(HostError)?;
            pending_transcript_sessions(self.pool(), machine, after, limit)
                .await
                .map_err(host_error)
        })
    }

    fn persist_stats<'a>(&'a self, pending: &'a Pending) -> BoxFut<'a, Result<(), HostError>> {
        Box::pin(async move {
            let transcripts = self.transcripts.as_ref().ok_or(HostError)?;
            let roots = transcripts.transcript_roots(Some(&self.epoch()));
            let persisted = persist_pending_transcript(
                &TranscriptPersist {
                    pool: self.pool(),
                    transcript_roots: &roots,
                    index_cache: &self.parts.index_cache,
                    windows: self.parts.windows.as_ref(),
                    now: Utc::now(),
                },
                pending,
            )
            .await
            .map_err(host_error)?;
            // Each frame announces a usage write that committed while the row had the page's
            // binding, so it goes out after that commit, the only truthful order, to the
            // audience of that committed write; a later move does not retract it.
            for frame in &persisted.token_events {
                publish_frame(self.publisher.as_ref(), frame);
            }
            Ok(())
        })
    }

    fn current(&self, id: Uuid) -> BoxFut<'_, Result<Option<SessionRow>, HostError>> {
        Box::pin(async move {
            let rows = self
                .pool()
                .transaction(None, async |tx| -> Result<_, TransactionError> {
                    session_rows(tx, SessionSelector::SessionIds(&[id]), RowLock::None).await
                })
                .await
                .map_err(host_error)?;
            Ok(rows.into_iter().next())
        })
    }

    fn artifacts<'a>(
        &'a self,
        current: &'a SessionRow,
        allow_model: bool,
    ) -> BoxFut<'a, Result<Artifacts, HostError>> {
        Box::pin(async move {
            let model: Arc<dyn SummaryModel> = match (&self.summary_model, allow_model) {
                (Some(port), true) => Arc::clone(&port.0),
                _ => Arc::new(AbsentModel),
            };
            let deps = SummaryDeps {
                pool: Arc::clone(&self.parts.pool),
                transcripts: self.transcripts.clone(),
                config: self.epoch(),
                model,
                sink: Arc::clone(&self.sink),
                persist: true,
            };
            let core = SummaryFlights::generate_unshared(deps, current.clone())
                .await
                .map_err(host_error)?;
            let text = |key: &str| {
                core.result
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
            };
            if core.result.get("success") == Some(&Value::Bool(true)) {
                return Ok(Artifacts::Valid {
                    source_hash: text("source_context_hash").map(str::to_owned),
                });
            }
            // Python drops the no-provider error of a summary it asked no model for: the
            // fallback's invalid output is then deterministic.
            let unasked = !allow_model && core.cause == Some(CoreCause::ModelUnavailable);
            let cause = match core.cause {
                Some(CoreCause::Spent(cause)) => Some(cause),
                Some(CoreCause::ModelUnavailable) if unasked => Some(FailureCause::InvalidSummary),
                _ => None,
            };
            let generation = if unasked {
                None
            } else {
                text("generation_error")
            };
            let error = generation.or_else(|| text("error")).unwrap_or_default();
            Ok(Artifacts::Failed {
                cause,
                error: error.to_owned(),
            })
        })
    }

    fn mark_processed<'a>(
        &'a self,
        expected: &'a SessionRow,
        source_hash: Option<&'a str>,
    ) -> BoxFut<'a, Result<bool, HostError>> {
        Box::pin(async move {
            mark_transcript_processed(self.pool(), expected, source_hash)
                .await
                .map_err(host_error)
        })
    }

    fn record_failure<'a>(
        &'a self,
        expected: &'a SessionRow,
        cause: FailureCause,
        error: &'a str,
    ) -> BoxFut<'a, Result<(), HostError>> {
        Box::pin(async move {
            record_processing_failure(self.pool(), expected, cause, error)
                .await
                .map(drop)
                .map_err(host_error)
        })
    }

    fn backup<'a>(&'a self, pending: &'a Pending) -> BoxFut<'a, Result<(), HostError>> {
        Box::pin(async move {
            let (Some(transcripts), Some(path)) = (
                self.transcripts.as_ref(),
                pending
                    .transcript_path
                    .as_deref()
                    .filter(|path| !path.is_empty()),
            ) else {
                return Ok(());
            };
            if pending.external_id.is_empty() {
                return Ok(());
            }
            let epoch = self.epoch();
            let archive = transcripts.archive_root(Some(&epoch));
            let roots = transcripts.transcript_roots(Some(&epoch));
            let (external_id, path) = (pending.external_id.clone(), PathBuf::from(path));
            // The blocking step only stages: it opens a regular file inside the transcript
            // folders, through its held folder and never through a link (a missing one is
            // skipped), and writes the archive to a hidden file. A cancelled caller drops the
            // stage, which removes that file.
            let staged = transcripts
                .blocking(move || stage_confined_backup(&external_id, &path, &roots, &archive))
                .await
                .map_err(host_error)?;
            let Some(staged) = staged else {
                return Ok(());
            };
            // The summary may have taken a model call: the archive is published only under the
            // row's lock, while the row still has the page's binding.
            publish_bound(self.pool(), pending, || staged.publish())
                .await
                .map(drop)
                .map_err(host_error)
        })
    }
}
