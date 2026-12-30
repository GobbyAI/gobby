//! Dormant guarded effects for a node's spawn identity, an unlaunched node exit, a terminal
//! absent from the node's report, the settled-terminal sweep and a clean exit's completion,
//! as `_record_spawn_identity`, `_settle_exit`, `_settle_absent` and `_sweep_runs` apply them
//! in `src/gobby/hub/remote_reconcile.py` and `_dead_terminal_reason` completes a run in
//! `src/gobby/agents/agent_health.py`.
//!
//! Each effect rechecks its rows under lock in one fenced transaction, run before terminal,
//! then applies the decision `remote_reconcile` selects. A failed run ends with the given
//! error; nothing is stopped and nothing is sent. Nothing calls these yet, and nothing may
//! until the caller hands each run failed here to the completion deliverer after the commit
//! (see [`crate::completion_delivery`]), which also revokes the run's credentials. A clean
//! exit's settle hands its own completion to the deliverer it is given.

use std::fmt;

use gobby_agents::effects::EffectFailure;
use gobby_agents::remote_stop::{record_terminal_stopped_in, run_workspace_held_in};
use gobby_agents::runs::RunReadError;
use gobby_agents::runs::completion::CompletionDelivery;
use gobby_agents::runs::store::record_runtime_in;
use gobby_agents::session_end_decision::{
    SessionEndAction, SessionEndDecision, SessionEndFacts, decide_session_end,
};
use gobby_agents::termination::{
    EndedRunAction, EndedRunOutcome, RunAttempt, SandboxViolations, fail_run_in,
};
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::repository::{
    RepositoryError, State, fail_pending_in, get_for_update, mark_exited_in, promote_live_in,
};
use gobby_workflows::event::TurnDisposition;
use serde_json::Value;
use uuid::Uuid;

use super::remote_reconcile::{
    ChildLifecycle, DeadRunState, DeadTerminalReason, DeadTerminalRun, ExitRunState,
    ExitSettlement, ExitTerminal, ExitTerminalState, ExitTransition, SWEEP_CLEANUP_REASON,
    fence_stop_epoch, select_dead_cleanup, select_dead_terminal_reason, select_unlaunched_exit,
};
use crate::hook_session_end::{
    RowEndedRun, SessionEndReleases, SessionEndTermination, terminate_session_end_run,
};
use crate::node_commands::{ExitReason, ReplyResult, ReportAgent, ReportExit};

#[cfg(test)]
#[path = "remote_reconcile_authority_tests.rs"]
mod authority_tests;

/// What a spawn identity changed on the reported run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnIdentity {
    /// The unfinished run now carries the reported pid and the terminal.
    RecordedRuntime,
    /// The run is finished, so its terminal was marked exited.
    MarkedExited,
}

/// Why a spawn identity failed. Every failure leaves the rows as they were.
#[derive(Debug)]
pub enum SpawnIdentityError {
    /// The reported pid does not fit the run's pid column, so the report fails, as the
    /// runtime write raises for it in `_record_spawn_identity`.
    PidOutOfRange,
    /// The transaction failed.
    Run(RunReadError),
}

impl fmt::Display for SpawnIdentityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PidOutOfRange => f.write_str("reported pid does not fit agent_runs.pid"),
            Self::Run(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for SpawnIdentityError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::PidOutOfRange => None,
            Self::Run(error) => Some(error),
        }
    }
}

impl From<RunReadError> for SpawnIdentityError {
    fn from(error: RunReadError) -> Self {
        Self::Run(error)
    }
}

impl From<TransactionError> for SpawnIdentityError {
    fn from(error: TransactionError) -> Self {
        Self::Run(error.into())
    }
}

impl From<RepositoryError> for SpawnIdentityError {
    fn from(error: RepositoryError) -> Self {
        Self::Run(error.into())
    }
}

