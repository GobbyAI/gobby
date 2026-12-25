//! The lease a native step was built under, checked again at every run (#27285).
//!
//! A step outlives the check its constructor makes: the serve pool can be revoked, or bound to
//! the next lease, while the step is still scheduled.

use std::future::Future;
use std::sync::Arc;

use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::write_fence::{StaleAuthority, WriteFence};

use super::NativeOutcome;

/// The serve pool and the fence of the one lease a step may write under.
#[derive(Clone)]
pub(crate) struct RunLease {
    pool: Arc<Pool>,
    fence: WriteFence,
}

impl RunLease {
    /// None when `pool` is not armed with `fence`.
    pub(crate) fn new(pool: Arc<Pool>, fence: &WriteFence) -> Option<Self> {
        let lease = Self {
            pool,
            fence: fence.clone(),
        };
        lease.capture().is_ok().then_some(lease)
    }

    pub(crate) fn pool(&self) -> &Pool {
        &self.pool
    }

    /// A fresh capture of the pool, or an error once the pool no longer holds this lease's fence.
    pub(crate) fn capture(&self) -> Result<FenceCapture, StaleAuthority> {
        self.pool
            .capture_fence_for(&self.fence)
            .ok_or_else(StaleAuthority::revoked)
    }

    /// Runs one pass of a step under this lease. `work` never starts without the lease. A pass
    /// that had a transaction refused for it, or that ends without it, reports [`lost`] in the
    /// place of its own outcome: a pass that writes nothing after the loss has no refusal.
    pub(crate) async fn run(self, work: impl Future<Output = NativeOutcome>) -> NativeOutcome {
        let Ok(capture) = self.capture() else {
            return lost();
        };
        let outcome = capture.clone().scope(work).await;
        if capture.refused() || self.capture().is_err() {
            return lost();
        }
        outcome
    }
}

/// The outcome of a pass that lost its lease.
pub(crate) fn lost() -> NativeOutcome {
    NativeOutcome {
        ok: false,
        error: Some(StaleAuthority::revoked().to_string()),
        next_delay: None,
        count: None,
    }
}
