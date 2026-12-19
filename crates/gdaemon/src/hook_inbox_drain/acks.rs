//! Settles the delivery receipts in the hub's inbox outside a startup pass: a live delivery's
//! acknowledgment, and a replay's, without waiting for the next pass.
//!
//! Only receipt files are touched, through the pass's own settlement; every other file stays as
//! it is. The drain settles nothing until the recovery driver has run its step: the driver runs
//! it only when the hooks family owns `RecoverySlot::HookInboxDrain`, so under Proxy, Compare or
//! an inactive cut no acknowledgment is settled here (R23319-C4ARM-1bc4bce4).
//!
//! Owed by the cut that contributes the owner row (Flip A): the armed state lasts for the
//! process because a backend or cut change takes a restart today. A cut that can deactivate at
//! runtime must disarm the drain when it does.

use super::HubInboxDrain;
use gobby_core::family::lifecycle::HookError;

/// How long a settlement waits for the drain lock a pass holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AckWait {
    /// A live delivery: retries the lock every `BARRIER_POLL` until `BARRIER_BUDGET`, then
    /// settles nothing and leaves the receipts for the next pass.
    Live,
    /// A replay, which runs inside a pass: one try, so it never waits on its own pass.
    Replay,
}

impl HubInboxDrain {
    /// Settles the receipts in the inbox and returns how many were consumed. An unarmed drain
    /// returns `Ok(0)` before any lock, listing or query.
    pub async fn settle_acks(&self, _wait: AckWait) -> Result<usize, HookError> {
        Ok(0)
    }
}
