//! Native hook admission and request-side ownership of envelope claims.

use std::future::Future;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use gobby_core::hook_ledger::{EpochScope, Ledger};
use tokio::time::Instant;

use super::{SessionAdmission as Admission, Taken, claim_detached};
use crate::adapter_execution::{HTTP_HOOK_TIMING, HookTiming};

/// Long enough for a spawned release to land; a claim still active after it was stranded.
const BOUND: Duration = Duration::from_secs(5);
const MACHINE: &str = "7a1e2b3c-4d5e-4f60-8172-839405162738";

#[tokio::test(start_paused = true)]
async fn admission_cutoff_identifies_the_current_holder_and_its_age() {
    let admission = Arc::new(Admission::default());
    let start = Instant::now();
    let first = admission
        .acquire_for("same", BOUND, start + BOUND, "native_mcp_policy")
        .await
        .expect("initial holder");

    tokio::time::advance(Duration::from_millis(200)).await;
    let cutoff = Instant::now() + Duration::from_millis(150);
    let Err(report) = admission
        .acquire_for("same", BOUND, cutoff, "post_tool_use")
        .await
    else {
        panic!("the waiting operation must hit its admission cutoff");
    };

    drop(first);
    let now = Instant::now();
    let Err(idle_report) = admission
        .acquire_for("same", BOUND, now, "post_tool_use")
        .await
    else {
        panic!("the expired request must not acquire an idle slot");
    };
    assert_eq!(idle_report.holder_operation_and_age(), None);

    let successor = admission
        .acquire_for("same", BOUND, Instant::now() + BOUND, "owed_replay")
        .await
        .expect("successor holder");
    let cutoff = Instant::now() + Duration::from_millis(25);
    let Err(successor_report) = admission
        .acquire_for("same", BOUND, cutoff, "post_tool_use")
        .await
    else {
        panic!("the waiting operation must time out behind the successor");
    };
    assert_eq!(
        successor_report.holder_operation_and_age(),
        Some(("owed_replay", 25)),
    );
    assert_eq!(
        report.holder_operation_and_age(),
        Some(("native_mcp_policy", 350)),
    );
    drop(successor);
}

#[tokio::test]
async fn hook_worker_timing_is_scoped_to_the_delivery() {
    let admission_started_at = Instant::now().into_std();
    let owner_started_at = admission_started_at + Duration::from_millis(23);
    let timing = HookTiming {
        admission_started_at,
        same_session_wait_ms: 7,
        worker_entry_ms: 11,
    };
    HTTP_HOOK_TIMING
        .scope(timing, async {
            tokio::task::yield_now().await;
            assert_eq!(HookTiming::at(owner_started_at), Some((7, 11, 23)));
        })
        .await;
    assert_eq!(HookTiming::at(owner_started_at), None);
}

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
            tokio::task::yield_now().await;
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
            tokio::task::yield_now().await;
        }
    });
}

#[tokio::test(start_paused = true)]
async fn older_session_waiter_cannot_be_overtaken() {
    let admission = Arc::new(Admission::default());
    let deadline = Instant::now() + BOUND;
    let held = admission
        .acquire("same", BOUND, deadline)
        .await
        .expect("the initial slot");
    let mut context = Context::from_waker(Waker::noop());
    let mut older = Box::pin(admission.acquire("same", BOUND, deadline));
    assert!(older.as_mut().poll(&mut context).is_pending());

    let mut other = Box::pin(admission.acquire("other", BOUND, deadline));
    assert!(
        matches!(other.as_mut().poll(&mut context), Poll::Ready(Some(_))),
        "a different session must acquire while the first session is occupied"
    );

    drop(held);
    // Poll a new arrival before the notified waiter gets CPU time.
    let mut newer = Box::pin(admission.acquire("same", BOUND, deadline));
    assert!(
        newer.as_mut().poll(&mut context).is_pending(),
        "a new arrival took the slot ahead of the older waiter"
    );
    let Poll::Ready(Some(older_slot)) = older.as_mut().poll(&mut context) else {
        panic!("the released slot must go to the older waiter");
    };
    assert!(newer.as_mut().poll(&mut context).is_pending());
    drop(older_slot);
    assert!(matches!(
        newer.as_mut().poll(&mut context),
        Poll::Ready(Some(_))
    ));
}

