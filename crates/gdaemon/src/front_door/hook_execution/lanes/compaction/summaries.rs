//! Schedules a boundary summary beside the hook, which never waits for it.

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

impl CompactionSummaries for Summaries {
    fn schedule<'a>(
        &'a self,
        target: CompactionTarget,
        _event: &'a HookEvent,
    ) -> CompactionEffect<'a> {
        Box::pin(async move {
            let services = (self.services)().ok_or_else(|| HandlerError::SeamUnavailable {
                message: "The session services are not bound".into(),
            })?;
            tokio::spawn(async move {
                let outcome = services
                    .generate_hook_summary(target.id, target.scope)
                    .await;
                if outcome != HookSummaryOutcome::Stored {
                    tracing::warn!(session = %target.id, ?outcome, "no hook summary was stored");
                }
            });
            Ok(())
        })
    }
}

impl SummaryScheduler for Summaries {
    fn schedule(&self, _target: CompactionTarget) -> Result<(), HandlerError> {
        Err(HandlerError::SeamUnavailable {
            message: "the compaction lane's summary scheduler is unbound".to_owned(),
        })
    }
}
