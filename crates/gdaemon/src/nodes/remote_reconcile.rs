//! Dormant selection of actions from a consumed node report.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, TimeDelta, Utc};
use gobby_agents::effects::EffectFailure;

use crate::node_commands::{CancelPayload, ReplyResult, ReportAgent, ReportBody, ReportExit};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TerminalKey<'a> {
    pub run_id: &'a str,
    pub terminal_id: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalState<'a> {
    Pending,
    Started { host_epoch: Option<&'a str> },
}

#[derive(Debug, Clone, Copy)]
pub struct ReconcilableTerminal<'a> {
    pub key: TerminalKey<'a>,
    pub state: TerminalState<'a>,
    pub recovery_protected: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReconcileDecision<'a> {
    RecordSpawnIdentity {
        agent: &'a ReportAgent,
        host_epoch: u64,
    },
    SettleAbsent(TerminalKey<'a>),
}

type AbsentTerminals = HashSet<(String, String)>;

#[derive(Default)]
pub struct RemoteReconcile {
    absent_by_machine: HashMap<String, AbsentTerminals>,
}

impl RemoteReconcile {
    /// Call once per taken snapshot, with the authenticated remote machine ID
    /// and that machine's reconcilable rows after explicit exits are settled.
    /// Decisions request effects; callers must recheck the effect guards.
    pub fn consume<'a>(
        &mut self,
        machine_id: &str,
        report: &'a ReportBody,
        terminals: &[ReconcilableTerminal<'a>],
    ) -> Vec<ReconcileDecision<'a>> {
        let unprotected = terminals
            .iter()
            .filter(|terminal| !terminal.recovery_protected);
        let by_key: HashMap<_, _> = unprotected
            .clone()
            .map(|row| (row.key, row.state))
            .collect();
        let accepted: HashSet<_> = report.accepted.iter().map(String::as_str).collect();
        let host_epoch = report.host_epoch.to_string();
        let mut confirmed = HashSet::new();
        let mut decisions = Vec::new();

        for agent in &report.agents {
            let key = TerminalKey {
                run_id: &agent.run_id,
                terminal_id: &agent.terminal_id,
            };
            match by_key.get(&key) {
                Some(TerminalState::Pending) => {
                    decisions.push(ReconcileDecision::RecordSpawnIdentity {
                        agent,
                        host_epoch: report.host_epoch,
                    });
                    confirmed.insert(key);
                }
                Some(TerminalState::Started {
                    host_epoch: stored_epoch,
                }) if *stored_epoch == Some(host_epoch.as_str()) => {
                    confirmed.insert(key);
                }
                _ => {}
            }
        }

        let absent_before = self.absent_by_machine.get(machine_id);
        let mut absent_now = AbsentTerminals::new();
        for row in unprotected {
            let key = row.key;
            if confirmed.contains(&key) || accepted.contains(key.run_id) {
                continue;
            }
            let identity = (key.run_id.to_owned(), key.terminal_id.to_owned());
            if absent_before.is_some_and(|previous| previous.contains(&identity)) {
                decisions.push(ReconcileDecision::SettleAbsent(key));
            }
            absent_now.insert(identity);
        }
        if absent_now.is_empty() {
            self.absent_by_machine.remove(machine_id);
        } else {
            self.absent_by_machine
                .insert(machine_id.to_owned(), absent_now);
        }
        decisions
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitTerminalState {
    Pending,
    Started,
    Exited,
}

#[derive(Debug, Clone, Copy)]
pub struct ExitTerminal<'a> {
    pub machine_id: &'a str,
    pub terminal_id: &'a str,
    pub run_id: Option<&'a str>,
    pub state: ExitTerminalState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitRunState {
    Missing,
    Active,
    Terminal,
    RecoveryProtected,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ExitTransition {
    FailPending,
    MarkExited,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ExitSettlement {
    pub transition: ExitTransition,
    pub cleanup_run: bool,
}

/// Select the early settlement for an unlaunched exit from an authenticated node.
/// `run` describes the reported run; `Missing` requires a successful lookup.
/// Recheck the matched terminal and run guards before applying either effect.
pub fn select_unlaunched_exit(
    machine_id: &str,
    report: &ReportExit,
    terminal: Option<ExitTerminal<'_>>,
    run: ExitRunState,
) -> Option<ExitSettlement> {
    if report.launched {
        return None;
    }
    let terminal = terminal?;
    if terminal.machine_id != machine_id
        || terminal.terminal_id != report.terminal_id.as_str()
        || terminal.run_id != Some(report.run_id.as_str())
    {
        return None;
    }
    let transition = match terminal.state {
        ExitTerminalState::Pending => ExitTransition::FailPending,
        ExitTerminalState::Started => ExitTransition::MarkExited,
        ExitTerminalState::Exited => return None,
    };
    let cleanup_run = match run {
        ExitRunState::Missing | ExitRunState::Terminal => false,
        ExitRunState::Active => true,
        ExitRunState::RecoveryProtected => return None,
    };
    Some(ExitSettlement {
        transition,
        cleanup_run,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum AbsentSettlement {
    Wait,
    Fence(CancelPayload),
    MarkExited,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeadRunState {
    Missing,
    Active,
    Terminal,
}

pub fn select_absent_settlement(
    _key: TerminalKey<'_>,
    _state: TerminalState<'_>,
    _attempt_started_at: DateTime<Utc>,
    _now: DateTime<Utc>,
    _in_doubt: TimeDelta,
) -> AbsentSettlement {
    AbsentSettlement::Wait
}

pub fn fence_proves_stop(_reply: Result<&ReplyResult, &EffectFailure>) -> bool {
    false
}

pub fn select_dead_cleanup(_run: DeadRunState, _dead_reason: Option<&str>) -> Option<&str> {
    None
}
