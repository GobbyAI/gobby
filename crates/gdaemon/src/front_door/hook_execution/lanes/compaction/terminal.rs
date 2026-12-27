//! The terminal half of a compaction: the turn composer records the submit, the worker handoff
//! settles the boundary, and the Python worker continues a Grok handoff.

use std::sync::Arc;
use std::time::Duration;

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
    pub(super) pool: Arc<gobby_core::postgres_pool::Pool>,
}

/// The owners for one delivery's admitted binding, the only session they act on.
pub(super) struct BoundTerminal<'a> {
    pub(super) owners: &'a TerminalOwners,
    pub(super) binding: WakeBinding<'a>,
}

impl CompactionTerminal for BoundTerminal<'_> {
    fn record_submit(&self, _: CompactionTarget) -> CompactionEffect<'_> {
        Box::pin(async {
            self.owners
                .turns
                .submitted(self.binding)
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
            let worker = self.owners.worker.under_lease(&self.owners.pool);
            let continuation = CompactContinuation {
                worker: &worker,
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