/// Apply the spawn identity of `agent`, which `machine_id`, the authenticated node, reported
/// for a terminal that was pending, with the report's `host_epoch`. Returns what changed on
/// the run, or `None` when the report changes nothing. A failure changes nothing.
pub async fn apply_spawn_identity(
    pool: &Pool,
    machine_id: Uuid,
    agent: &ReportAgent,
    host_epoch: u64,
) -> Result<Option<SpawnIdentity>, SpawnIdentityError> {
    let (Ok(run_id), Ok(terminal_id)) = (
        Uuid::parse_str(&agent.run_id),
        Uuid::parse_str(&agent.terminal_id),
    ) else {
        return Ok(None);
    };
    pool.fenced_transaction(None, async |tx| {
        // A deleted run clears its terminals' run binding, so a missing run never matches the
        // terminal below and changes nothing.
        let Some(run) = lock_run(tx, run_id).await? else {
            return Ok(None);
        };
        if run.recovery_protected {
            return Ok(None);
        }
        let Some(terminal) = get_for_update(tx, terminal_id).await? else {
            return Ok(None);
        };
        if terminal.machine_id != machine_id || terminal.agent_run_id != Some(run_id) {
            return Ok(None);
        }
        let Ok(pid) = i32::try_from(agent.pid) else {
            return Err(SpawnIdentityError::PidOutOfRange);
        };
        // Ruling 97124cde: as `_record_spawn_identity` does, the run is settled whatever the
        // promotion returned; a terminal no longer pending keeps its identity.
        promote_live_in(
            tx,
            terminal_id,
            &agent.locator,
            &agent.locator_key,
            &host_epoch.to_string(),
        )
        .await?;
        if !run.unfinished {
            // A terminal already exited changes nothing.
            let marked = mark_exited_in(tx, terminal_id).await?;
            return Ok(marked.then_some(SpawnIdentity::MarkedExited));
        }
        record_runtime_in(tx, run_id, pid, terminal_id).await?;
        Ok(Some(SpawnIdentity::RecordedRuntime))
    })
    .await
}

/// Apply an unlaunched exit that `machine_id`, the authenticated node, reported.
/// Returns the settlement applied, or `None` when the report changes nothing.
pub async fn apply_unlaunched_exit(
    pool: &Pool,
    sessions: StatusSink,
    machine_id: Uuid,
    report: &ReportExit,
) -> Result<Option<ExitSettlement>, RunReadError> {
    apply_unlaunched_exit_with_state(pool, sessions, machine_id, report, false).await
}

/// Reconcile a launch failure only while the terminal still belongs to a pending attempt.
/// A node's claim that nothing launched cannot override a recorded started terminal.
pub(crate) async fn apply_pending_unlaunched_exit(
    pool: &Pool,
    sessions: StatusSink,
    machine_id: Uuid,
    report: &ReportExit,
) -> Result<Option<ExitSettlement>, RunReadError> {
    apply_unlaunched_exit_with_state(pool, sessions, machine_id, report, true).await
}

async fn apply_unlaunched_exit_with_state(
    pool: &Pool,
    sessions: StatusSink,
    machine_id: Uuid,
    report: &ReportExit,
    pending_only: bool,
) -> Result<Option<ExitSettlement>, RunReadError> {
    if report.launched {
        return Ok(None);
    }
    let (Ok(run_id), Ok(terminal_id)) = (
        Uuid::parse_str(&report.run_id),
        Uuid::parse_str(&report.terminal_id),
    ) else {
        return Ok(None);
    };
    let error = format!(
        "remote spawn failed on {machine_id}: {}",
        reason_text(report.reason)
    );
    pool.fenced_transaction(None, async |tx| {
        let run = exit_run_state(tx, run_id).await?;
        let Some(terminal) = get_for_update(tx, terminal_id).await? else {
            return Ok(None);
        };
        if pending_only && terminal.state != State::Pending {
            return Ok(None);
        }
        let machine = machine_id.to_string();
        let terminal_machine = terminal.machine_id.to_string();
        let terminal_key = terminal.id.to_string();
        let terminal_run = terminal.agent_run_id.map(|id| id.to_string());
        let state = match terminal.state {
            State::Pending => ExitTerminalState::Pending,
            State::Live | State::Orphaned => ExitTerminalState::Started,
            State::Exited => ExitTerminalState::Exited,
        };
        let observed = ExitTerminal {
            machine_id: &terminal_machine,
            terminal_id: &terminal_key,
            run_id: terminal_run.as_deref(),
            state,
        };
        let Some(settlement) = select_unlaunched_exit(&machine, report, Some(observed), run) else {
            return Ok(None);
        };
        match settlement.transition {
            ExitTransition::FailPending => fail_pending_in(tx, terminal_id).await?,
            ExitTransition::MarkExited => mark_exited_in(tx, terminal_id).await?,
        };
        if settlement.cleanup_run {
            fail_run_in(tx, sessions, run_id, &error).await?;
        }
        Ok(Some(settlement))
    })
    .await
}

