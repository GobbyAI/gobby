//! The lifecycle monitor's health sweep over this machine's local runs, the local half of
//! `check_unhealthy_agents` in `src/gobby/agents/agent_health.py`.
//!
//! One pass ends each active run whose terminal is dead, whose process left its live
//! terminal, or whose own timeout has passed. The daemon's agent monitor binds it (#26965):
//! the remote reconcile follows each pass as a worker op, the run's terminal is the daemon's
//! host terminal, an ended run's credentials are revoked after commit, its claimed task is
//! recovered by a later step of the same monitor pass, and [`UnhealthyPorts::dead_terminal`]
//! reaches the session-end completion. A dead terminal in
//! [`Sweep::held_terminals`] proves nothing while its spawn is in doubt, so its run is left
//! for a later pass. So is a dead terminal outside [`Sweep::checked_terminals`]: the pass
//! never asked about its spawn, so it is held as well (fail closed). A run on such a terminal
//! that ends on its own verdict (its process left, or its timeout passed) still ends, but the
//! terminal's row is kept, as a held terminal's is.
//!
//! Differences from Python:
//!
//! - D1: a host that does not answer is no verdict on a terminal, and the run is checked
//!   again next pass. A passed timeout still counts, and then the run ends only once its stop
//!   is proven.
//! - D2: every active run is checked, not the 100 oldest.
//! - D3: a stored termination intent is carried out, never overwritten. The first pass to see
//!   one remembers its request time and leaves the run to the intent's owner; a later pass
//!   that finds the same time takes it over with the stored action and reason, even for a run
//!   with no terminal, no timeout or nothing else wrong with it.
//! - D4: a process is signalled only while its start time is the one its identity was read
//!   with.
//! - D5: a run with no child session has no verifiable identity. Python falls back to the
//!   parent's session, which names the parent's own process.
//! - D6: a run with no terminal ends only once its process is gone. One that outlives this
//!   sweep's SIGTERM is killed by a later pass, which reaches that process and not its
//!   children.
//! - D7: a run with no terminal whose process is already gone ends at its timeout. Python
//!   leaves it active.
//! - D8: a stop that is retried keeps the output its first try captured, even while the
//!   terminal is still there. Python writes the retry's failure over it.
//!
//! Nothing waits after a signal: a later pass finds the process gone and ends the run. A failed
//! run is reported with a fixed text ([`SweepPass::failed`]), never with the failure itself.

use std::collections::{HashMap, HashSet};
use std::time::SystemTime;

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::repository::get_for_update;
use gobby_terminals::ws_protocol::isoformat;
use tokio_postgres::Row;
use uuid::Uuid;

use crate::capture::{
    EndBinding, Held, RunTerminal, RunTermination, StopEffect, StopFailure, StoppedTerminal,
    TerminalIncarnation, end_bound_run, stop_recorded,
};
use crate::runs::{RunReadError, RunStatus, TerminalAction};
use crate::termination::{
    Admitted, CaptureState, IntentOutcome, TerminationIntent, bind_intent, status_from_stored,
    store_intent, withdraw_replaced_intent,
};

pub mod process;

use process::{AgentProcess, ProcessIdentity, ProcessTable};

/// How much of a terminal's output the error of its run keeps.
const SNAPSHOT_LINES: usize = 50;
const SNAPSHOT_CHARACTERS: usize = 2_000;

/// What a dead terminal means for its run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeadTerminal {
    /// The run ends as a failure for this reason.
    Ended(String),
    /// The session-end completion owns the run. One that leaves the run active has one more
    /// pass to settle.
    Completing,
}

/// What the sweep needs from the daemon.
pub trait UnhealthyPorts: Send + Sync {
    /// The run's terminal on this machine's host.
    fn terminal(&self, run_id: Uuid, terminal_id: Uuid) -> Box<dyn RunTerminal + '_>;

    /// Why the run's terminal died, completing a run whose last turn completed. `unsettled`
    /// says that an earlier pass completed it and left it active.
    fn dead_terminal(
        &self,
        run_id: Uuid,
        unsettled: bool,
    ) -> BoxFut<'_, Result<DeadTerminal, RunReadError>>;

