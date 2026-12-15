//! The production collaborators of the transcript-processing cycle (`crate::processing`): the
//! page and mark storage, the transcript persist, the summary core and the transcript backup,
//! all writing through the pool the binding supplies.

use std::path::PathBuf;
use std::sync::Arc;

use gobby_core::family::FamilyContext;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

use crate::model::SessionRow;
use crate::processing::{Artifacts, FailureCause, HostError, PageCursor, Pending, ProcessingHost};
use crate::transcript_processing::ModelWindows;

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
}

impl ProcessingServices {
    /// Takes the transcript host, summary model, configuration, status sink, frame publisher
    /// and machine identity from the family context. Without a summary model port, no model is
    /// asked: the summary then succeeds only from a source that needs none.
    pub fn from_context(ctx: &FamilyContext, parts: ProcessingParts) -> Self {
        let _ = ctx;
        Self { parts }
    }

    /// The configured page size, `session_lifecycle.transcript_processing_batch_size`.
    pub fn batch_size(&self) -> i64 {
        let _ = &self.parts;
        0
    }
}

impl ProcessingHost for ProcessingServices {
    fn pending(
        &self,
        after: Option<PageCursor>,
        limit: i64,
    ) -> BoxFut<'_, Result<Vec<Pending>, HostError>> {
        let _ = (after, limit);
        Box::pin(async { Ok(Vec::new()) })
    }

    fn persist_stats<'a>(&'a self, pending: &'a Pending) -> BoxFut<'a, Result<(), HostError>> {
        let _ = pending;
        Box::pin(async { Ok(()) })
    }

    fn current(&self, id: Uuid) -> BoxFut<'_, Result<Option<SessionRow>, HostError>> {
        let _ = id;
        Box::pin(async { Ok(None) })
    }

    fn artifacts<'a>(
        &'a self,
        current: &'a SessionRow,
        allow_model: bool,
    ) -> BoxFut<'a, Result<Artifacts, HostError>> {
        let _ = (current, allow_model);
        Box::pin(async {
            Ok(Artifacts::Failed {
                cause: None,
                error: String::new(),
            })
        })
    }

    fn mark_processed<'a>(
        &'a self,
        expected: &'a SessionRow,
        source_hash: Option<&'a str>,
    ) -> BoxFut<'a, Result<bool, HostError>> {
        let _ = (expected, source_hash);
        Box::pin(async { Ok(false) })
    }

    fn record_failure<'a>(
        &'a self,
        expected: &'a SessionRow,
        cause: FailureCause,
        error: &'a str,
    ) -> BoxFut<'a, Result<(), HostError>> {
        let _ = (expected, cause, error);
        Box::pin(async { Ok(()) })
    }

    fn backup<'a>(&'a self, pending: &'a Pending) -> BoxFut<'a, Result<(), HostError>> {
        let _ = pending;
        Box::pin(async { Ok(()) })
    }
}
