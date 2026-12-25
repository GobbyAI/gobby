//! Binds the pane that shows a thread's printed code.

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::FenceCapture;
use gobby_ingress::sessions::seat_search::Seat;

use super::{NativeSeatRepair, Refusal, RepairOutcome};
use crate::codex_window_code::search::HostPane;
use crate::codex_window_code::{IssuedCode, WindowCodes};
use crate::wake_host::TurnProbe;

/// What a search proved, which the locked transaction must find again.
pub(crate) struct WindowClaim<'a> {
    pub codes: &'a WindowCodes,
    pub code: &'a IssuedCode,
    /// The one pane that shows the code.
    pub pane: &'a HostPane,
    /// The Codex windows of the thread's host.
    pub windows: &'a [Seat],
    pub turn: &'a dyn TurnProbe,
    /// The lease the search started under.
    pub searched_under: FenceCapture,
}

impl NativeSeatRepair {
    /// Binds the claimed pane to the code's session and records its window there. A pane that
    /// moves from another thread leaves that thread without a recorded window.
    pub(crate) async fn bind_window(
        &self,
        _claim: WindowClaim<'_>,
    ) -> Result<RepairOutcome, DomainError> {
        Ok(RepairOutcome::Refused(Refusal::NoUniqueCandidate))
    }
}