    /// Capture the current registration for retirement after this sweep settles the run.
    fn prepare_session_retirement(
        &self,
        _session_id: Uuid,
    ) -> Option<Box<dyn FnOnce() + Send + '_>> {
        None
    }
}

/// What one pass works with.
#[derive(Clone)]
pub struct Sweep<'a> {
    pub pool: &'a Pool,
    pub sessions: StatusSink,
    pub machine_id: Uuid,
    pub ports: &'a dyn UnhealthyPorts,
    pub processes: &'a dyn ProcessTable,
    /// Terminals whose spawn is still in doubt, which keep their state.
    pub held_terminals: &'a [Uuid],
    /// The terminals whose spawn the pass asked about, read before the pass reads its runs.
    /// A dead terminal outside them is left, as a held one is.
    pub checked_terminals: &'a [Uuid],
}

/// What one pass did.
#[derive(Debug, Default)]
pub struct SweepPass {
    /// Runs that this pass ended or completed.
    pub ended: Vec<Uuid>,
    /// The runs of `ended` that the session-end completion or another owner settled. That
    /// owner also hands them off and releases what they held.
    pub completed: Vec<Uuid>,
    /// Runs left alone because the host did not say whether their terminal is there.
    pub unanswered: Vec<Uuid>,
    /// Runs whose check or stop failed, which the next pass tries again, each with the kind of
    /// failure. The failure itself stays here: a database error quotes the row it refused, and
    /// the run's row holds terminal output, which no log may show.
    pub failed: Vec<(Uuid, &'static str)>,
}

/// The sweep, with what it remembers from one pass to the next.
#[derive(Debug, Default)]
pub struct UnhealthySweep {
    /// The request time of each stored intent that an earlier pass saw or stored.
    intents: HashMap<Uuid, Option<SystemTime>>,
    /// Runs whose completion left them active.
    unsettled: HashSet<Uuid>,
    /// The process, by pid and start time, that this sweep sent SIGTERM for each run.
    signalled: HashMap<Uuid, (i32, f64)>,
}

/// What the sweep did with one run.
enum Checked {
    Ended,
    Completed,
    Left,
    Unanswered,
}

/// What a terminal says about its run.
enum Verdict {
    Faulty(String),
    Settled(Checked),
}

impl UnhealthySweep {
    /// Check every active run of the machine once.
    pub async fn pass(&mut self, sweep: &Sweep<'_>) -> Result<SweepPass, RunReadError> {
        let runs = sweep
            .pool
            .read_snapshot(async |tx| {
                select(tx, sweep.machine_id, None)
                    .await
                    .map_err(RunReadError::from)
            })
            .await?;
        let listed: HashSet<Uuid> = runs.iter().map(|run| run.id).collect();
        self.intents.retain(|run, _| listed.contains(run));
        self.unsettled.retain(|run| listed.contains(run));
        self.signalled.retain(|run, _| listed.contains(run));
        let mut pass = SweepPass::default();
        for run in &runs {
            match self.check(sweep, run).await {
                Ok(Checked::Ended) => pass.ended.push(run.id),
                Ok(Checked::Completed) => {
                    pass.ended.push(run.id);
                    pass.completed.push(run.id);
                }
                Ok(Checked::Left) => {}
                Ok(Checked::Unanswered) => pass.unanswered.push(run.id),
                Err(failure) => pass.failed.push((run.id, failure_kind(&failure))),
            }
        }
        Ok(pass)
    }

