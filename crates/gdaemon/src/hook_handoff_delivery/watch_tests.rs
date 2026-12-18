use std::{cell::Cell, future::ready};

use chrono::TimeDelta;
use tokio::time::Instant;

use super::*;

#[tokio::test(start_paused = true)]
async fn codex_only_continues_on_fresh_compact_and_yields_to_staged_waiter() {
    let scans = Cell::new(0);
    let start = Instant::now();
    let decision = watch_codex_compact(
        || {
            scans.set(scans.get() + 1);
            ready(Ok::<_, ()>(scans.get() == 2))
        },
        || ready(false),
    )
    .await;
    assert_eq!(decision, WatchDecision::ContinueAndRelease);
    assert_eq!(scans.get(), 2);
    assert_eq!(start.elapsed(), WATCH_POLL * 2);
    let decision = watch_codex_compact(|| ready(Ok::<_, ()>(true)), || ready(true)).await;
    assert_eq!(decision, WatchDecision::StagedWaiter);
}

#[tokio::test(start_paused = true)]
async fn codex_watch_timeout_and_observation_failure_only_release() {
    let start = Instant::now();
    let decision = watch_codex_compact(|| ready(Ok::<_, ()>(false)), || ready(false)).await;
    assert_eq!(decision, WatchDecision::Release);
    assert_eq!(start.elapsed(), WATCH_WINDOW);
    let start = Instant::now();
    let decision = watch_codex_compact(|| ready(Err::<bool, _>(())), || ready(false)).await;
    assert_eq!(decision, WatchDecision::Release);
    assert_eq!(start.elapsed(), WATCH_POLL);
}

#[test]
fn restart_confirms_an_already_running_compact_without_resubmission() {
    let now = Utc::now();
    let recent = now - TimeDelta::minutes(1);
    let expired = now - TimeDelta::minutes(31);
    assert_eq!(
        reclaim_dispatch(recent, now, false, true),
        Reclaim::ConfirmOnly
    );
    assert_eq!(
        reclaim_dispatch(expired, now, true, true),
        Reclaim::Confirmed
    );
    assert_eq!(
        reclaim_dispatch(expired, now, false, true),
        Reclaim::Expired
    );
    assert_eq!(reclaim_dispatch(recent, now, false, false), Reclaim::Submit);
}

#[tokio::test(start_paused = true)]
async fn codex_readiness_honors_receipt_custody_and_the_freshness_window() {
    let mut frames = [Readiness::Waiting, Readiness::Ready].into_iter();
    assert_eq!(
        wait_for_codex_readiness(|| ready(frames.next().expect("receipt is now visible"))).await,
        Readiness::Ready
    );
    assert_eq!(
        wait_for_codex_readiness(|| ready(Readiness::WaitForReceipt)).await,
        Readiness::WaitForReceipt
    );
    let started = Instant::now();
    assert_eq!(
        wait_for_codex_readiness(|| ready(Readiness::Waiting)).await,
        Readiness::Expired
    );
    assert_eq!(started.elapsed(), WATCH_WINDOW);
}