/// Fail `run_id`, a run of `machine_id` the sweep returned, if it is still pending or
/// running. Returns `true` if the run ended here.
pub async fn apply_sweep_cleanup(
    pool: &Pool,
    sessions: StatusSink,
    machine_id: Uuid,
    run_id: Uuid,
) -> Result<bool, RunReadError> {
    pool.fenced_transaction(None, async |tx| {
        let row = tx
            .query_opt(
                "SELECT status IN ('pending', 'running') FROM agent_runs
                 WHERE id = $1 AND machine_id = $2 FOR UPDATE",
                &[&run_id, &machine_id],
            )
            .await?;
        // A queued run is left alone: cleanup ends only a pending or running run.
        let run = match row {
            None => DeadRunState::Missing,
            Some(row) if row.get::<_, bool>(0) => DeadRunState::Active,
            Some(_) => DeadRunState::Terminal,
        };
        let Some(reason) = select_dead_cleanup(run, Some(SWEEP_CLEANUP_REASON)) else {
            return Ok(false);
        };
        if run_workspace_held_in(tx, run_id).await? {
            return Ok(false);
        }
        fail_run_in(tx, sessions, run_id, reason).await
    })
    .await
}

/// A terminal row the node's report left out, as the caller's snapshot saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbsentTerminal {
    pub machine_id: Uuid,
    pub run_id: Uuid,
    pub terminal_id: Uuid,
}

/// What the dead-reason decision needs beyond the locked rows.
#[derive(Debug, Clone, Copy)]
pub struct DeadReasonInputs {
    /// The hub's own machine; a run of any other machine attests the turns it began.
    pub hub_machine_id: Uuid,
    /// The caller's per-machine mark: an earlier pass completed this run and its
    /// completion had not settled.
    pub completion_unsettled: bool,
    /// Whether a stored provider source ends turns through Stop and has no SessionEnd
    /// hook; `provider_exits_without_session_end` once wired.
    pub exits_without_session_end: fn(&str) -> bool,
}

/// What settling an absent terminal changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbsentSettled {
    /// The terminal row moved to exited here.
    pub terminal_changed: bool,
    /// Why a still pending or running run's terminal died; `None` for any other run.
    /// The caller keeps its unsettled-completion mark from this.
    pub dead: Option<DeadTerminalReason>,
    /// The run ended here with the dead reason.
    pub run_failed: bool,
}

/// Record the hold for the exact absent attempt. A missing node report cannot establish
/// process-group death or prove that the run's credentials have been cut off.
pub async fn apply_absent_started(
    pool: &Pool,
    _sessions: StatusSink,
    row: AbsentTerminal,
    attempt_generation: i32,
    _inputs: DeadReasonInputs,
) -> Result<Option<AbsentSettled>, RunReadError> {
    hold_absent(pool, row, attempt_generation, AbsentHold::Started).await?;
    Ok(None)
}

/// A pending attempt without a recorded launch epoch needs a hold even if the node cannot reply.
pub(crate) async fn hold_absent_without_epoch(
    pool: &Pool,
    row: AbsentTerminal,
    attempt_generation: i32,
) -> Result<bool, RunReadError> {
    hold_absent(
        pool,
        row,
        attempt_generation,
        AbsentHold::PendingWithoutEpoch,
    )
    .await
}

enum AbsentHold {
    Started,
    PendingWithoutEpoch,
}