    async fn check(&mut self, sweep: &Sweep<'_>, run: &Candidate) -> Result<Checked, StopFailure> {
        if let Some(intent) = &run.intent {
            let seen = self.intents.insert(run.id, intent.requested_at);
            if seen != Some(intent.requested_at) {
                return Ok(Checked::Left);
            }
            if intent.action.is_some() {
                return self.end(sweep, run, None).await;
            }
        }
        let bound = run.incarnation();
        let expired = run.expired_timeout();
        let mut reason = match (expired, &bound) {
            (Some(timeout), _) => format!("Agent exceeded {timeout}s timeout"),
            (None, Some(bound)) => match self.examine(sweep, run, bound).await? {
                Verdict::Faulty(reason) => reason,
                Verdict::Settled(checked) => return Ok(checked),
            },
            (None, None) => return Ok(Checked::Left),
        };
        let mut action = if expired.is_some() {
            TerminalAction::Timeout
        } else {
            TerminalAction::Fail
        };
        let shown = match &bound {
            Some(bound) => {
                let terminal = sweep.ports.terminal(run.id, bound.terminal_id);
                last_lines(terminal.as_ref(), bound).await
            }
            None => String::new(),
        };
        if expired.is_some()
            && !shown.trim().is_empty()
            && let Some(stall) = &run.stall
        {
            reason.clone_from(stall);
            action = TerminalAction::Fail;
        }
        if !shown.is_empty() {
            let start = shown
                .char_indices()
                .rev()
                .nth(SNAPSHOT_CHARACTERS - 1)
                .map_or(0, |(start, _)| start);
            reason.push_str("\n\n--- Last terminal output ---\n");
            reason.push_str(&shown[start..]);
        }
        self.end(sweep, run, Some((action, reason))).await
    }

    /// Ask the host, the process table and the session-end port about a run whose terminal row
    /// is `bound` and whose timeout has not passed.
    async fn examine(
        &mut self,
        sweep: &Sweep<'_>,
        run: &Candidate,
        bound: &TerminalIncarnation,
    ) -> Result<Verdict, StopFailure> {
        let terminal = sweep.ports.terminal(run.id, bound.terminal_id);
        match terminal.present(Some(bound)).await {
            Err(_) => Ok(Verdict::Settled(Checked::Unanswered)),
            Ok(Held::OtherAttempt) => Ok(Verdict::Settled(Checked::Left)),
            Ok(Held::Attempt(true)) => {
                let identity = run
                    .process()
                    .map(|process| (process.pid, sweep.processes.inspect(&process)));
                Ok(match identity {
                    Some((pid, ProcessIdentity::Exited)) => {
                        Verdict::Faulty(format!("PID {pid} exited unexpectedly"))
                    }
                    Some((pid, ProcessIdentity::Mismatched)) => {
                        Verdict::Faulty(format!("PID {pid} no longer matches agent identity"))
                    }
                    _ => Verdict::Settled(Checked::Left),
                })
            }
            // A held terminal's spawn is still in doubt, and a terminal the pass never asked
            // about may be, so neither death proves anything yet.
            Ok(Held::Attempt(false))
                if sweep.held_terminals.contains(&bound.terminal_id)
                    || !sweep.checked_terminals.contains(&bound.terminal_id) =>
            {
                Ok(Verdict::Settled(Checked::Left))
            }
            Ok(Held::Attempt(false)) => {
                let unsettled = self.unsettled.contains(&run.id);
                let death = sweep
                    .ports
                    .dead_terminal(run.id, unsettled)
                    .await
                    .map_err(StopFailure::Storage)?;
                if let DeadTerminal::Ended(reason) = death {
                    self.unsettled.remove(&run.id);
                    return Ok(Verdict::Faulty(reason));
                }
                let active = is_active(sweep.pool, run.id)
                    .await
                    .map_err(StopFailure::Storage)?;
                Ok(Verdict::Settled(if active {
                    self.unsettled.insert(run.id);
                    Checked::Left
                } else {
                    Checked::Completed
                }))
            }
        }
    }

