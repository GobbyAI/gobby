//! Latest accepted pane snapshots, scoped to the machine that reported them.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

use gobby_core::degradation::redact_terminal_output;

use crate::node_commands::{ComposerState, PaneComposer, ReportAgent, ReportPane};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportedPane {
    pub machine_id: String,
    pub run_id: String,
    pub pane: Option<ReportPane>,
    pub stopped: bool,
}

#[derive(Default)]
pub struct ReportedPaneStore {
    machines: Mutex<HashMap<String, MachineState>>,
}

#[derive(Default)]
struct MachineState {
    first_seen: usize,
    revision: u64,
    panes: HashMap<String, ReportedPane>,
}

impl ReportedPaneStore {
    /// Replace a machine's snapshot with a newer, already admitted and sanitized report.
    /// Return the previous report's panes, or `None` when the revision is stale.
    pub fn apply_report(
        &self,
        machine_id: &str,
        revision: u64,
        agents: &[ReportAgent],
    ) -> Option<HashMap<String, ReportedPane>> {
        let mut machines = self.machines();
        let current = machines.get(machine_id);
        if current.is_some_and(|state| revision <= state.revision) {
            return None;
        }
        let first_seen = current.map_or(machines.len(), |state| state.first_seen);
        let previous = current.filter(|state| state.revision > 0);
        let panes = agents
            .iter()
            .map(|agent| {
                let stopped = previous
                    .and_then(|state| state.panes.get(&agent.terminal_id))
                    .is_some_and(|pane| pane.stopped && pane.run_id == agent.run_id);
                (
                    agent.terminal_id.clone(),
                    ReportedPane {
                        machine_id: machine_id.to_owned(),
                        run_id: agent.run_id.clone(),
                        pane: agent.pane.clone(),
                        stopped,
                    },
                )
            })
            .collect();

        let replaced = machines.insert(
            machine_id.to_owned(),
            MachineState {
                first_seen,
                revision,
                panes,
            },
        );
        Some(
            replaced
                .filter(|state| state.revision > 0)
                .map(|state| state.panes)
                .unwrap_or_default(),
        )
    }

    pub fn mark_stopped(&self, terminal_id: &str, machine_id: &str) {
        if let Some(entry) = self
            .machines()
            .get_mut(machine_id)
            .and_then(|state| state.panes.get_mut(terminal_id))
        {
            entry.stopped = true;
        }
    }

    /// Keep a hub-captured tail. The next accepted report replaces any synthetic entries.
    pub fn record_tail(&self, terminal_id: &str, machine_id: &str, run_id: &str, tail: String) {
        let tail = redact_terminal_output(&tail);
        let mut machines = self.machines();
        let first_seen = machines.len();
        let state = machines
            .entry(machine_id.to_owned())
            .or_insert_with(|| MachineState {
                first_seen,
                ..MachineState::default()
            });
        let prior = state
            .panes
            .get_mut(terminal_id)
            .filter(|entry| entry.run_id == run_id);
        if let Some(entry) = prior {
            if let Some(pane) = &mut entry.pane {
                pane.tail = tail;
            } else {
                entry.pane = Some(tail_pane(tail));
            }
        } else {
            state.panes.insert(
                terminal_id.to_owned(),
                ReportedPane {
                    machine_id: machine_id.to_owned(),
                    run_id: run_id.to_owned(),
                    pane: Some(tail_pane(tail)),
                    stopped: false,
                },
            );
        }
    }

    pub fn get(&self, terminal_id: &str, machine_id: &str) -> Option<ReportedPane> {
        self.machines()
            .get(machine_id)?
            .panes
            .get(terminal_id)
            .cloned()
    }

    /// Machines with accepted reports, in order of first observation.
    pub fn machine_ids(&self) -> Vec<String> {
        let mut accepted: Vec<_> = self
            .machines()
            .iter()
            .filter(|(_, state)| state.revision > 0)
            .map(|(machine, state)| (state.first_seen, machine.clone()))
            .collect();
        accepted.sort_unstable_by_key(|(first_seen, _)| *first_seen);
        accepted.into_iter().map(|(_, machine)| machine).collect()
    }

    fn machines(&self) -> MutexGuard<'_, HashMap<String, MachineState>> {
        self.machines.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn tail_pane(tail: String) -> ReportPane {
    ReportPane {
        attention: None,
        injections: 0,
        composer: PaneComposer {
            state: ComposerState::Unknown,
            line: None,
        },
        idle: None,
        tail,
    }
}