async fn hold_absent(
    pool: &Pool,
    row: AbsentTerminal,
    attempt_generation: i32,
    reason: AbsentHold,
) -> Result<bool, RunReadError> {
    pool.fenced_transaction(None, async |tx| {
        let Some(run) = lock_run(tx, row.run_id).await? else {
            return Ok(false);
        };
        if run.recovery_protected
            || !run.active
            || run.machine_id != row.machine_id
            || run.terminal_id != Some(row.terminal_id)
        {
            return Ok(false);
        }
        let Some(terminal) = get_for_update(tx, row.terminal_id).await? else {
            return Ok(false);
        };
        let eligible = match reason {
            AbsentHold::Started => matches!(
                terminal.state,
                State::Live | State::Orphaned | State::Exited
            ),
            AbsentHold::PendingWithoutEpoch => {
                terminal.state == State::Pending && terminal.host_epoch.is_none()
            }
        };
        if terminal.machine_id == row.machine_id
            && terminal.agent_run_id == Some(row.run_id)
            && terminal.attempt_generation == attempt_generation
            && eligible
        {
            gobby_agents::remote_stop::hold_in(tx, row.run_id, &terminal).await?;
            return Ok(true);
        }
        Ok(false)
    })
    .await
}

/// Apply a stop proof to the matching terminal attempt and its run.
/// A workspace hold requires separate authority before settlement.
pub async fn apply_fence_stopped(
    pool: &Pool,
    sessions: StatusSink,
    row: AbsentTerminal,
    attempt_generation: i32,
    reply: Result<&ReplyResult, &EffectFailure>,
    inputs: DeadReasonInputs,
) -> Result<Option<AbsentSettled>, RunReadError> {
    let Some(proof_epoch) = fence_stop_epoch(reply) else {
        return Ok(None);
    };
    settle_exact_stop(
        pool,
        sessions,
        row,
        attempt_generation,
        inputs,
        proof_epoch,
        WorkspaceAuthority::Uncertain,
    )
    .await
}

/// What `complete_agent_run` reads for a clean exit, built by the caller once the absence
/// settled with `DeadTerminalReason::CompleteRun` (one binder, ruling 22e36a29).
#[derive(Debug, Clone, Copy)]
pub struct CleanExitFacts<'a> {
    /// What re-deciding the dead reason under lock needs, as for the absence.
    pub dead: DeadReasonInputs,
    /// The decision's facts. `attested_turns` is replaced by the locked clean exit's own.
    pub facts: SessionEndFacts<'a>,
    pub sandbox_violations: Option<SandboxViolations>,
    pub held_terminals: &'a [Uuid],
}

/// A clean exit admitted under lock and committed, ready to settle. Only
/// [`admit_clean_exit`] builds one, so its run and session are the locked rows.
#[derive(Debug)]
pub struct CleanExitAdmission<'a> {
    /// The locked run, its bound child session and its attempt, as `RowEndedRun` names them.
    run: RowEndedRun,
    decision: SessionEndDecision,
    sandbox_violations: Option<SandboxViolations>,
    held_terminals: &'a [Uuid],
}

/// What completing a clean exit changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CleanExit {
    pub outcome: EndedRunOutcome,
    /// The run is still pending or running with no termination owner after the settle, so
    /// the caller marks its completion unsettled, as `_dead_terminal_reason` does.
    pub unsettled: bool,
}

/// Admit a clean exit that `row.machine_id`, the authenticated node, left out of its report,
/// in one fenced transaction that writes nothing: lock the run, its terminal and its bound
/// child session; refuse rows the snapshot does not name, a recovery-protected run, a run
/// that is not pending or running, a recorded termination owner and an exit that is no
/// longer clean; then decide with the
/// caller's facts and the locked attested turns. Returns `None` when refused.
pub async fn admit_clean_exit<'a>(
    pool: &Pool,
    row: AbsentTerminal,
    attempt_generation: i32,
    end: CleanExitFacts<'a>,
) -> Result<Option<CleanExitAdmission<'a>>, RunReadError> {
    let admitted = pool
        .fenced_transaction(None, async |tx| {
            lock_clean_exit(tx, row, attempt_generation, &end.dead).await
        })
        .await?;
    let Some((run, attested_turns)) = admitted else {
        tracing::debug!(run_id = %row.run_id, "clean exit refused");
        return Ok(None);
    };
    // A run on the hub attests no turns (`complete_agent_run`'s default of 0).
    let facts = SessionEndFacts {
        attested_turns: attested_turns.unwrap_or(0),
        ..end.facts
    };
    Ok(Some(CleanExitAdmission {
        run,
        decision: decide_session_end(&facts),
        sandbox_violations: end.sandbox_violations,
        held_terminals: end.held_terminals,
    }))
}