    /// End the run with this sweep's `own` action and reason, or with the stored ones. The
    /// intent is committed before anything is stopped, and stays until the stop is proven.
    async fn end(
        &mut self,
        sweep: &Sweep<'_>,
        run: &Candidate,
        own: Option<(TerminalAction, String)>,
    ) -> Result<Checked, StopFailure> {
        let process = match (run.attempt.terminal, run.process()) {
            (None, Some(process)) => match sweep.processes.inspect(&process) {
                ProcessIdentity::Matched { started } => Some((process, started)),
                ProcessIdentity::Exited => None,
                ProcessIdentity::Mismatched | ProcessIdentity::Unverifiable => {
                    return Ok(Checked::Left);
                }
            },
            // The process behind a terminal is the host's to stop.
            _ => None,
        };
        let admission = sweep
            .pool
            .fenced_transaction(None, async |tx| {
                admit(tx, sweep.machine_id, run, own.as_ref()).await
            })
            .await
            .map_err(StopFailure::Storage)?;
        let Some(admission) = admission else {
            // Another writer is at work on the run, so the wait for its intent starts again.
            self.intents.remove(&run.id);
            return Ok(Checked::Left);
        };
        self.intents.insert(run.id, admission.requested_at);
        let admitted = Admitted {
            terminal_id: run.attempt.terminal.map(|(terminal, _)| terminal),
            started_at: run.attempt.started_at,
            child_session: Some(run.attempt.child),
            requested_at: Some(admission.requested_at),
            terminal_attempt: None,
        };
        let intent = TerminationIntent {
            run_id: run.id,
            action: admission.action,
            reason: admission.reason.as_deref(),
            result_prefix: None,
        };
        let bound = admission.incarnation.as_ref();
        let stopped = if let Some(bound) = bound {
            let terminal = sweep.ports.terminal(run.id, bound.terminal_id);
            stop_recorded(
                sweep.pool,
                terminal.as_ref(),
                &intent,
                admission.state,
                Some(&admitted),
                Some(bound),
            )
            .await?
        } else {
            if let Some((process, started)) = &process
                && !self.stop_process(sweep, run.id, process, *started)
            {
                return Ok(Checked::Left);
            }
            StoppedTerminal {
                effect: StopEffect::AlreadyAbsent,
                captured: None,
            }
        };
        // A terminal the pass never asked about may belong to a spawn still in doubt, so its
        // row is kept as a held one's is, even when the run ends on its own verdict.
        let unchecked = admitted
            .terminal_id
            .filter(|terminal| !sweep.checked_terminals.contains(terminal));
        let held: Vec<Uuid> = sweep
            .held_terminals
            .iter()
            .copied()
            .chain(unchecked)
            .collect();
        let request = RunTermination {
            intent,
            terminal_reason: None,
            close_details: None,
            counters: admission.counters,
            sandbox_violations: None,
            held_terminals: &held,
        };
        let retire = run
            .attempt
            .child
            .and_then(|session_id| sweep.ports.prepare_session_retirement(session_id));
        let (ended, _) = end_bound_run(
            sweep.pool,
            sweep.sessions.clone(),
            &request,
            &stopped,
            None,
            Some(&admitted),
            EndBinding::Sweep {
                machine_id: sweep.machine_id,
                terminal: bound,
            },
        )
        .await?;
        Ok(if ended.ended_here {
            if let Some(retire) = retire {
                retire();
            }
            Checked::Ended
        } else {
            Checked::Left
        })
    }

    /// Signal the run's own process, and answer whether it is gone already. Nothing waits for
    /// it: the next pass finds it exited, or kills the same process once it has outlived its
    /// SIGTERM.
    fn stop_process(
        &mut self,
        sweep: &Sweep<'_>,
        run_id: Uuid,
        process: &AgentProcess<'_>,
        started: f64,
    ) -> bool {
        let asked = (process.pid, started);
        let force = self.signalled.get(&run_id) == Some(&asked);
        if !sweep.processes.signal(process, started, force) {
            return false;
        }
        self.signalled.insert(run_id, asked);
        !sweep.processes.running(process.pid, started)
    }
}

/// What makes a run the same one between its selection and its lock.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Attempt {
    started_at: Option<SystemTime>,
    child: Option<Uuid>,
    /// `None` also for a stored zero, which Python reads as no process.
    pid: Option<i32>,
    /// The terminal row, in any state, and its attempt.
    terminal: Option<(Uuid, i32)>,
}

/// A stored termination intent, whole or in part.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Intent {
    action: Option<TerminalAction>,
    reason: Option<String>,
    requested_at: Option<SystemTime>,
}

