//! Dormant read-only resolution for Codex clear-successor seats.

use std::path::{Path, PathBuf};

use gobby_core::{hook_ledger::EpochScope, route_family::BoxFut};
use gobby_ingress::{
    pipeline::DispatchError,
    sessions::{
        coordinator::StartupRegistration,
        seat_search::{Seat, SeatOwners, SeatProcess},
    },
};
use gobby_workflows::event::SessionSource;
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ClearSeatWitness {
    Caller(Seat),
    Launch(Seat),
}

pub struct ClearSeatRequest<'a> {
    pub scope: EpochScope,
    pub machine_id: Uuid,
    pub source: SessionSource,
    pub thread_id: &'a str,
    pub rollout_path: Option<&'a Path>,
    pub cwd: Option<&'a Path>,
    pub witness: Option<ClearSeatWitness>,
    pub reported_predecessor: Option<Uuid>,
}

#[derive(Debug, PartialEq)]
pub enum ClearSeatOutcome {
    Pending,
    Headless { originator: String },
    Verified { predecessor: Uuid, seat: Seat },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PersistedClearSeat {
    pub id: Uuid,
    pub machine_id: Uuid,
    pub seat: Seat,
}

pub trait ClearSeatReads: Sync {
    fn rollout_origin<'a>(
        &'a self,
        path: &'a Path,
        thread_id: &'a str,
    ) -> BoxFut<'a, Option<String>>;

    fn predecessor<'a>(
        &'a self,
        machine_id: Uuid,
        thread_id: &'a str,
        seat: Seat,
    ) -> BoxFut<'a, Result<Option<PersistedClearSeat>, DispatchError>>;
}

pub async fn resolve_clear_seat(
    _hub_machine: Uuid,
    _request: ClearSeatRequest<'_>,
    _marks: &dyn StartupRegistration,
    _owners: &dyn SeatOwners,
    _reads: &dyn ClearSeatReads,
    _processes: &[SeatProcess<'_>],
) -> Result<ClearSeatOutcome, DispatchError> {
    Err(DispatchError::SeamUnavailable)
}

pub fn read_rollout_origin(_roots: &[PathBuf], _path: &Path, _thread_id: &str) -> Option<String> {
    None
}

#[cfg(test)]
#[path = "hook_clear_seat/tests.rs"]
mod tests;