/// Settle an admitted clean exit through `terminate_session_end_run` with the admission's
/// own locked run, child session and attempt, never caller input (HOOK-3 condition
/// d969c510). That settle hands the completion to `delivery`, which revokes the run's
/// credentials, and attempts the SessionEnd releases only for a run it settled: a run that
/// another owner settled, or that changed attempt or session, is left to that owner.
pub async fn settle_clean_exit(
    pool: &Pool,
    delivery: &dyn CompletionDelivery,
    sessions: StatusSink,
    releases: &dyn SessionEndReleases,
    admission: CleanExitAdmission<'_>,
) -> Result<CleanExit, RunReadError> {
    let CleanExitAdmission {
        run,
        decision,
        sandbox_violations,
        held_terminals,
    } = admission;
    let action = match &decision.action {
        SessionEndAction::Complete => EndedRunAction::Complete,
        SessionEndAction::Fail { reason } => EndedRunAction::Fail { reason },
    };
    let termination = SessionEndTermination {
        action,
        result: Some(&decision.result),
        tool_calls_count: decision.tool_calls_count,
        turns_used: decision.turns_used,
        sandbox_violations,
        held_terminals,
    };
    let outcome =
        terminate_session_end_run(pool, delivery, sessions, run, termination, releases).await?;
    let unsettled = pool
        .transaction(None, async |tx| completion_unsettled(tx, run.run_id).await)
        .await?;
    tracing::debug!(run_id = %run.run_id, "clean exit settled");
    Ok(CleanExit { outcome, unsettled })
}

/// Complete a run whose terminal exited cleanly, as `_dead_terminal_reason` calls
/// `complete_agent_run`: [`admit_clean_exit`], then at once [`settle_clean_exit`].
/// Returns `None` when the admission is refused.
pub async fn apply_clean_exit(
    pool: &Pool,
    delivery: &dyn CompletionDelivery,
    sessions: StatusSink,
    releases: &dyn SessionEndReleases,
    row: AbsentTerminal,
    attempt_generation: i32,
    end: CleanExitFacts<'_>,
) -> Result<Option<CleanExit>, RunReadError> {
    let Some(admission) = admit_clean_exit(pool, row, attempt_generation, end).await? else {
        return Ok(None);
    };
    Ok(Some(
        settle_clean_exit(pool, delivery, sessions, releases, admission).await?,
    ))
}

