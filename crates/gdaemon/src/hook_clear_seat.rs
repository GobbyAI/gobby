//! Dormant read-only resolution for Codex clear-successor seats.

#[cfg(unix)]
use std::path::Component;
use std::{
    fs::File,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    sync::Arc,
};

use gobby_core::{hook_ledger::EpochScope, postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::{
    pipeline::DispatchError,
    sessions::{
        cli_claim::create_time_matches,
        coordinator::StartupRegistration,
        seat_search::{Seat, SeatOwners, SeatProcess, SeatSearch, StoredSeat, search},
    },
};
use gobby_workflows::event::SessionSource;
#[cfg(unix)]
use rustix::fs::{FileType, Mode, OFlags, fstat, open, openat};
use serde_json::Value;
use uuid::Uuid;

use crate::hook_seat_owners::HubSeatOwners;

const MAX_HEADER_BYTES: usize = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ClearSeatWitness {
    Caller(Seat),
    Launch(Seat),
    /// A TUI on a shared host. The process tree does not name it, so every other row that
    /// records it must be history.
    SharedHost(Seat),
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

    /// The predecessor of a clear on a shared host: `None` as well when any other row that
    /// may record this seat could still hold it.
    fn sole_predecessor<'a>(
        &'a self,
        _machine_id: Uuid,
        _thread_id: &'a str,
        _seat: Seat,
    ) -> BoxFut<'a, Result<Option<PersistedClearSeat>, DispatchError>> {
        Box::pin(async { Ok(None) })
    }
}

pub async fn resolve_clear_seat(
    hub_machine: Uuid,
    request: ClearSeatRequest<'_>,
    marks: &dyn StartupRegistration,
    owners: &dyn SeatOwners,
    reads: &dyn ClearSeatReads,
    processes: &[SeatProcess<'_>],
) -> Result<ClearSeatOutcome, DispatchError> {
    if request.scope != EpochScope::Local
        || hub_machine.is_nil()
        || request.machine_id != hub_machine
        || request.source != SessionSource::Codex
    {
        return Err(DispatchError::CallerScopeRefused);
    }
    let (Some(kind), Some(path)) = (request.witness, request.rollout_path) else {
        return Ok(ClearSeatOutcome::Pending);
    };
    let (ClearSeatWitness::Caller(witness)
    | ClearSeatWitness::Launch(witness)
    | ClearSeatWitness::SharedHost(witness)) = kind;
    if witness.pid == 0 || !witness.create_time.is_finite() || request.thread_id.is_empty() {
        return Ok(ClearSeatOutcome::Pending);
    }
    let Some(originator) = reads.rollout_origin(path, request.thread_id).await else {
        return Ok(ClearSeatOutcome::Pending);
    };
    if originator.is_empty() {
        return Ok(ClearSeatOutcome::Pending);
    }
    if originator != "codex-tui" {
        return Ok(ClearSeatOutcome::Headless { originator });
    }
    let Some(cwd) = request.cwd else {
        return Ok(ClearSeatOutcome::Pending);
    };
    if !processes.iter().any(|process| {
        process.pid == witness.pid
            && process.facts.birth.created_at == witness.create_time
            && process.facts.cwd == cwd
    }) {
        return Ok(ClearSeatOutcome::Pending);
    }

    let hub_key = hub_machine.to_string();
    let seat = search(
        marks,
        owners,
        SeatSearch {
            scope: request.scope,
            hub_machine: &hub_key,
            source: request.source,
            thread_id: request.thread_id,
            cwd: Some(cwd),
            stored: Ok(StoredSeat::PendingClear),
            verified_clear: true,
        },
        processes,
    )
    .await?;
    // Native search can prefer a process that names the thread in argv.
    if seat != Some(witness) {
        return Ok(ClearSeatOutcome::Pending);
    }
    let predecessor = match kind {
        ClearSeatWitness::SharedHost(_) => {
            reads.sole_predecessor(hub_machine, request.thread_id, witness)
        }
        ClearSeatWitness::Caller(_) | ClearSeatWitness::Launch(_) => {
            reads.predecessor(hub_machine, request.thread_id, witness)
        }
    };
    let Some(predecessor) = predecessor.await? else {
        return Ok(ClearSeatOutcome::Pending);
    };
    if predecessor.machine_id != hub_machine
        || predecessor.seat.pid != witness.pid
        || !create_time_matches(witness.create_time, predecessor.seat.create_time)
        || predecessor.id.is_nil()
        || request
            .reported_predecessor
            .is_some_and(|reported| reported != predecessor.id)
    {
        return Ok(ClearSeatOutcome::Pending);
    }
    Ok(ClearSeatOutcome::Verified {
        predecessor: predecessor.id,
        seat: witness,
    })
}

/// Reads trusted rollout roots and the local hub without changing session state.
pub struct HubClearSeat<'a> {
    pool: &'a Pool,
    hub_machine: Uuid,
    rollout_roots: Arc<[PathBuf]>,
}

