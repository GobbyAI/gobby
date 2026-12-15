//! Request-side ownership of the envelope claim, held without a production seam.

use std::future::Future;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use gobby_core::hook_ledger::{EpochScope, Ledger};

use super::claim_detached;

/// Long enough for a spawned release to land; a claim still active after it was stranded.
const BOUND: Duration = Duration::from_secs(5);
const TICK: Duration = Duration::from_millis(10);
const MACHINE: &str = "7a1e2b3c-4d5e-4f60-8172-839405162738";

/// A request dropped after the claim task sent its claim, but before the request read it,
/// still has its claim released: the value in the channel owns the cleanup.
#[test]
fn claim_sent_but_never_received_is_released() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a current-thread runtime");
    runtime.block_on(async {
        let home = tempfile::tempdir().expect("a temporary home");
        let inbox = home.path().join("hooks/inbox");
        std::fs::create_dir_all(inbox.join("processed")).expect("the inbox");
        let ledger = Ledger::new(inbox);
        let id = "n-1767225600000-fixture-unread-claim";
        let scope = EpochScope::admit(Some(MACHINE), None, Ok(MACHINE)).expect("a local scope");

        // One poll spawns the claim task; the request then stops reading its receiver.
        let mut request = Box::pin(claim_detached(&ledger, id, scope));
        let mut context = Context::from_waker(Waker::noop());
        assert!(
            matches!(request.as_mut().poll(&mut context), Poll::Pending),
            "the claim answered before its task ran"
        );

        // No task alive means the claim task finished: its send reached a live receiver.
        let metrics = tokio::runtime::Handle::current().metrics();
        let deadline = tokio::time::Instant::now() + BOUND;
        while metrics.num_alive_tasks() > 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the claim task never finished"
            );
            tokio::time::sleep(TICK).await;
        }
        assert!(
            ledger.is_active(id, None).await.expect("the marker read"),
            "the claim task sent an active claim"
        );

        drop(request);
        let deadline = tokio::time::Instant::now() + BOUND;
        while ledger.is_active(id, None).await.expect("the marker read") {
            assert!(
                tokio::time::Instant::now() < deadline,
                "a claim sent to a dropped request stayed active"
            );
            tokio::time::sleep(TICK).await;
        }
    });
}