/// An active run of this machine that nothing protects from the sweep.
struct Candidate {
    id: Uuid,
    provider: String,
    attempt: Attempt,
    host_epoch: Option<String>,
    timeout: Option<f32>,
    /// Seconds since the run started.
    age: Option<f64>,
    intent: Option<Intent>,
    /// The error of an expired run that shows output, when every counter is still zero.
    stall: Option<String>,
    /// Tool calls, then turns: the higher of what the run and its child session hold.
    counters: [i32; 2],
    state: CaptureState,
}

impl Candidate {
    fn incarnation(&self) -> Option<TerminalIncarnation> {
        self.attempt
            .terminal
            .map(|(terminal_id, attempt_generation)| TerminalIncarnation {
                terminal_id,
                attempt_generation,
                host_epoch: self.host_epoch.clone(),
            })
    }

    fn process(&self) -> Option<AgentProcess<'_>> {
        self.attempt.pid.map(|pid| AgentProcess {
            pid,
            provider: &self.provider,
            session: self.attempt.child,
        })
    }

    /// The run's own timeout, once it has passed. Zero is no timeout, as in Python.
    fn expired_timeout(&self) -> Option<f32> {
        self.timeout
            .filter(|timeout| *timeout != 0.0)
            .filter(|timeout| self.age.is_some_and(|age| age > f64::from(*timeout)))
    }
}

/// This machine's active runs, or the one that is `only`. Recovery owns a run it marked, and
/// the closing of a task ends its run unless the run is interactive. A run whose terminal row
/// names another run, no run or another machine is left out, before the host is asked.
async fn select(
    tx: &Transaction<'_>,
    machine_id: Uuid,
    only: Option<Uuid>,
) -> Result<Vec<Candidate>, TransactionError> {
    let rows = tx
        .query(
            "SELECT ar.id, ar.provider, ar.started_at, ar.child_session_id, ar.pid,
                    ar.timeout_seconds, ar.model, ar.agent_name,
                    EXTRACT(EPOCH FROM (now() - ar.started_at))::double precision AS age,
                    ar.pending_terminal_action, ar.pending_terminal_reason,
                    ar.termination_requested_at, ar.result, ar.capture_id, ar.capture_revision,
                    t.id AS terminal_id, t.attempt_generation, t.host_epoch,
                    -- A child's counter hides the run's own, as in Python's live-stat overlay.
                    COALESCE(s.tool_call_count, ar.tool_calls_count, 0) AS live_tool_calls,
                    COALESCE(s.turn_count, ar.turns_used, 0) AS live_turns,
                    GREATEST(s.tool_call_count, ar.tool_calls_count, 0) AS tool_calls,
                    GREATEST(s.turn_count, ar.turns_used, 0) AS turns,
                    s.id AS child_id, COALESCE(s.message_count, 0) AS messages,
                    COALESCE(s.context_injected, FALSE) AS context_injected,
                    NULLIF(s.transcript_path, '') AS transcript_path,
                    COALESCE(s.transcript_processed, FALSE) AS transcript_processed,
                    s.created_at AS child_created_at, s.updated_at AS child_updated_at
             FROM agent_runs ar
             LEFT JOIN terminals t ON t.id = ar.terminal_id
             LEFT JOIN sessions s ON s.id = ar.child_session_id
             WHERE ar.status IN ('pending', 'running')
               AND ar.machine_id = $1
               AND ($2::uuid IS NULL OR ar.id = $2)
               AND (t.id IS NULL OR (t.agent_run_id = ar.id AND t.machine_id = ar.machine_id))
               AND (ar.resume_metadata_json -> 'reconciliation_pending')
                   IS DISTINCT FROM 'true'::jsonb
               AND COALESCE(ar.resume_metadata_json ->> 'daemon_stop_resume_phase', '')
                   NOT IN ('prepared', 'launch_requested', 'runtime_persisted')
               AND (COALESCE(ar.resume_metadata_json ->> 'execution_mode', '') = 'interactive'
                    OR NOT EXISTS (SELECT 1 FROM tasks
                                   WHERE tasks.id = ar.task_id
                                     AND tasks.closed_at IS NOT NULL))
             ORDER BY ar.started_at, ar.id",
            &[&machine_id, &only],
        )
        .await?;
    Ok(rows.iter().map(candidate).collect())
}

