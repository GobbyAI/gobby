//! Dormant selection of a Codex seat from trusted local process observations.

use std::path::Path;

use gobby_core::{
    hook_ledger::EpochScope, process_identity::table::ProcessFacts, route_family::BoxFut,
};
use gobby_workflows::event::SessionSource;
use uuid::{Uuid, Variant};

use crate::pipeline::DispatchError;

use super::coordinator::{StartupKey, StartupRegistration};

const FRESH_SEAT_WINDOW_SECONDS: f64 = 60.0;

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

impl SeatProcess<'_> {
    fn identity(&self) -> Seat {
        Seat {
            pid: self.pid,
            create_time: self.facts.birth.created_at,
        }
    }

    fn has_argument(&self, expected: &str) -> bool {
        self.facts.argv.iter().any(|argument| argument == expected)
    }

    fn is_codex(&self) -> bool {
        self.pid != 0
            && self.facts.birth.name == "codex"
            && self.facts.birth.created_at.is_finite()
            && !self.has_argument("app-server")
    }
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
    marks: &dyn StartupRegistration,
    owners: &dyn SeatOwners,
    request: SeatSearch<'_>,
    processes: &[SeatProcess<'_>],
) -> Result<Option<Seat>, DispatchError> {
    if request.scope != EpochScope::Local || request.hub_machine.is_empty() {
        return Err(DispatchError::CallerScopeRefused);
    }
    if request.source != SessionSource::Codex || request.thread_id.is_empty() {
        return Ok(None);
    }
    let stored = request.stored?;
    let mut codex = processes.iter().filter(|process| process.is_codex());
    // A TUI naming the thread is older than the helpers it forks.
    if let Some(resumed) = codex
        .clone()
        .filter(|process| process.has_argument(request.thread_id))
        .min_by(|left, right| {
            left.facts
                .birth
                .created_at
                .total_cmp(&right.facts.birth.created_at)
        })
    {
        return Ok(Some(resumed.identity()));
    }
    match stored {
        StoredSeat::Recorded(recorded) => {
            return Ok(codex
                .find(|process| {
                    process.pid == recorded.pid
                        && (process.facts.birth.created_at - recorded.create_time).abs() < 1.0
                })
                .map(SeatProcess::identity));
        }
        StoredSeat::RefusedClear => return Ok(None),
        StoredSeat::PendingClear if !request.verified_clear => return Ok(None),
        StoredSeat::PendingClear | StoredSeat::Absent => {}
    }
    let Some(minted_at) = thread_minted_at(request.thread_id) else {
        return Ok(None);
    };
    let candidates = codex.filter(|process| {
        !process.codex_parent
            && process.facts.birth.created_at <= minted_at
            && request
                .cwd
                .is_none_or(|cwd| cwd == process.facts.cwd.as_path())
    });
    if request.verified_clear {
        if request.cwd.is_none() {
            return Ok(None);
        }
        let mut seats = candidates.map(SeatProcess::identity);
        let Some(seat) = seats.next() else {
            return Ok(None);
        };
        if seats.next().is_some() {
            return Ok(None);
        }
        return Ok(
            (owner(owners, request.hub_machine, seat).await? == SeatOwner::Recorded)
                .then_some(seat),
        );
    }
    let key = StartupKey {
        machine_id: request.hub_machine,
        source: request.source,
        external_id: request.thread_id,
    };
    if marks.read_mark(key).await?.is_none() {
        return Ok(None);
    }
    let fresh_candidates = candidates
        .filter(|process| !process.managed_run && !process.has_argument("resume"))
        .map(SeatProcess::identity);
    let freshest = fresh_candidates
        .clone()
        .filter(|seat| minted_at - seat.create_time <= FRESH_SEAT_WINDOW_SECONDS)
        .max_by(|left, right| left.create_time.total_cmp(&right.create_time));
    if let Some(seat) = freshest {
        // A fresh birth alone cannot overrule an existing or possible owner.
        return Ok(
            (owner(owners, request.hub_machine, seat).await? == SeatOwner::None).then_some(seat),
        );
    }
    if request.cwd.is_none() {
        return Ok(None);
    }
    let mut unowned = None;
    for seat in fresh_candidates {
        match owner(owners, request.hub_machine, seat).await? {
            SeatOwner::Recorded => {}
            SeatOwner::None if unowned.is_none() => unowned = Some(seat),
            SeatOwner::None | SeatOwner::Possible => return Ok(None),
        }
    }
    Ok(unowned)
}

fn thread_minted_at(thread_id: &str) -> Option<f64> {
    let uuid = Uuid::parse_str(thread_id).ok()?;
    if uuid.get_variant() != Variant::RFC4122 || uuid.get_version_num() != 7 {
        return None;
    }
    Some((uuid.as_u128() >> 80) as f64 / 1000.0)
}

async fn owner(
    owners: &dyn SeatOwners,
    hub_machine: &str,
    seat: Seat,
) -> Result<SeatOwner, DispatchError> {
    owners
        .seat_owner(hub_machine, seat.pid, seat.create_time)
        .await
}

#[cfg(test)]
mod tests;
