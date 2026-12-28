//! The session ends a stop that ends the process waits for.
//!
//! An end writes its session's status first, and a later replay finds the session already ended.
//! So an end past that write finishes before the write fence is revoked, and one that starts
//! after the close writes nothing and is replayed by the next lifetime.

use tokio::time::{Instant, sleep_until};

use super::StopControl;
use crate::lifecycle::stop::budget;

#[derive(Clone, Copy, Default)]
pub(super) struct Ends {
    held: usize,
    /// No end starts from here on.
    pub(super) closed: bool,
    /// The bound ran out: an end still held is dropped where it is.
    cut: bool,
}

/// One running session end. A stop that ends the process waits until it is dropped.
pub(crate) struct EndHold(StopControl);

impl Drop for EndHold {
    fn drop(&mut self) {
        self.0.0.ends.send_modify(|ends| ends.held -= 1);
    }
}

impl StopControl {
    /// Admits a session end, or None once a stop that ends the process has closed them.
    pub(crate) fn hold_end(&self) -> Option<EndHold> {
        let admitted = self.0.ends.send_if_modified(|ends| {
            if !ends.closed {
                ends.held += 1;
            }
            !ends.closed
        });
        admitted.then(|| EndHold(self.clone()))
    }

    /// Returns once the stop's bound has run out with an end still held.
    pub(crate) async fn ends_cut(&self) {
        let mut ends = self.0.ends.subscribe();
        if ends.wait_for(|ends| ends.cut).await.is_err() {
            std::future::pending().await
        }
    }

    /// Closes the session ends and waits for the held ones, until the committed stop's
    /// [`Self::socket_cut`]. Without a committed stop the process-exit owner supplies the cut
    /// from its shared teardown deadline. A stop committed meanwhile can only bring it forward.
    /// An end still held at the bound is cut.
    pub(crate) async fn settle_ends(&self, uncommitted_cut: Option<Instant>) {
        self.0.ends.send_modify(|ends| ends.closed = true);
        let mut ends = self.0.ends.subscribe();
        let mut committed = self.exit_intent();
        let mut bound = match (uncommitted_cut, self.socket_cut()) {
            (Some(fallback), Some(committed)) => fallback.min(committed),
            (Some(cut), None) | (None, Some(cut)) => cut,
            (None, None) => Instant::now() + (budget::TEARDOWN - budget::T4_SERVICES),
        };
        loop {
            tokio::select! { biased;
                _ = ends.wait_for(|ends| ends.held == 0) => return,
                () = sleep_until(bound) => break,
                Ok(()) = committed.changed() => {
                    bound = self.socket_cut().map_or(bound, |cut| cut.min(bound));
                }
            }
        }
        let held = self.0.ends.borrow().held;
        tracing::warn!(target: "gobby.daemon", held, "session ends outlasted the stop");
        self.0.ends.send_modify(|ends| ends.cut = true);
    }
}
