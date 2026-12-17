//! Dormant hub report inbox.

use crate::node_commands::{ReportBody, ReportExit};
use serde::Serialize;
use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

/// Report admission and effect failures for the caller to map to its response.
#[derive(Debug, PartialEq, Eq)]
pub enum SubmitError<E> {
    Stale { hub_epoch: u64 },
    BacklogFull,
    Workspace(E),
    Sandbox(E),
}

/// The newest published snapshot and the exits accumulated since the last drain.
pub struct TakenReport {
    pub snapshot: ReportBody,
    pub exits: Vec<ReportExit>,
}

/// In-memory admission and delivery state for one hub process.
pub struct NodeReportInbox {
    hub_epoch: u64,
    state: Mutex<InboxState>,
}

#[derive(Default)]
struct InboxState {
    machines: HashMap<String, MachineReports>,
    ready: Vec<String>,
}

#[derive(Default)]
struct MachineReports {
    admitted_revision: u64,
    published_revision: u64,
    reserved_bytes: usize,
    held_bytes: usize,
    snapshot: Option<(ReportBody, usize)>,
    exits: Vec<(ReportExit, usize)>,
    exit_slots: HashMap<(String, String), usize>,
}

impl Default for NodeReportInbox {
    fn default() -> Self {
        Self {
            // Use 63 random bits so the epoch fits signed wire readers.
            hub_epoch: rand::random::<u64>() >> 1,
            state: Mutex::default(),
        }
    }
}

impl NodeReportInbox {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn hub_epoch(&self) -> u64 {
        self.hub_epoch
    }

    /// Submit a validated, redacted report using the verified machine identity and
    /// its configured pending-byte budget. Effects run outside the inbox lock.
    pub async fn submit<E>(
        &self,
        machine: &str,
        report: ReportBody,
        budget: usize,
        workspaces: impl AsyncFnOnce(&str, &ReportBody) -> Result<(), E>,
        sandbox: impl AsyncFnOnce(&str, &ReportBody) -> Result<(), E>,
    ) -> Result<(), SubmitError<E>> {
        let stale = || SubmitError::Stale {
            hub_epoch: self.hub_epoch,
        };
        if report.hub_epoch != Some(self.hub_epoch) || report.revision == 0 {
            return Err(stale());
        }
        let size = serialized_size(&report);
        {
            let mut state = self.lock();
            let pending = state.machines.get(machine);
            let used = if let Some(pending) = pending {
                if report.revision <= pending.admitted_revision {
                    return Err(stale());
                }
                pending.held_bytes + pending.reserved_bytes
            } else {
                0
            };
            if used.checked_add(size).is_none_or(|total| total > budget) {
                return Err(SubmitError::BacklogFull);
            }
            let pending = state.machines.entry(machine.to_owned()).or_default();
            pending.admitted_revision = report.revision;
            pending.reserved_bytes += size;
        }
        let reservation = Reservation {
            inbox: self,
            machine,
            size,
        };
        workspaces(machine, &report)
            .await
            .map_err(SubmitError::Workspace)?;
        sandbox(machine, &report)
            .await
            .map_err(SubmitError::Sandbox)?;
        reservation.publish(report);
        Ok(())
    }

    /// Drain machines in snapshot publication order, retaining their revision gates.
    pub fn take(&self) -> Vec<(String, TakenReport)> {
        let mut state = self.lock();
        std::mem::take(&mut state.ready)
            .into_iter()
            .map(|machine| {
                let pending = state
                    .machines
                    .get_mut(&machine)
                    .expect("ready machine exists");
                let (snapshot, _) = pending.snapshot.take().expect("ready snapshot exists");
                let exits = std::mem::take(&mut pending.exits)
                    .into_iter()
                    .map(|(exit, _)| exit)
                    .collect();
                pending.exit_slots = HashMap::new();
                pending.held_bytes = 0;
                (machine, TakenReport { snapshot, exits })
            })
            .collect()
    }

    fn lock(&self) -> MutexGuard<'_, InboxState> {
        self.state.lock().expect("node report inbox lock poisoned")
    }
}

struct Reservation<'a> {
    inbox: &'a NodeReportInbox,
    machine: &'a str,
    size: usize,
}

impl Reservation<'_> {
    fn publish(mut self, mut report: ReportBody) {
        let exits: Vec<_> = std::mem::take(&mut report.exits)
            .into_iter()
            .map(|exit| {
                let key = (exit.run_id.clone(), exit.terminal_id.clone());
                let size = serialized_size(&exit);
                (key, exit, size)
            })
            .collect();
        let snapshot_size = serialized_size(&report);
        let mut state = self.inbox.lock();
        let pending = state
            .machines
            .get_mut(self.machine)
            .expect("reserved machine exists");
        pending.reserved_bytes -= std::mem::take(&mut self.size);
        // Exits merge in publish order even when the snapshot revision is older.
        for (key, exit, size) in exits {
            let next_slot = pending.exits.len();
            let slot = *pending.exit_slots.entry(key).or_insert(next_slot);
            if slot == next_slot {
                pending.exits.push((exit, size));
            } else {
                pending.held_bytes -= pending.exits[slot].1;
                pending.exits[slot] = (exit, size);
            }
            pending.held_bytes += size;
        }
        if report.revision > pending.published_revision {
            pending.published_revision = report.revision;
            pending.held_bytes += snapshot_size;
            if let Some((_, old_size)) = pending.snapshot.replace((report, snapshot_size)) {
                pending.held_bytes -= old_size;
            } else {
                state.ready.push(self.machine.to_owned());
            }
        }
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        // Failure and cancellation return capacity while retaining admission high-water.
        if self.size != 0 {
            self.inbox
                .lock()
                .machines
                .get_mut(self.machine)
                .expect("reserved machine exists")
                .reserved_bytes -= self.size;
        }
    }
}

fn serialized_size(value: &impl Serialize) -> usize {
    serde_json::to_vec(value)
        .expect("validated report wire data serializes")
        .len()
}