impl<'a> HubClearSeat<'a> {
    pub fn new(pool: &'a Pool, hub_machine: Uuid, rollout_roots: Arc<[PathBuf]>) -> Self {
        Self {
            pool,
            hub_machine,
            rollout_roots,
        }
    }

    pub async fn resolve(
        &self,
        request: ClearSeatRequest<'_>,
        marks: &dyn StartupRegistration,
        processes: &[SeatProcess<'_>],
    ) -> Result<ClearSeatOutcome, DispatchError> {
        if cfg!(windows) {
            return Err(DispatchError::SeamUnavailable);
        }
        let owners = HubSeatOwners::new(self.pool, self.hub_machine);
        resolve_clear_seat(self.hub_machine, request, marks, &owners, self, processes).await
    }
}

impl ClearSeatReads for HubClearSeat<'_> {
    fn rollout_origin<'a>(
        &'a self,
        path: &'a Path,
        thread_id: &'a str,
    ) -> BoxFut<'a, Option<String>> {
        let roots = Arc::clone(&self.rollout_roots);
        let path = path.to_owned();
        let thread_id = thread_id.to_owned();
        Box::pin(async move {
            tokio::task::spawn_blocking(move || read_rollout_origin(&roots, &path, &thread_id))
                .await
                .ok()
                .flatten()
        })
    }

    fn predecessor<'a>(
        &'a self,
        machine_id: Uuid,
        thread_id: &'a str,
        seat: Seat,
    ) -> BoxFut<'a, Result<Option<PersistedClearSeat>, DispatchError>> {
        Box::pin(async move {
            if self.hub_machine.is_nil() || machine_id != self.hub_machine {
                return Err(DispatchError::CallerScopeRefused);
            }
            let pid = seat.pid.to_string();
            let client = self
                .pool
                .get()
                .await
                .map_err(|_| DispatchError::SeamUnavailable)?;
            let rows = client
                .query(
                    "SELECT id, terminal_context->>'parent_create_time' AS birth
                     FROM sessions
                     WHERE machine_id = $1 AND source = 'codex' AND session_type = 'terminal'
                       AND parent_session_id IS NULL
                       AND status IN ('active', 'paused', 'waiting', 'idle', 'awaiting_handoff', 'expired')
                       AND external_id <> $2 AND terminal_context->>'parent_pid' = $3
                     ORDER BY last_activity DESC, id DESC LIMIT 250",
                    &[&machine_id, &thread_id, &pid],
                )
                .await
                .map_err(|_| DispatchError::SeamUnavailable)?;
            for row in rows {
                let birth: Option<&str> = row
                    .try_get("birth")
                    .map_err(|_| DispatchError::SeamUnavailable)?;
                let Some(create_time) = birth
                    .and_then(|value| value.trim().parse().ok())
                    .filter(|recorded| create_time_matches(seat.create_time, *recorded))
                else {
                    continue;
                };
                let id = row
                    .try_get("id")
                    .map_err(|_| DispatchError::SeamUnavailable)?;
                return Ok(Some(PersistedClearSeat {
                    id,
                    machine_id,
                    seat: Seat {
                        pid: seat.pid,
                        create_time,
                    },
                }));
            }
            Ok(None)
        })
    }

    fn sole_predecessor<'a>(
        &'a self,
        machine_id: Uuid,
        thread_id: &'a str,
        seat: Seat,
    ) -> BoxFut<'a, Result<Option<PersistedClearSeat>, DispatchError>> {
        Box::pin(async move {
            if self.hub_machine.is_nil() || machine_id != self.hub_machine {
                return Err(DispatchError::CallerScopeRefused);
            }
            let pid = seat.pid.to_string();
            let client = self
                .pool
                .get()
                .await
                .map_err(|_| DispatchError::SeamUnavailable)?;
            // One snapshot and no limit, so no row that refuses the seat goes unseen.
            let rows = client
                .query(
                    "SELECT id, terminal_context->>'parent_create_time' AS birth,
                            COALESCE(session_type = 'terminal' AND parent_session_id IS NULL
                              AND external_id IS NOT NULL
                              AND status IN ('active', 'paused', 'waiting', 'idle',
                                             'awaiting_handoff', 'expired'), false) AS eligible,
                            COALESCE(status IN ('expired', 'deleted', 'closed', 'completed',
                                                'cancelled'), false) AS history
                     FROM sessions
                     WHERE machine_id = $1 AND source = 'codex'
                       AND external_id IS DISTINCT FROM $2
                       AND terminal_context->>'parent_pid' = $3
                     ORDER BY last_activity DESC, id DESC",
                    &[&machine_id, &thread_id, &pid],
                )
                .await
                .map_err(|_| DispatchError::SeamUnavailable)?;
            let mut predecessor = None;
            for row in rows {
                let read = |_| DispatchError::SeamUnavailable;
                let birth: Option<&str> = row.try_get("birth").map_err(read)?;
                let Some(create_time) = birth
                    .and_then(|value| value.trim().parse::<f64>().ok())
                    .filter(|recorded| recorded.is_finite())
                else {
                    return Ok(None);
                };
                if !create_time_matches(seat.create_time, create_time) {
                    continue;
                }
                if predecessor.is_none() && row.try_get("eligible").map_err(read)? {
                    predecessor = Some(PersistedClearSeat {
                        id: row.try_get("id").map_err(read)?,
                        machine_id,
                        seat: Seat {
                            pid: seat.pid,
                            create_time,
                        },
                    });
                } else if !row.try_get::<_, bool>("history").map_err(read)? {
                    return Ok(None);
                }
            }
            Ok(predecessor)
        })
    }
}

