//! Dormant selection of actions from a consumed node report.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, TimeDelta, Utc};
use gobby_agents::effects::EffectFailure;
use gobby_ingress::adapters::capabilities::provider_capabilities;
use gobby_terminals::repository::State as TerminalRowState;
use gobby_workflows::event::TurnDisposition;

use crate::node_commands::{
    CancelPayload, CancelSignal, ReplyResult, ReportAgent, ReportBody, ReportExit, StopExactStatus,
};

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

/// Select the settlement for a row that `consume` confirmed absent.
/// A pending row stays pending until its attempt is strictly older than `in_doubt`;
/// it then fails only after the fence's reply proves the spawn stopped.
pub fn select_absent_settlement(
    key: TerminalKey<'_>,
    state: TerminalState<'_>,
    attempt_started_at: DateTime<Utc>,
    now: DateTime<Utc>,
    in_doubt: TimeDelta,
) -> AbsentSettlement {
    match state {
        TerminalState::Started { .. } => AbsentSettlement::MarkExited,
        TerminalState::Pending => {
            let in_doubt = now
                .checked_sub_signed(in_doubt)
                .is_some_and(|cutoff| attempt_started_at < cutoff);
            if !in_doubt {
                return AbsentSettlement::Wait;
            }
            AbsentSettlement::Fence(CancelPayload {
                run_id: key.run_id.to_owned(),
                terminal_id: Some(key.terminal_id.to_owned()),
                signal: CancelSignal::Kill,
                close_terminal: Some(true),
            })
        }
    }
}

/// Whether a typed fence reply confirms the spawn stopped.
pub fn fence_proves_stop(reply: Result<&ReplyResult, &EffectFailure>) -> bool {
    fence_stop_epoch(reply).is_some()
}

pub(super) fn fence_stop_epoch<'a>(
    reply: Result<&'a ReplyResult, &EffectFailure>,
) -> Option<&'a str> {
    let Ok(ReplyResult::StopExact(proof)) = reply else {
        return None;
    };
    if proof.status != StopExactStatus::Stopped {
        return None;
    }
    proof
        .observed_host_epoch
        .as_deref()
        .filter(|epoch| !epoch.is_empty())
}

/// The cleanup reason for a settled row's run: only a present nonterminal run with
/// a dead reason from the shared remote idle owner, passed through unchanged.
pub fn select_dead_cleanup(run: DeadRunState, dead_reason: Option<&str>) -> Option<&str> {
    match run {
        DeadRunState::Active => dead_reason,
        DeadRunState::Missing | DeadRunState::Terminal => None,
    }
}

pub const SWEEP_CLEANUP_REASON: &str = "remote terminal exited before its run settled";

#[derive(Debug, Clone, Copy)]
pub struct SweepRun<'a> {
    pub run_id: &'a str,
    pub recovery_protected: bool,
    pub has_child_session: bool,
    pub terminals: &'a [TerminalRowState],
}

#[derive(Default)]
pub struct RemoteSweep {
    swept_by_machine: HashMap<String, HashSet<String>>,
}

impl RemoteSweep {
    /// One sweep pass over all of an authenticated machine's active runs.
    /// Returns the runs settled on this pass and the one before it; re-read each
    /// and clean it only through `select_dead_cleanup` with `SWEEP_CLEANUP_REASON`.
    pub fn pass<'a>(&mut self, machine_id: &str, runs: &[SweepRun<'a>]) -> Vec<&'a str> {
        let swept_before = self.swept_by_machine.remove(machine_id).unwrap_or_default();
        let mut swept_now = HashSet::new();
        let mut due = Vec::new();
        for run in runs {
            if run.recovery_protected || !run.has_child_session || !settled(run.terminals) {
                continue;
            }
            swept_now.insert(run.run_id.to_owned());
            if swept_before.contains(run.run_id) {
                due.push(run.run_id);
            }
        }
        if !swept_now.is_empty() {
            self.swept_by_machine
                .insert(machine_id.to_owned(), swept_now);
        }
        due
    }
}

/// At least one terminal, and every terminal exited.
fn settled(terminals: &[TerminalRowState]) -> bool {
    !terminals.is_empty()
        && terminals.iter().all(|state| match state {
            TerminalRowState::Exited => true,
            TerminalRowState::Pending | TerminalRowState::Live | TerminalRowState::Orphaned => {
                false
            }
        })
}