fn candidate(row: &Row) -> Candidate {
    let pid: Option<i32> = row.get("pid");
    let terminal: Option<Uuid> = row.get("terminal_id");
    let action: Option<&str> = row.get("pending_terminal_action");
    let intent = Intent {
        action: action.and_then(TerminalAction::parse),
        reason: row.get("pending_terminal_reason"),
        requested_at: row.get("termination_requested_at"),
    };
    let age: Option<f64> = row.get("age");
    Candidate {
        id: row.get("id"),
        provider: row.get("provider"),
        attempt: Attempt {
            started_at: row.get("started_at"),
            child: row.get("child_session_id"),
            pid: pid.filter(|pid| *pid != 0),
            terminal: terminal.map(|terminal| (terminal, row.get("attempt_generation"))),
        },
        host_epoch: row.get("host_epoch"),
        timeout: row.get("timeout_seconds"),
        age,
        intent: (intent.action.is_some()
            || intent.reason.is_some()
            || intent.requested_at.is_some())
        .then_some(intent),
        stall: age.and_then(|age| stall(row, age)),
        counters: [row.get("tool_calls"), row.get("turns")],
        state: CaptureState {
            result: row.get("result"),
            capture_id: row.get("capture_id"),
            capture_revision: row.get("capture_revision"),
        },
    }
}

/// `bootstrap_accounting_stall_error` in `src/gobby/agents/agent_health.py`, without its test
/// for output. `None` when the run has no child session or any counter moved.
fn stall(row: &Row, age: f64) -> Option<String> {
    let child: Uuid = row.get::<_, Option<Uuid>>("child_id")?;
    let counted = |column: &str| row.get::<_, i32>(column) > 0;
    if counted("live_tool_calls") || counted("live_turns") || counted("messages") {
        return None;
    }
    let text = |column: &str, missing| {
        row.get::<_, Option<&str>>(column)
            .filter(|text| !text.is_empty())
            .unwrap_or(missing)
    };
    let flag = |column: &str| if row.get(column) { "True" } else { "False" };
    let time = |column: &str| isoformat(&row.get(column)).replace('T', " ");
    let terminal = row
        .get::<_, Option<Uuid>>("terminal_id")
        .map_or_else(|| "none".to_owned(), |terminal| terminal.to_string());
    let pid = row
        .get::<_, Option<i32>>("pid")
        .filter(|pid| *pid != 0)
        .map_or_else(|| "none".to_owned(), |pid| pid.to_string());
    Some(format!(
        "Provider bootstrap/accounting stall: terminal output was visible but Gobby session \
         accounting stayed at zero after {age:.0}s (provider={}, model={}, agent={}, run_id={}, \
         child_session_id={child}, terminal_id={terminal}, pid={pid}, context_injected={}, \
         message_count=0, turn_count=0, tool_call_count=0, transcript_path={}, \
         transcript_processed={}, session_created_at={}, session_updated_at={})",
        row.get::<_, &str>("provider"),
        text("model", "unknown"),
        text("agent_name", "unknown"),
        row.get::<_, Uuid>("id"),
        flag("context_injected"),
        text("transcript_path", "missing"),
        flag("transcript_processed"),
        time("child_created_at"),
        time("child_updated_at"),
    ))
}

/// The intent to carry out, read or stored while the run was locked.
struct Admission {
    action: TerminalAction,
    reason: Option<String>,
    requested_at: Option<SystemTime>,
    state: CaptureState,
    incarnation: Option<TerminalIncarnation>,
    counters: [i32; 2],
}

