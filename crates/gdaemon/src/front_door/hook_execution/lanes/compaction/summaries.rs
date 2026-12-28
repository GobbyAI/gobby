//! A live hook schedules its boundary summary under its write fence. A detached replay
//! owns the summary generation inside its deadline.

use gobby_core::postgres_pool::FenceCapture;
use gobby_core::route_family::BoxFut;
use gobby_ingress::seams::HandlerError;
use gobby_sessions::SessionServices;
use gobby_sessions::hook_summary::HookSummaryOutcome;
use gobby_workflows::event::HookEvent;

use super::SummaryScheduler;
use crate::hook_handlers::compaction::{CompactionEffect, CompactionSummaries, CompactionTarget};

#[cfg(test)]
#[path = "summaries/tests.rs"]
mod tests;

pub(super) struct Summaries {
    /// Reads the daemon's one shared session services, bound once serve is up.
    pub(super) services: fn() -> Option<&'static SessionServices>,
}

impl Summaries {
    /// Starts the summary of `target` on its own task, carrying the caller's fence capture, with
    /// the whole limit for each of its transactions.
    fn start(&self, target: CompactionTarget) -> Result<(), HandlerError> {
        let services = (self.services)().ok_or_else(|| HandlerError::SeamUnavailable {
            message: "The session services are not bound".into(),
        })?;
        tokio::spawn(FenceCapture::carry_apart(async move {
            let outcome = services
                .generate_hook_summary(target.id, target.scope)
                .await;
            if outcome != HookSummaryOutcome::Stored {
                tracing::warn!(
                    target: "gobby.daemon",
                    session = %target.id,
                    ?outcome,
                    "no hook summary was stored"
                );
            }
        }));
        Ok(())
    }
}

impl CompactionSummaries for Summaries {
    fn schedule<'a>(
        &'a self,
        target: CompactionTarget,
        _event: &'a HookEvent,
    ) -> CompactionEffect<'a> {
        Box::pin(async move { self.start(target) })
    }
}

impl SummaryScheduler for Summaries {
    fn schedule(&self, target: CompactionTarget) -> Result<(), HandlerError> {
        self.start(target)
    }

    fn generate_owned(&self, target: CompactionTarget) -> BoxFut<'_, Result<(), HandlerError>> {
        Box::pin(async move {
            let services = (self.services)().ok_or_else(|| HandlerError::SeamUnavailable {
                message: "The session services are not bound".into(),
            })?;
            let outcome = services
                .generate_owned_hook_summary(target.id, target.scope)
                .await;
            if outcome != HookSummaryOutcome::Stored {
                tracing::warn!(
                    target: "gobby.daemon",
                    session = %target.id,
                    ?outcome,
                    "no hook summary was stored"
                );
            }
            Ok(())
        })
    }
}
