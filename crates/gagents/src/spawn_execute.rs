//! Decide how a placed spawn launch settles, from Python's placed-spawn flow.
//!
//! Pure decisions: the caller reserves and binds the pane, runs the launch and
//! applies what these functions return.

use std::time::Duration;

/// Python's placement wait default.
pub const PLACEMENT_WAIT: Duration = Duration::from_secs(30);

/// The placement wait bound: the spawn's own timeout, capped at the default.
/// `spawn_timeout` is `None` when the spawn has no timeout.
pub fn placement_wait(_spawn_timeout: Option<Duration>) -> Duration {
    Duration::ZERO
}

/// How the launch attempt ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchOutcome {
    Launched,
    /// The worker replied that the launch failed.
    Failed,
    /// The request could not have reached the worker.
    NotDispatched,
    /// The worker may have launched; its settlement decides.
    InDoubt,
}

/// A placed launch's end state.
pub struct PlacedLaunch<'a> {
    pub outcome: LaunchOutcome,
    /// The terminal the launch asked the pane to bind, if it got that far.
    pub bound_terminal: Option<&'a str>,
    /// The placement refusal code the bind raised, if any.
    pub bind_error: Option<&'a str>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PaneSettlement<'a> {
    /// Keep the pane bound to the launched terminal.
    Settle,
    /// Release the reservation, naming the terminal to unbind, if any.
    Release { terminal: Option<&'a str> },
    /// Leave the reservation held until the launch is proven absent.
    Hold,
}

#[derive(Debug, PartialEq, Eq)]
pub struct LaunchSettlement<'a> {
    pub pane: PaneSettlement<'a>,
    /// Undo this attempt's own pending row and placement.
    pub compensate_attempt: bool,
    /// The bind's placement refusal, reported with a failed launch.
    pub placement_error: Option<&'a str>,
}

/// Settle the pane and the attempt after a placed launch.
pub fn settle_placed_launch<'a>(_launch: &PlacedLaunch<'a>) -> LaunchSettlement<'a> {
    LaunchSettlement {
        pane: PaneSettlement::Hold,
        compensate_attempt: true,
        placement_error: Some("unsettled"),
    }
}