/// Lock the run, its terminal and its child session, in the order every ending takes them, and
/// check it again. `own` is stored as the run's intent; without it the stored intent is read,
/// since a writer can replace the action and keep the request time. `None` when the run is no
/// longer the one selected, when its terminal is not proven to be its own on this machine, or
/// when its stored intent was for a replaced attempt, which withdraws the intent.
async fn admit(
    tx: &Transaction<'_>,
    machine_id: Uuid,
    run: &Candidate,
    own: Option<&(TerminalAction, String)>,
) -> Result<Option<Admission>, RunReadError> {
    let Some(row) = tx
        .query_opt(
            "SELECT terminal_id, child_session_id FROM agent_runs WHERE id = $1 FOR UPDATE",
            &[&run.id],
        )
        .await?
    else {
        return Ok(None);
    };
    if let Some(terminal) = row.get::<_, Option<Uuid>>(0) {
        get_for_update(tx, terminal).await?;
    }
    if let Some(child) = row.get::<_, Option<Uuid>>(1) {
        tx.execute("SELECT 1 FROM sessions WHERE id = $1 FOR UPDATE", &[&child])
            .await?;
    }
    let Some(current) = select(tx, machine_id, Some(run.id)).await?.pop() else {
        return Ok(None);
    };
    if current.attempt != run.attempt {
        return Ok(None);
    }
    let incarnation = current.incarnation();
    let counters = current.counters;
    let Some((action, reason)) = own else {
        // An intent for a replaced attempt ends nothing.
        if withdraw_replaced_intent(tx, run.id).await? {
            return Ok(None);
        }
        let selected = run.intent.as_ref().map(|intent| intent.requested_at);
        let admission = current
            .intent
            .filter(|intent| Some(intent.requested_at) == selected)
            .and_then(|intent| {
                Some(Admission {
                    action: intent.action?,
                    reason: intent.reason,
                    requested_at: intent.requested_at,
                    state: current.state,
                    incarnation,
                    counters,
                })
            });
        if admission.is_some() {
            // What the intent did not name yet is now this attempt's, for every later pass.
            bind_intent(tx, run.id).await?;
        }
        return Ok(admission);
    };
    if current.intent != run.intent {
        return Ok(None);
    }
    let intent = TerminationIntent {
        run_id: run.id,
        action: *action,
        reason: Some(reason),
        result_prefix: None,
    };
    let IntentOutcome::Recorded(state) = store_intent(tx, &intent).await? else {
        return Ok(None);
    };
    let requested_at = bind_intent(tx, run.id).await?;
    Ok(Some(Admission {
        action: *action,
        reason: Some(reason.clone()),
        requested_at,
        state,
        incarnation,
        counters,
    }))
}

pub(crate) async fn is_active(pool: &Pool, run_id: Uuid) -> Result<bool, RunReadError> {
    pool.read_snapshot(async |tx| {
        let row = tx
            .query_opt("SELECT status FROM agent_runs WHERE id = $1", &[&run_id])
            .await?;
        let status = row.map(|row| status_from_stored(row.get(0))).transpose()?;
        Ok(matches!(
            status,
            Some(RunStatus::Pending | RunStatus::Running)
        ))
    })
    .await
}

/// The last lines the terminal shows. One that cannot be read shows nothing.
async fn last_lines(terminal: &dyn RunTerminal, bound: &TerminalIncarnation) -> String {
    let Ok(Held::Attempt(Some(output))) = terminal.capture(Some(bound)).await else {
        return String::new();
    };
    let lines: Vec<&str> = output.text.lines().collect();
    lines[lines.len().saturating_sub(SNAPSHOT_LINES)..].join("\n")
}

/// The kind of a failed stop, which a log may show where the failure itself may not.
pub const fn failure_kind(failure: &StopFailure) -> &'static str {
    match failure {
        StopFailure::NotFound => "the run is gone",
        StopFailure::NotActive { .. } => "the run already ended",
        StopFailure::Storage(_) => "the run could not be read or changed",
        StopFailure::CaptureConflict => "the run changed before its stop",
        StopFailure::NotDispatched => "the run stayed locked, so no stop was sent",
        StopFailure::WatchdogIneligible => "the run ceased to be eligible for recovery",
        StopFailure::Presence(_) => "the host did not say whether the terminal is there",
        StopFailure::Stop(_) => "the terminal did not stop",
        StopFailure::StopUncertain => "the outcome of the stop is unknown",
        StopFailure::OtherAttempt => "the host holds another attempt of the terminal",
        StopFailure::Ending(_) => "the ending could not be stored",
    }
}
