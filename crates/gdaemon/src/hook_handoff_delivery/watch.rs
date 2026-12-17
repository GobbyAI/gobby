//! Ownership decisions for Codex's out-of-band compact watcher and staged recovery.

use std::{future::Future, time::Duration};

use chrono::{DateTime, TimeDelta, Utc};
use tokio::time::{Instant, sleep_until, timeout_at};

pub const WATCH_POLL: Duration = Duration::from_secs(2);
pub const WATCH_WINDOW: Duration = Duration::from_secs(600);
pub const READY_POLL: Duration = Duration::from_millis(250);

/// Read only records appended to the verified provider transcript after the
/// caller established its baseline. Cursor I/O stays off the hook executor.
pub async fn observe_compact_transcript(
    mut cursor: gobby_sessions::tail_cursor::TailCursor,
    source: &'static str,
) -> bool {
    let deadline = Instant::now() + WATCH_WINDOW;
    while Instant::now() < deadline {
        sleep_until((Instant::now() + WATCH_POLL).min(deadline)).await;
        let scan = tokio::task::spawn_blocking(move || {
            let compacted = cursor.saw_fresh_compacted(source);
            (cursor, compacted)
        });
        match timeout_at(deadline, scan).await {
            Ok(Ok((_, Ok(true)))) => return true,
            Ok(Ok((next, Ok(false)))) => cursor = next,
            _ => return false,
        }
    }
    false
}

#[derive(Debug, PartialEq, Eq)]
pub enum WatchDecision {
    ContinueAndRelease,
    Release,
    StagedWaiter,
}

pub async fn watch_codex_compact<Scan, Output, E>(
    mut observe: impl FnMut() -> Scan,
    submitted_waiter: impl FnOnce() -> Output,
) -> WatchDecision
where
    Scan: Future<Output = Result<bool, E>>,
    Output: Future<Output = bool>,
{
    let deadline = Instant::now() + WATCH_WINDOW;
    let mut compacted = false;
    while Instant::now() < deadline {
        sleep_until((Instant::now() + WATCH_POLL).min(deadline)).await;
        match timeout_at(deadline, observe()).await {
            Ok(Ok(true)) => {
                compacted = true;
                break;
            }
            Ok(Ok(false)) => {}
            Ok(Err(_)) | Err(_) => break,
        }
    }
    if submitted_waiter().await {
        WatchDecision::StagedWaiter
    } else if compacted {
        WatchDecision::ContinueAndRelease
    } else {
        WatchDecision::Release
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reclaim {
    Confirmed,
    ConfirmOnly,
    Submit,
    Expired,
}

pub fn reclaim_dispatch(
    started_at: DateTime<Utc>,
    now: DateTime<Utc>,
    confirmed: bool,
    awaiting_handoff: bool,
) -> Reclaim {
    if confirmed {
        Reclaim::Confirmed
    } else if started_at <= now - TimeDelta::minutes(30) {
        Reclaim::Expired
    } else if awaiting_handoff {
        Reclaim::ConfirmOnly
    } else {
        Reclaim::Submit
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Readiness {
    Waiting,
    Ready,
    WaitForReceipt,
    Stopped,
    Expired,
}

pub async fn wait_for_codex_readiness<F>(mut observe: impl FnMut() -> F) -> Readiness
where
    F: Future<Output = Readiness>,
{
    let deadline = Instant::now() + WATCH_WINDOW;
    while Instant::now() < deadline {
        match timeout_at(deadline, observe()).await {
            Ok(Readiness::Waiting) => {
                sleep_until((Instant::now() + READY_POLL).min(deadline)).await
            }
            Ok(outcome) => return outcome,
            Err(_) => break,
        }
    }
    Readiness::Expired
}

#[cfg(test)]
#[path = "watch_tests.rs"]
mod tests;
