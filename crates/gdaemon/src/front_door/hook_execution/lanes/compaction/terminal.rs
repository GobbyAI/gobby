//! The terminal half of a compaction: submit recording, boundary settlement, and continuation.

use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::Pool;
use gobby_ingress::seams::HandlerError;
use tokio::time::Instant;

use super::super::{TurnComposer, WorkerHandoff};
use crate::hook_handlers::compaction::{
    CompactionEffect, CompactionSession, CompactionTarget, CompactionTerminal,
};
use crate::hook_handlers::composer::provider_recovery::WakeBinding;
use crate::hook_handlers::composer::worker_compact::{CompactContinuation, PostCompactTerminal};
use crate::lifecycle::worker_ops::WorkerOps;

const CONTINUATION: Duration = Duration::from_secs(5);

/// The daemon's terminal owners, shared by every delivery.
pub(super) struct TerminalOwners {
    pub(super) pool: Arc<Pool>,
    pub(super) turns: Arc<dyn TurnComposer>,
    pub(super) handoff: Arc<dyn WorkerHandoff>,
    pub(super) worker: Arc<WorkerOps>,
}

/// The owners for one delivery's admitted binding, the only session they act on.
pub(super) struct BoundTerminal<'a> {
    pub(super) owners: &'a TerminalOwners,
    pub(super) binding: WakeBinding<'a>,
}

impl CompactionTerminal for BoundTerminal<'_> {
    fn record_submit(&self, _: CompactionTarget, at: DateTime<Utc>) -> CompactionEffect<'_> {
        Box::pin(async move {
            self.owners
                .turns
                .submitted(self.binding, at)
                .await
                .map_err(|_| HandlerError::SeamUnavailable {
                    message: "The compaction submit could not be recorded".into(),
                })
        })
    }

    fn watch_codex_compact(&self, _: CompactionTarget) -> CompactionEffect<'_> {
        Box::pin(async {
            self.owners.handoff.codex_compact_watch(self.binding).await;
            Ok(())
        })
    }

    fn notify_compact_boundary<'a>(
        &'a self,
        _: CompactionTarget,
        _: &'a CompactionSession,
    ) -> CompactionEffect<'a> {
        Box::pin(async {
            self.owners.handoff.compact_boundary(self.binding).await;
            Ok(())
        })
    }

    fn continue_handoff<'a>(
        &'a self,
        target: CompactionTarget,
        session: &'a CompactionSession,
    ) -> CompactionEffect<'a> {
        Box::pin(async move {
            if self.owners.handoff.continue_native(self.binding).await {
                return Ok(());
            }
            let continuation = CompactContinuation {
                pool: &self.owners.pool,
                worker: &self.owners.worker,
                deadline: Instant::now() + CONTINUATION,
            };
            PostCompactTerminal {
                continuation: &continuation,
                terminal: self,
            }
            .continue_handoff(target, session)
            .await
        })
    }
}
