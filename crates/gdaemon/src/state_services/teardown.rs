use std::{future::Future, time::Duration};

use tokio::{sync::watch, time::Instant};

use crate::lifecycle::stop::{
    budget::{StopBudget, by_end},
    control::StopControl,
};

/// One stage's wait. For a process exit without a committed stop, a later commit can only
/// shorten the original deadline. Existing stops and non-ending lifetime exits use fixed waits.
#[derive(Clone)]
pub(super) struct TeardownWait {
    end: Option<Instant>,
    committed: Option<watch::Receiver<Option<StopBudget>>>,
    reserve: Duration,
}

impl TeardownWait {
    pub(super) fn fixed(end: Option<Instant>) -> Self {
        Self {
            end,
            committed: None,
            reserve: Duration::ZERO,
        }
    }

    pub(super) fn ending(
        stop: &StopControl,
        committed_end: Option<Instant>,
        uncommitted_end: Option<Instant>,
        reserve: Duration,
    ) -> Self {
        match uncommitted_end {
            Some(end) => Self {
                end: Some(end - reserve),
                committed: Some(stop.exit_intent()),
                reserve,
            },
            None => Self::fixed(committed_end),
        }
    }

    /// The end known now; [`Self::run`] also sees one that a later commit brings forward.
    pub(super) fn end(&self) -> Option<Instant> {
        self.end
    }

    pub(super) fn capped(&self, cap: Instant) -> Self {
        Self {
            end: Some(self.end.map_or(cap, |end| end.min(cap))),
            ..self.clone()
        }
    }

    pub(super) async fn run<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        let Some(mut committed) = self.committed.clone() else {
            return by_end(self.end, work).await;
        };
        tokio::pin!(work);
        let mut end = self.end;
        loop {
            if let Some(budget) = *committed.borrow_and_update() {
                let cut = budget.teardown - self.reserve;
                end = Some(end.map_or(cut, |end| end.min(cut)));
            }
            tokio::select! {
                biased;
                Ok(()) = committed.changed() => {}
                result = by_end(end, &mut work) => return result,
            }
        }
    }
}