pub fn read_rollout_origin(roots: &[PathBuf], path: &Path, thread_id: &str) -> Option<String> {
    if !roots.iter().any(|root| {
        path.strip_prefix(root)
            .is_ok_and(|rest| !rest.as_os_str().is_empty())
    }) {
        return None;
    }
    let file = open_rollout(path)?;
    let mut header = Vec::new();
    BufReader::new(file)
        .take((MAX_HEADER_BYTES + 1) as u64)
        .read_until(b'\n', &mut header)
        .ok()?;
    if header.len() > MAX_HEADER_BYTES {
        return None;
    }
    let entry: Value = serde_json::from_slice(&header).ok()?;
    let payload = entry.get("payload")?;
    if entry.get("type")?.as_str()? != "session_meta" || payload.get("id")?.as_str()? != thread_id {
        return None;
    }
    let originator = payload.get("originator")?.as_str()?;
    (!originator.is_empty()).then(|| originator.to_owned())
}

#[cfg(unix)]
fn open_rollout(path: &Path) -> Option<File> {
    let mut components = path.components();
    if components.next()? != Component::RootDir {
        return None;
    }
    let Component::Normal(leaf) = components.next_back()? else {
        return None;
    };
    let flags =
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY;
    let directory_flags = flags | OFlags::DIRECTORY;
    let mut directory = open("/", directory_flags, Mode::empty()).ok()?;
    for component in components {
        let Component::Normal(name) = component else {
            return None;
        };
        directory = openat(&directory, name, directory_flags, Mode::empty()).ok()?;
    }
    let file = openat(&directory, leaf, flags, Mode::empty()).ok()?;
    let stat = fstat(&file).ok()?;
    (FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile && stat.st_nlink == 1)
        .then(|| File::from(file))
}

#[cfg(windows)]
fn open_rollout(_path: &Path) -> Option<File> {
    None
}

#[cfg(test)]
#[path = "hook_clear_seat/tests.rs"]
mod tests;
