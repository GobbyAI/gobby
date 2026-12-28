//! The provider resume: one self-origin row in the seat's mailbox, then one live wake through the
//! worker, as Python's dispatcher persists before it wakes (wake.py:288-306).

use std::sync::Arc;

use gobby_agents::host::AttentionHost;
use gobby_agents::messaging::mailbox::provider_resume::ProviderErrorResume;
use gobby_agents::messaging::mailbox::{
    Mailbox, Message, WakeDispatcher, WakeOutcome as MessageWake,
};
use gobby_agents::messaging::wake::{
    LiveWake, LiveWakeDispatcher, WAKE_PROMPT, WakeRequest, WebChatWake,
};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;

use crate::agent_tools::attachment_wakes::dispatch_live_wakes;
use crate::hook_handlers::composer::stop_ports::ProviderResumeWake;
use crate::hook_handlers::stop::WakeOutcome;
use crate::lifecycle::worker_handshake::WorkerChannel;
use crate::lifecycle::worker_ops::WorkerOps;

#[cfg(test)]
mod tests;

pub(super) struct WorkerResume<C> {
    pool: Arc<Pool>,
    mailbox: Mailbox,
    ops: WorkerOps<C>,
}

impl<C> WorkerResume<C> {
    pub(super) fn new(pool: Arc<Pool>, ops: WorkerOps<C>) -> Self {
        Self {
            mailbox: Mailbox::new(Arc::clone(&pool), Arc::new(NoMailboxWake)),
            pool,
            ops,
        }
    }
}

impl<C: WorkerChannel + Send + Sync + 'static> ProviderResumeWake for WorkerResume<C> {
    /// Logs nothing: the caller raises the seat's attention on a failure.
    fn resume<'a>(&'a self, resume: ProviderErrorResume<'a>) -> BoxFut<'a, WakeOutcome> {
        Box::pin(async move {
            let capture = self.pool.effective_capture();
            let queued = capture
                .clone()
                .scope(self.mailbox.write_provider_error_resume(resume))
                .await;
            if !matches!(queued, Ok(Some(_))) {
                return WakeOutcome::Failed;
            }
            let ops = self.ops.with_capture(Some(capture));
            let Ok(outcomes) = dispatch_live_wakes(&ops, &[resume.session_id], false).await else {
                return WakeOutcome::Failed;
            };
            let Some(outcome) = outcomes.first() else {
                return WakeOutcome::Failed;
            };
            if outcome["delivered"] == true {
                return WakeOutcome::Delivered;
            }
            match outcome["skipped"].as_str() {
                // A debounced seat was woken moments ago, and its queued row waits for that turn.
                Some("session_active" | "debounced") => WakeOutcome::SessionActive,
                _ => WakeOutcome::Failed,
            }
        })
    }
}

/// The provider resume through the daemon's own dispatcher: the row, then one live wake, with no
/// worker request. Production selects [`WorkerResume`] until activation.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "dormant until native resume activation")
)]
pub(super) struct NativeResume {
    mailbox: Mailbox,
    dispatcher: Arc<LiveWakeDispatcher>,
    host: Arc<dyn AttentionHost>,
    web_chat: Arc<dyn WebChatWake>,
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "dormant until native resume activation")
)]
impl NativeResume {
    pub(super) fn new(
        pool: Arc<Pool>,
        dispatcher: Arc<LiveWakeDispatcher>,
        host: Arc<dyn AttentionHost>,
        web_chat: Arc<dyn WebChatWake>,
    ) -> Self {
        Self {
            mailbox: Mailbox::new(pool, Arc::new(NoMailboxWake)),
            dispatcher,
            host,
            web_chat,
        }
    }
}

impl ProviderResumeWake for NativeResume {
    /// Logs nothing: the caller raises the seat's attention on a failure.
    fn resume<'a>(&'a self, resume: ProviderErrorResume<'a>) -> BoxFut<'a, WakeOutcome> {
        Box::pin(async move {
            let queued = self.mailbox.write_provider_error_resume(resume).await;
            if !matches!(queued, Ok(Some(_))) {
                return WakeOutcome::Failed;
            }
            // Python's `dispatch_live_wake` defaults: the continue prompt, no unread requirement
            // and no debounce bypass.
            let request = WakeRequest {
                session: resume.session_id,
                prompt: WAKE_PROMPT,
                require_unread: false,
                bypass_debounce: false,
                expected_terminal: None,
            };
            match self
                .dispatcher
                .dispatch(&*self.host, &*self.web_chat, request)
                .await
            {
                Ok(LiveWake::Delivered(_)) => WakeOutcome::Delivered,
                // A debounced seat was woken moments ago, and its queued row waits for that turn.
                Ok(LiveWake::Deferred(_, "session_active" | "debounced")) => {
                    WakeOutcome::SessionActive
                }
                _ => WakeOutcome::Failed,
            }
        })
    }
}

/// The resume row is queued without a mailbox wake; [`WorkerResume`] sends the one live wake.
struct NoMailboxWake;

impl WakeDispatcher for NoMailboxWake {
    fn dispatch<'a>(
        &'a self,
        _: &'a [Message],
    ) -> BoxFut<'a, Result<Vec<MessageWake>, DomainError>> {
        Box::pin(async {
            Err(DomainError::new(
                DomainErrorClass::Internal,
                "a provider resume sends no mailbox wake",
            ))
        })
    }
}
