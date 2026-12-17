//! Dormant selection of a Codex seat from trusted local process observations.

use std::path::Path;

use gobby_core::{
    hook_ledger::EpochScope, process_identity::table::ProcessFacts, route_family::BoxFut,
};
use gobby_workflows::event::SessionSource;

use crate::pipeline::DispatchError;

use super::coordinator::StartupRegistration;

/// Who the database says owns a seat TUI (codex_seat.py:155-190).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeatOwner {
    None,
    Recorded,
    Possible,
}

/// The hub's record of seat ownership, for the hub machine only.
pub trait SeatOwners: Send + Sync {
    fn seat_owner<'a>(
        &'a self,
        hub_machine: &'a str,
        pid: u32,
        create_time: f64,
    ) -> BoxFut<'a, Result<SeatOwner, DispatchError>>;
}

/// The PID and observed birth of a seat proposal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Seat {
    pub pid: u32,
    pub create_time: f64,
}

/// A process and its verified parent and managed-run facts, captured on the hub.
pub struct SeatProcess<'a> {
    pub pid: u32,
    pub facts: &'a ProcessFacts,
    pub codex_parent: bool,
    pub managed_run: bool,
}

/// The latest stored context for this thread.
#[derive(Clone, Copy, Debug)]
pub enum StoredSeat {
    Absent,
    Recorded(Seat),
    PendingClear,
    RefusedClear,
}

/// Session identity and working directory from the binding. Paths must be canonical.
pub struct SeatSearch<'a> {
    pub scope: EpochScope,
    pub hub_machine: &'a str,
    pub source: SessionSource,
    pub thread_id: &'a str,
    pub cwd: Option<&'a Path>,
    pub stored: Result<StoredSeat, DispatchError>,
    /// Whether the caller already verified a Codex TUI origin in the rollout.
    pub verified_clear: bool,
}

/// Propose an identity using only the supplied snapshot, persisted mark and ownership.
pub async fn search(
    _marks: &dyn StartupRegistration,
    _owners: &dyn SeatOwners,
    _request: SeatSearch<'_>,
    _processes: &[SeatProcess<'_>],
) -> Result<Option<Seat>, DispatchError> {
    Ok(None)
}

#[cfg(test)]
mod tests;