/// Lock the run, its terminal and its bound child session in that order, as termination
/// does, and name them for the settle when the exit is still clean; `None` refuses it. The
/// second value is the turns the clean exit attests.
async fn lock_clean_exit(
    tx: &Transaction<'_>,
    row: AbsentTerminal,
    attempt_generation: i32,
    dead: &DeadReasonInputs,
) -> Result<Option<(RowEndedRun, Option<u32>)>, RunReadError> {
    let Some(run) = lock_run(tx, row.run_id).await? else {
        return Ok(None);
    };
    if run.recovery_protected || !run.active || moved_off(&run, row) {
        return Ok(None);
    }
    if run_workspace_held_in(tx, row.run_id).await? {
        return Ok(None);
    }
    let Some(terminal) = get_for_update(tx, row.terminal_id).await? else {
        return Ok(None);
    };
    if terminal.machine_id != row.machine_id
        || terminal.agent_run_id != Some(row.run_id)
        || terminal.attempt_generation != attempt_generation
    {
        return Ok(None);
    }
    let DeadTerminalReason::CompleteRun { attested_turns } =
        select_dead_terminal_reason(&dead_terminal_run(tx, row.run_id, dead).await?)
    else {
        return Ok(None);
    };
    let ids = tx
        .query_one(
            "SELECT child_session_id, terminal_id, started_at, pending_terminal_action IS NOT NULL
             FROM agent_runs WHERE id = $1",
            &[&row.run_id],
        )
        .await?;
    // A recorded termination owner owns the run (session_coordinator.py:514-519).
    if ids.get::<_, bool>(3) {
        return Ok(None);
    }
    let Some(session_id) = ids.get::<_, Option<Uuid>>(0) else {
        return Ok(None);
    };
    let bound = tx
        .query_opt(
            "SELECT 1 FROM sessions WHERE id = $1 AND agent_run_id = $2 FOR UPDATE",
            &[&session_id, &row.run_id],
        )
        .await?;
    if bound.is_none() {
        return Ok(None);
    }
    let attempt = RunAttempt {
        terminal_id: ids.get(1),
        started_at: ids.get(2),
    };
    Ok(Some((
        RowEndedRun {
            run_id: row.run_id,
            session_id,
            attempt,
        },
        attested_turns,
    )))
}

/// The run is still pending or running with no termination owner, as `_dead_terminal_reason`
/// re-reads it after `complete_agent_run`.
async fn completion_unsettled(tx: &Transaction<'_>, run_id: Uuid) -> Result<bool, RunReadError> {
    Ok(tx
        .query_one(
            "SELECT status IN ('pending', 'running') AND pending_terminal_action IS NULL
             FROM agent_runs WHERE id = $1",
            &[&run_id],
        )
        .await?
        .get(0))
}

#[derive(Clone, Copy)]
enum WorkspaceAuthority {
    Uncertain,
    #[cfg(test)]
    Confirmed,
}

impl WorkspaceAuthority {
    const fn permits_release(self) -> bool {
        match self {
            Self::Uncertain => false,
            #[cfg(test)]
            Self::Confirmed => true,
        }
    }
}

/// Check the attempt and host epoch under the run and terminal locks.
async fn settle_exact_stop(
    pool: &Pool,
    sessions: StatusSink,
    row: AbsentTerminal,
    attempt_generation: i32,
    inputs: DeadReasonInputs,
    proof_epoch: &str,
    authority: WorkspaceAuthority,
) -> Result<Option<AbsentSettled>, RunReadError> {
    pool.fenced_transaction(None, async |tx| {
        let Some(run) = lock_run(tx, row.run_id).await? else {
            return Ok(None);
        };
        if run.recovery_protected || run.machine_id != row.machine_id {
            return Ok(None);
        }
        let Some(terminal) = get_for_update(tx, row.terminal_id).await? else {
            return Ok(None);
        };
        if terminal.machine_id != row.machine_id
            || terminal.agent_run_id != Some(row.run_id)
            || terminal.attempt_generation != attempt_generation
            || terminal.host_epoch.as_deref() != Some(proof_epoch)
        {
            return Ok(None);
        }
        // A stop for an old terminal cannot settle its run after replacement (#27047).
        if moved_off(&run, row) {
            tracing::debug!(run_id = %row.run_id, terminal_id = %row.terminal_id, "run moved off");
            return Ok(None);
        }
        // A reverse binding takes a foreign-key lock on the run. Read in a fresh
        // statement after taking the run lock so earlier committed bindings are visible.
        if run.terminal_id.is_none()
            && tx
                .query_one(
                    "SELECT EXISTS (SELECT 1 FROM terminals WHERE agent_run_id = $1 AND id <> $2)",
                    &[&row.run_id, &row.terminal_id],
                )
                .await?
                .get::<_, bool>(0)
        {
            return Ok(None);
        }
        let held = run_workspace_held_in(tx, row.run_id).await?;
        // A released marker no longer holds, but its checkout still waits for this proof.
        let matched = record_terminal_stopped_in(tx, row.run_id, &terminal).await?;
        if held && (!matched || !authority.permits_release()) {
            return Ok(None);
        }
        let (dead, run_state) = if run.active {
            let dead_run = dead_terminal_run(tx, row.run_id, &inputs).await?;
            (
                Some(select_dead_terminal_reason(&dead_run)),
                DeadRunState::Active,
            )
        } else {
            (None, DeadRunState::Terminal)
        };
        let terminal_changed = if held {
            false
        } else {
            match terminal.state {
                State::Pending => fail_pending_in(tx, terminal.id).await?,
                State::Live | State::Orphaned => mark_exited_in(tx, terminal.id).await?,
                State::Exited => false,
            }
        };
        let reason = dead.and_then(|dead| dead.dead_reason());
        let run_failed = match select_dead_cleanup(run_state, reason.as_deref()) {
            Some(reason) => fail_run_in(tx, sessions, row.run_id, reason).await?,
            None => false,
        };
        if held && run_failed {
            // The matching hold was checked under this run lock before settlement.
            tx.execute(
                "UPDATE agent_runs SET resume_metadata_json = (CASE
                     WHEN jsonb_typeof(resume_metadata_json) = 'string'
                     THEN (resume_metadata_json #>> '{}')::jsonb
                     ELSE resume_metadata_json END) - 'remote_stop'
                 WHERE id = $1",
                &[&row.run_id],
            )
            .await?;
        }
        if dead.is_none() && !terminal_changed {
            return Ok(None);
        }
        Ok(Some(AbsentSettled {
            terminal_changed,
            dead,
            run_failed,
        }))
    })
    .await
}