/// Every spelling of one session UUID waits in that session's one queue, in arrival order; text
/// that is not a UUID keys its queue as written.
#[tokio::test(start_paused = true)]
async fn an_alias_spelling_waits_in_its_sessions_queue() {
    const CANONICAL: &str = "4a000000-0000-4000-8000-0000000000ab";
    const UPPER: &str = "4A000000-0000-4000-8000-0000000000AB";
    const SIMPLE: &str = "4a0000000000400080000000000000ab";
    let admission = Arc::new(Admission::default());
    let deadline = Instant::now() + BOUND;
    let held = admission
        .acquire(CANONICAL, BOUND, deadline)
        .await
        .expect("the initial slot");
    let mut context = Context::from_waker(Waker::noop());
    let mut upper = Box::pin(admission.acquire(UPPER, BOUND, deadline));
    let mut simple = Box::pin(admission.acquire(SIMPLE, BOUND, deadline));
    assert!(
        upper.as_mut().poll(&mut context).is_pending(),
        "an upper-case spelling waits behind the session's holder"
    );
    assert!(
        simple.as_mut().poll(&mut context).is_pending(),
        "an unhyphenated spelling waits behind the session's holder"
    );
    let mut other = Box::pin(admission.acquire("other", BOUND, deadline));
    assert!(
        matches!(other.as_mut().poll(&mut context), Poll::Ready(Some(_))),
        "another session acquires while the first is occupied"
    );
    let _text = admission
        .acquire("fixture-session", BOUND, deadline)
        .await
        .expect("a text session takes its slot");
    let mut shouted = Box::pin(admission.acquire("FIXTURE-SESSION", BOUND, deadline));
    assert!(
        matches!(shouted.as_mut().poll(&mut context), Poll::Ready(Some(_))),
        "text that is not a UUID keys its own queue as written"
    );

    drop(held);
    let Poll::Ready(Some(upper_slot)) = upper.as_mut().poll(&mut context) else {
        panic!("the released slot goes to the older alias waiter");
    };
    assert!(simple.as_mut().poll(&mut context).is_pending());
    drop(upper_slot);
    assert!(
        matches!(simple.as_mut().poll(&mut context), Poll::Ready(Some(_))),
        "an alias's release frees the session's one slot"
    );
}

#[tokio::test(start_paused = true)]
async fn cancelled_session_waiter_passes_its_place_to_the_next_waiter() {
    let admission = Arc::new(Admission::default());
    let deadline = Instant::now() + BOUND;
    let held = admission
        .acquire("same", BOUND, deadline)
        .await
        .expect("the initial slot");
    let mut context = Context::from_waker(Waker::noop());
    let mut head = Box::pin(admission.acquire("same", BOUND, deadline));
    let mut next = Box::pin(admission.acquire("same", BOUND, deadline));
    assert!(head.as_mut().poll(&mut context).is_pending());
    assert!(next.as_mut().poll(&mut context).is_pending());

    drop(held);
    // Cancel the head after release but before it can accept the slot.
    drop(head);
    let mut newcomer = Box::pin(admission.acquire("same", BOUND, deadline));
    assert!(
        newcomer.as_mut().poll(&mut context).is_pending(),
        "cancelling the head must pass its place to the next waiter"
    );
    let Poll::Ready(Some(next_slot)) = next.as_mut().poll(&mut context) else {
        panic!("the next waiter must get the cancelled head's place");
    };
    drop(next_slot);
    assert!(matches!(
        newcomer.as_mut().poll(&mut context),
        Poll::Ready(Some(_))
    ));
}

#[tokio::test(start_paused = true)]
async fn timed_out_session_waiter_leaves_no_reservation() {
    let admission = Arc::new(Admission::default());
    let start = Instant::now();
    let deadline = start + BOUND;
    let held = admission
        .acquire("same", BOUND, deadline)
        .await
        .expect("the initial slot");
    let short_wait = Duration::from_secs(1);
    let mut timed = Box::pin(admission.acquire("same", BOUND, start + short_wait));
    let mut next = Box::pin(admission.acquire("same", BOUND, deadline));
    let mut context = Context::from_waker(Waker::noop());
    assert!(timed.as_mut().poll(&mut context).is_pending());
    assert!(next.as_mut().poll(&mut context).is_pending());
    tokio::time::advance(short_wait).await;
    assert!(
        timed.await.is_none(),
        "the head waiter must time out while the slot is held"
    );

    assert!(next.as_mut().poll(&mut context).is_pending());
    drop(held);
    assert!(
        matches!(next.as_mut().poll(&mut context), Poll::Ready(Some(_))),
        "the timed-out waiter must leave its place available"
    );
}

/// C1 (FAIL at RED 5070a: the stub releases the claim). A claimant-mismatch refusal whose
/// record could not be written leaves the marker processing under its owner's token: the
/// request releases nothing, now or when it drops.
#[test]
fn an_unwritten_refusal_record_keeps_the_claim_processing() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a current-thread runtime");
    runtime.block_on(async {
        let home = tempfile::tempdir().expect("a temporary home");
        let inbox = home.path().join("hooks/inbox");
        std::fs::create_dir_all(inbox.join("processed")).expect("the inbox");
        let ledger = Ledger::new(inbox);
        let id = "n-1767225600000-fixture-unwritten-refusal";
        let scope = EpochScope::admit(Some(MACHINE), None, Ok(MACHINE)).expect("a local scope");
        let Ok(Taken::Owned(mut pending)) = claim_detached(&ledger, id, scope).await else {
            panic!("the request owns a fresh claim");
        };
        let token = pending.lease.as_ref().expect("the claim").token.clone();

        pending
            .refused_with(Err(std::io::Error::other("the record write failed")))
            .await;
        drop(pending);

        // A release spawned by the drop would be a live task until it lands.
        let metrics = tokio::runtime::Handle::current().metrics();
        let deadline = Instant::now() + BOUND;
        while metrics.num_alive_tasks() > 0 {
            assert!(Instant::now() < deadline, "a spawned task never finished");
            tokio::task::yield_now().await;
        }
        let marker = ledger
            .marker(id)
            .await
            .expect("the marker read")
            .expect("the claim is still recorded");
        assert_eq!(marker["status"], "processing", "{marker}");
        assert_eq!(marker["owner_token"], token.as_str(), "{marker}");
    });
}
