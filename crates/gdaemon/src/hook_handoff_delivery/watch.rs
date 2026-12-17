//! Ownership decisions for Codex's out-of-band compact watcher and staged recovery.

use std::{future::Future, time::Duration};

use chrono::{DateTime, Utc};

pub const WATCH_POLL: Duration = Duration::from_secs(2);
pub const WATCH_WINDOW: Duration = Duration::from_secs(600);

#[derive(Debug, PartialEq, Eq)]
pub enum WatchDecision {
    ContinueAndRelease,
    Release,
    StagedWaiter,
}

pub async fn watch_codex_compact<Scan, Output, E>(
    _observe: impl FnMut() -> Scan,
    _submitted_waiter: impl FnOnce() -> Output,
) -> WatchDecision
where
    Scan: Future<Output = Result<bool, E>>,
    Output: Future<Output = bool>,
{
    WatchDecision::Release
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reclaim {
    Confirmed,
    ConfirmOnly,
    Submit,
    Expired,
}

pub fn reclaim_dispatch(
    _started_at: DateTime<Utc>,
    _now: DateTime<Utc>,
    _confirmed: bool,
    _awaiting_handoff: bool,
) -> Reclaim {
    Reclaim::Submit
}

#[derive(Debug, PartialEq, Eq)]
pub enum Readiness {
    Waiting,
    Ready,
    WaitForReceipt,
    Stopped,
    Expired,
}

pub async fn wait_for_codex_readiness<F>(_observe: impl FnMut() -> F) -> Readiness
where
    F: Future<Output = Readiness>,
{
    Readiness::Stopped
}

#[cfg(test)]
#[path = "watch_tests.rs"]
mod tests;