/// Read what `select_dead_terminal_reason` decides on for the locked run `run_id`, as
/// `_dead_terminal_reason` reads it. Every input that cannot be read reads as a death. The
/// unhealthy sweep's ports read it too (`unhealthy_ports.rs`).
pub(crate) async fn dead_terminal_run(
    tx: &Transaction<'_>,
    run_id: Uuid,
    inputs: &DeadReasonInputs,
) -> Result<DeadTerminalRun, RunReadError> {
    let row = tx
        .query_one(
            // Metadata stored as a string holding an encoded object reads as that object, as
            // `lock_run` reads it. The child counts only while its session row is bound to
            // this run; its lifecycle is the attention row's `turn_lifecycle`.
            "SELECT COALESCE(metadata -> 'execution_mode' = '\"interactive\"'::jsonb, false),
                    ar.provider,
                    ar.machine_id,
                    ar.pending_terminal_action IS NOT NULL,
                    child.id IS NOT NULL,
                    attention.payload -> 'turn_lifecycle'
             FROM agent_runs ar
             CROSS JOIN LATERAL (SELECT CASE
                 WHEN jsonb_typeof(ar.resume_metadata_json) = 'string'
                     AND pg_input_is_valid(ar.resume_metadata_json #>> '{}', 'jsonb')
                 THEN (ar.resume_metadata_json #>> '{}')::jsonb
                 ELSE ar.resume_metadata_json
             END AS metadata) normalized
             LEFT JOIN sessions child
                 ON child.id = ar.child_session_id AND child.agent_run_id = ar.id
             LEFT JOIN attention_states attention
                 ON attention.entry_id = 'session:' || child.id::text
             WHERE ar.id = $1",
            &[&run_id],
        )
        .await?;
    let provider: Option<String> = row.get(1);
    let machine_id: Option<Uuid> = row.get(2);
    let lifecycle: Option<Value> = row.get(5);
    Ok(DeadTerminalRun {
        interactive: row.get(0),
        exits_without_session_end: provider
            .as_deref()
            .is_some_and(inputs.exits_without_session_end),
        bound_child: row
            .get::<_, bool>(4)
            .then(|| child_lifecycle(lifecycle.as_ref())),
        completion_unsettled: inputs.completion_unsettled,
        pending_terminal_action: row.get(3),
        on_this_machine: machine_id == Some(inputs.hub_machine_id),
    })
}

/// `TurnLifecycleState.from_payload` over a stored `turn_lifecycle`: a generation that is
/// not a whole number from 0 to `u32::MAX` is 0, a `turn_state` other than `open` is
/// terminal, and a disposition other than the four tokens is `None`.
fn child_lifecycle(raw: Option<&Value>) -> ChildLifecycle {
    let raw = raw.and_then(Value::as_object);
    let field = |key: &str| raw.and_then(|raw| raw.get(key));
    ChildLifecycle {
        generation: field("generation")
            .and_then(Value::as_u64)
            .and_then(|generation| u32::try_from(generation).ok())
            .unwrap_or(0),
        turn_terminal: field("turn_state").and_then(Value::as_str) != Some("open"),
        disposition: field("disposition")
            .and_then(Value::as_str)
            .and_then(|token| match token {
                "completed" => Some(TurnDisposition::Completed),
                "ended_non_user" => Some(TurnDisposition::EndedNonUser),
                "user_interrupted" => Some(TurnDisposition::UserInterrupted),
                "unknown" => Some(TurnDisposition::Unknown),
                _ => None,
            }),
    }
}

/// Lock the reported run and classify it as `_settle_exit` does: recovery protection first,
/// then pending or running as active. A queued run is not active.
async fn exit_run_state(tx: &Transaction<'_>, run_id: Uuid) -> Result<ExitRunState, RunReadError> {
    Ok(match lock_run(tx, run_id).await? {
        None => ExitRunState::Missing,
        Some(run) if run.recovery_protected => ExitRunState::RecoveryProtected,
        Some(run) if run.active => ExitRunState::Active,
        Some(_) => ExitRunState::Terminal,
    })
}

/// A run locked for an effect.
struct LockedRun {
    machine_id: Uuid,
    recovery_protected: bool,
    /// Pending or running.
    active: bool,
    /// Queued, pending or running: not success, error, timeout or cancelled.
    unfinished: bool,
    /// The terminal the run names, `None` before its spawn reported an identity.
    terminal_id: Option<Uuid>,
}

/// The run names a terminal other than the snapshot's: it moved off `row`'s terminal.
fn moved_off(run: &LockedRun, row: AbsentTerminal) -> bool {
    run.terminal_id
        .is_some_and(|terminal_id| terminal_id != row.terminal_id)
}

/// Lock `run_id` and read what the effects decide on, or `None` when the run is missing.
async fn lock_run(tx: &Transaction<'_>, run_id: Uuid) -> Result<Option<LockedRun>, RunReadError> {
    let row = tx
        .query_opt(
            // Metadata stored as a string holding an encoded object reads as that object, as
            // `normalize_resume_metadata` reads it in `src/gobby/agents/resume_metadata.py`.
            "SELECT (metadata -> 'reconciliation_pending') IS NOT DISTINCT FROM 'true'::jsonb
                    OR COALESCE(metadata ->> 'daemon_stop_resume_phase', '')
                        IN ('prepared', 'launch_requested', 'runtime_persisted'),
                    status IN ('pending', 'running'),
                    status IN ('queued', 'pending', 'running'),
                    terminal_id, machine_id
             FROM agent_runs, LATERAL (SELECT CASE
                 WHEN jsonb_typeof(resume_metadata_json) = 'string'
                     AND pg_input_is_valid(resume_metadata_json #>> '{}', 'jsonb')
                 THEN (resume_metadata_json #>> '{}')::jsonb
                 ELSE resume_metadata_json
             END AS metadata) normalized
             WHERE id = $1 FOR UPDATE OF agent_runs",
            &[&run_id],
        )
        .await?;
    Ok(row.map(|row| LockedRun {
        recovery_protected: row.get(0),
        active: row.get(1),
        unfinished: row.get(2),
        terminal_id: row.get(3),
        machine_id: row.get(4),
    }))
}

/// The reason as the node wrote it on the wire.
const fn reason_text(reason: ExitReason) -> &'static str {
    match reason {
        ExitReason::PrepareFailed => "prepare_failed",
        ExitReason::PrepareTimeout => "prepare_timeout",
        ExitReason::LaunchFailed => "launch_failed",
        ExitReason::Cancelled => "cancelled",
        ExitReason::Exited => "exited",
    }
}
