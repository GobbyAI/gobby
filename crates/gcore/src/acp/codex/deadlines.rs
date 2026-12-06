use std::future::{pending, poll_fn};
use std::pin::pin;
use std::task::Poll;
use std::time::Duration;

use tokio::time::advance;

use super::{CodexClock, wait_for};

#[tokio::test(start_paused = true)]
async fn codex_rpc_cancel_and_stop_use_python_timeouts() {
    const LAST_TICK: Duration = Duration::from_millis(1);
    for (clock, duration) in [
        (CodexClock::Response, Duration::from_secs(60)),
        (CodexClock::ForcedClose, Duration::from_secs(5)),
        (CodexClock::CancelledTurn, Duration::from_secs(2)),
        (CodexClock::EventPoll, Duration::from_millis(100)),
    ] {
        let mut timer = pin!(wait_for(clock, pending::<()>()));
        assert!(
            poll_fn(|cx| Poll::Ready(timer.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        advance(duration - LAST_TICK).await;
        assert!(
            poll_fn(|cx| Poll::Ready(timer.as_mut().poll(cx)))
                .await
                .is_pending(),
            "{clock:?} expired before {duration:?}"
        );
        advance(LAST_TICK).await;
        assert!(
            matches!(
                poll_fn(|cx| Poll::Ready(timer.as_mut().poll(cx))).await,
                Poll::Ready(Err(_))
            ),
            "{clock:?} did not expire at {duration:?}"
        );
    }
}
