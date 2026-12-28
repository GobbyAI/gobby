use std::io;
use std::sync::Arc;
use std::time::SystemTime;

use chrono::{DateTime, TimeDelta, Utc};
use gobby_agents::messaging::mailbox::{delete_delivered_before_fenced, expire_zombies_fenced};
use gobby_comms::retention::{BATCH_LIMIT, RETENTION_DAYS};

use super::{AttemptContext, NativeContext, NativeFuture, NativeOutcome, NativeStep, NativeStop};
use crate::periodic::run_lease::RunLease;

pub(super) const CUT: &str = "CP-WAVE2-CUT";
pub(super) const ZOMBIES: &str = "zombie-message-cleanup";
pub(super) const MAILBOX_RETENTION: &str = "delivered-mailbox-retention";
#[cfg(unix)]
pub(super) const PROMPTS: &str = "prompt-file-cleanup";

pub(crate) fn checkout_isolation_active() -> bool {
    use gobby_core::config::landing_worktree_limits::CheckoutExpiryOwner;

    CheckoutExpiryOwner::current() == CheckoutExpiryOwner::Native
}

pub(super) fn zombies(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    mailbox_step(context, MailboxCleanup::Zombies)
}

pub(super) fn mailbox_retention(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    mailbox_step(context, MailboxCleanup::Retention)
}

fn mailbox_step(
    context: &NativeContext<'_>,
    cleanup: MailboxCleanup,
) -> io::Result<Arc<dyn NativeStep>> {
    let fence = context
        .fence
        .ok_or_else(|| io::Error::other("Mailbox cleanup requires a lease fence"))?;
    let pool = context
        .family
        .and_then(|family| family.serve_pool())
        .ok_or_else(|| io::Error::other("Mailbox cleanup requires the shared serve pool"))?;
    let lease = RunLease::new(pool, fence).ok_or_else(|| {
        io::Error::other("Mailbox cleanup requires the matching serve pool fence")
    })?;
    Ok(Arc::new(MailboxStep {
        lease,
        cleanup,
        clock: context.clock.unwrap_or(SystemTime::now),
    }))
}

#[derive(Clone, Copy)]
enum MailboxCleanup {
    Zombies,
    Retention,
}

struct MailboxStep {
    lease: RunLease,
    cleanup: MailboxCleanup,
    clock: fn() -> SystemTime,
}

impl NativeStep for MailboxStep {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        self.run_attempt(stop, None)
    }

    fn run_attempt(&self, stop: NativeStop, attempt: Option<&AttemptContext>) -> NativeFuture {
        let anchor = attempt.map_or_else(self.clock, |attempt| attempt.utc_anchor);
        let lease = self.lease.clone();
        let cleanup = self.cleanup;
        Box::pin(self.lease.clone().run(async move {
            if *stop.0.borrow() {
                return outcome(Ok(0));
            }
            let (result, step) = match cleanup {
                MailboxCleanup::Zombies => (expire_zombies_fenced(lease.pool()).await, ZOMBIES),
                MailboxCleanup::Retention => {
                    let cutoff = DateTime::<Utc>::from(anchor) - TimeDelta::days(RETENTION_DAYS);
                    (
                        delete_delivered_before_fenced(lease.pool(), cutoff, BATCH_LIMIT).await,
                        MAILBOX_RETENTION,
                    )
                }
            };
            if let Ok(count) = result.as_ref()
                && *count > 0
            {
                tracing::info!(target: "gobby.agents", step, count, "Mailbox cleanup completed");
            }
            outcome(result.map_err(|_| "Mailbox cleanup transaction failed"))
        }))
    }
}

#[cfg(unix)]
pub(super) fn prompts(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    Ok(Arc::new(PromptSweep {
        clock: context.clock.unwrap_or(SystemTime::now),
    }))
}

#[cfg(unix)]
struct PromptSweep {
    clock: fn() -> SystemTime,
}

#[cfg(unix)]
impl NativeStep for PromptSweep {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        self.run_attempt(stop, None)
    }

    fn run_attempt(&self, stop: NativeStop, attempt: Option<&AttemptContext>) -> NativeFuture {
        let anchor = attempt.map_or_else(self.clock, |attempt| attempt.utc_anchor);
        Box::pin(async move {
            let result = tokio::task::spawn_blocking(move || {
                if *stop.0.borrow() {
                    return 0;
                }
                let directory = std::env::temp_dir().join("gobby-prompts");
                crate::agent_prompt_sweep::sweep_prompt_files(&directory, anchor) as u64
            })
            .await
            .map_err(|_| "Prompt cleanup worker failed");
            outcome(result)
        })
    }
}

fn outcome(result: Result<u64, &'static str>) -> NativeOutcome {
    let (count, error) = match result {
        Ok(count) => (Some(count), None),
        Err(error) => (None, Some(error.to_owned())),
    };
    NativeOutcome {
        ok: error.is_none(),
        error,
        next_delay: None,
        count,
    }
}
