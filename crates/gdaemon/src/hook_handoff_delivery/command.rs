//! Submit a staged compact command within one terminal action hold.

use std::{future::Future, sync::Arc, time::Duration};

use gobby_core::route_family::BoxFut;
use gobby_sessions::handoff_dispatch::DeliveryClaim;
use tokio::time::sleep;

const RENEW_AFTER: Duration = Duration::from_secs(4);
const EFFECT_RECHECK: Duration = Duration::from_secs(1);

use crate::hook_handlers::compact_continuation::{CLAUDE_COMPACT, DROID_COMPRESS};

pub(super) fn command_for_source(source: &str) -> Option<&'static str> {
    match source {
        "claude" => Some(CLAUDE_COMPACT),
        "droid" => Some(DROID_COMPRESS),
        "agy" | "codex" | "grok" => Some("/compact"),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Renewal {
    Renewed,
    EffectInFlight,
    Lost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Submission {
    /// No command bytes were dispatched.
    Refused,
    PreparationRefused(InterruptFailure),
    /// Command text or Enter may have reached the terminal. Await provider proof.
    Unconfirmed,
    /// Command dispatch returned success. The provider boundary is still required.
    Submitted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterruptFailure {
    ObservationUnavailable,
    Unconfirmed,
}

/// One held and verified terminal composer. Its guard releases on drop.
/// These operations must check the same live binding and hold before a write.
pub trait CompactComposer: Send + Sync {
    fn bind_claim(&self, _claim: Arc<DeliveryClaim>) {}
    fn renew(&self) -> BoxFut<'_, Renewal>;
    fn has_exact_command<'a>(&'a self, command: &'a str) -> BoxFut<'a, bool>;
    /// Verify the live seat, settle or interrupt its turn, and save its ready baseline.
    fn prepare<'a>(&'a self, command: &'a str) -> BoxFut<'a, bool>;
    fn preparation_failure(&self) -> Option<InterruptFailure> {
        None
    }
    /// Perform the single bounded blind wipe under the verified lease.
    fn wipe(&self) -> BoxFut<'_, bool>;
    /// Submit once. Any provider-specific confirmation write stays under this guard.
    fn submit<'a>(&'a self, command: &'a str, enter_only: bool) -> BoxFut<'a, Submission>;
}

async fn renew_until_lost(composer: &impl CompactComposer) {
    let mut next = RENEW_AFTER;
    loop {
        sleep(next).await;
        next = match composer.renew().await {
            Renewal::Renewed => RENEW_AFTER,
            Renewal::EffectInFlight => EFFECT_RECHECK,
            Renewal::Lost => return,
        };
    }
}

async fn prepare(composer: &impl CompactComposer, command: &str) -> Option<bool> {
    if composer.has_exact_command(command).await {
        return Some(true);
    }
    if !composer.prepare(command).await {
        return None;
    }
    if composer.has_exact_command(command).await {
        return Some(true);
    }
    composer.wipe().await.then_some(false)
}

pub async fn submit_compact_command<F>(
    composer: impl CompactComposer,
    command: &str,
    arm_waiter: impl FnOnce() -> F,
) -> Submission
where
    F: Future<Output = bool>,
{
    if !matches!(command, "/compact" | CLAUDE_COMPACT | DROID_COMPRESS) {
        return Submission::Refused;
    }
    let renewal = renew_until_lost(&composer);
    tokio::pin!(renewal);
    let enter_only = tokio::select! {
        biased;
        () = &mut renewal => return Submission::Refused,
        prepared = prepare(&composer, command) => prepared,
    };
    let Some(enter_only) = enter_only else {
        return composer
            .preparation_failure()
            .map_or(Submission::Refused, Submission::PreparationRefused);
    };
    let armed = tokio::select! {
        biased;
        () = &mut renewal => return Submission::Refused,
        armed = async { arm_waiter().await } => armed,
    };
    if !armed {
        return Submission::Refused;
    }
    let mut attempted = false;
    tokio::select! {
        biased;
        () = &mut renewal => {
            if attempted { Submission::Unconfirmed } else { Submission::Refused }
        },
        result = async {
            attempted = true;
            composer.submit(command, enter_only).await
        } => result,
    }
}

#[cfg(test)]
#[path = "command_tests.rs"]
mod tests;