/// The bound child session's turn lifecycle, parsed as Python's
/// `TurnLifecycleState.from_payload` parses it: an unrecognized `turn_state` is
/// terminal, an unrecognized disposition is `None`, and no attention row is generation 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChildLifecycle {
    pub generation: u32,
    pub turn_terminal: bool,
    pub disposition: Option<TurnDisposition>,
}

/// A run whose terminal died, as the shared remote idle owner sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeadTerminalRun {
    pub interactive: bool,
    /// The provider ends turns through Stop and has no SessionEnd hook.
    pub exits_without_session_end: bool,
    /// `None` when the run has no child session, its session row is missing, or
    /// that row is bound to another run.
    pub bound_child: Option<ChildLifecycle>,
    /// An earlier pass completed this run and its completion had not settled.
    pub completion_unsettled: bool,
    pub pending_terminal_action: bool,
    pub on_this_machine: bool,
}

/// Python's `_exits_without_session_end` (`agent_health.py:45`) over a provider's hook
/// event types: it ends turns through Stop and has no SessionEnd hook.
pub fn exits_without_session_end<'a>(event_types: impl IntoIterator<Item = &'a str>) -> bool {
    let (mut stop, mut session_end) = (false, false);
    for event_type in event_types {
        stop |= event_type == "stop";
        session_end |= event_type == "session_end";
    }
    stop && !session_end
}

/// `exits_without_session_end` for a stored provider source. An unknown source is false,
/// as Python's capability lookup raising `ValueError` is.
pub fn provider_exits_without_session_end(source: &str) -> bool {
    provider_capabilities(source).is_some_and(|capabilities| {
        exits_without_session_end(capabilities.hook_events.iter().map(|hook| hook.event_type))
    })
}

/// Why a run's terminal died. The caller discards the unsettled-completion mark
/// on both `CompletionUnsettled` and `AwaitTerminationOwner`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeadTerminalReason {
    Died,
    EndedWithoutCompleting(TurnDisposition),
    CompletionUnsettled,
    AwaitTerminationOwner,
    /// Complete the run from its session; a node run attests the turns it began.
    CompleteRun {
        attested_turns: Option<u32>,
    },
}

impl DeadTerminalReason {
    /// The dead reason handed to `select_dead_cleanup`; `None` for a clean exit.
    pub fn dead_reason(&self) -> Option<String> {
        match self {
            Self::Died => Some("terminal session died unexpectedly".to_owned()),
            Self::EndedWithoutCompleting(disposition) => Some(format!(
                "agent exited after its last turn ended without completing ({})",
                disposition_token(*disposition)
            )),
            Self::CompletionUnsettled => Some(
                "agent exited after its last turn completed, but its completion did not settle"
                    .to_owned(),
            ),
            Self::AwaitTerminationOwner | Self::CompleteRun { .. } => None,
        }
    }
}

/// Python's `_dead_terminal_reason` (`agent_health.py:250`) as a pure decision.
pub fn select_dead_terminal_reason(run: &DeadTerminalRun) -> DeadTerminalReason {
    if run.interactive || !run.exits_without_session_end {
        return DeadTerminalReason::Died;
    }
    let Some(child) = run.bound_child else {
        return DeadTerminalReason::Died;
    };
    let Some(disposition) = child.disposition else {
        return DeadTerminalReason::Died;
    };
    if child.generation == 0 || !child.turn_terminal {
        return DeadTerminalReason::Died;
    }
    if disposition != TurnDisposition::Completed {
        return DeadTerminalReason::EndedWithoutCompleting(disposition);
    }
    if run.completion_unsettled {
        return if run.pending_terminal_action {
            DeadTerminalReason::AwaitTerminationOwner
        } else {
            DeadTerminalReason::CompletionUnsettled
        };
    }
    DeadTerminalReason::CompleteRun {
        attested_turns: (!run.on_this_machine).then_some(child.generation),
    }
}

/// The wire token Python stores for a disposition.
fn disposition_token(disposition: TurnDisposition) -> &'static str {
    match disposition {
        TurnDisposition::Completed => "completed",
        TurnDisposition::EndedNonUser => "ended_non_user",
        TurnDisposition::UserInterrupted => "user_interrupted",
        TurnDisposition::Unknown => "unknown",
    }
}
