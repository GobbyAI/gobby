//! The dormant hub-owned R4 pass over the native report inbox.

use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, TimeDelta, Utc};
use gobby_agents::runs::RunReadError;
use gobby_agents::runs::completion::{CompletionDelivery, CompletionHandoff};
use gobby_core::family::ConfigEpoch;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::TransactionError;
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::repository::{self, State, Terminal};
use serde_json::Value;
use tokio::sync::{Mutex, watch};
use uuid::Uuid;

use super::HubNodes;
use super::remote_reconcile::{
    AbsentSettlement, ReconcilableTerminal, ReconcileDecision, RemoteReconcile, RemoteSweep,
    SweepRun, TerminalKey, TerminalState, fence_stop_epoch, provider_exits_without_session_end,
    select_absent_settlement,
};
use super::remote_reconcile_effects::{
    AbsentTerminal, DeadReasonInputs, apply_absent_started, apply_fence_stopped,
    apply_pending_unlaunched_exit, apply_spawn_identity, hold_absent_without_epoch,
};
use super::report_inbox::{NodeReportInbox, TakenReport};
use crate::completion_delivery::native::live_port_installed;
use crate::node_commands::{
    CONTRACT_VERSION, CancelSignal, CommandFrame, CommandTag, ReplyFrame, StopExactCommand,
    StopExactCommandName, StopExactPayload,
};
use crate::periodic::natives::{NativeContext, NativeEntry};
use crate::periodic::registry::{
    AttemptContext, Cadence, GroupOrigin, GroupSpec, NativeFuture, NativeOutcome, NativeStep,
    NativeStop, SegmentSpec,
};
use crate::periodic::run_lease::RunLease;

const JOB: &str = "remote-run-reconcile";
const CUT: &str = "CP-WAVE5-CUT";
const STOP_TIMEOUT_SECONDS: u64 = 5;

pub(crate) const ENTRY: NativeEntry =
    NativeEntry::generation(JOB, JOB, None, true, group, construct).cut(CUT, cut_active);

fn cut_active(id: &str, context: &NativeContext<'_>) -> bool {
    // The worker's startup recovery skips foreign runs. Reconcile needs the native
    // completion owner to recover their retained subscribers after admission closes.
    id == CUT && context.family.is_some_and(live_port_installed)
}

fn group() -> GroupSpec {
    GroupSpec {
        group: JOB.into(),
        origin: GroupOrigin::GenerationNative,
        segments: vec![SegmentSpec::Native {
            step: JOB.into(),
            skip_rest_on_error: true,
            error_scope: JOB.into(),
        }],
        slots: Vec::new(),
        node_slots: None,
        hub_only: true,
        iteration_timeout: None,
        cadence: Cadence {
            first_run: Duration::from_secs(5),
            next: Duration::from_secs(30),
        },
    }
}

fn construct(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let refused = |input| io::Error::other(format!("remote reconcile requires {input}"));
    let family = context.family.ok_or_else(|| refused("a hub context"))?;
    let fence = context.fence.ok_or_else(|| refused("a lease fence"))?;
    let pool = family
        .serve_pool()
        .ok_or_else(|| refused("the serve pool"))?;
    let lease = RunLease::new(pool, fence).ok_or_else(|| refused("the armed serve pool"))?;
    let machine = read_machine_id_from_home(context.home)
        .ok()
        .and_then(|id| id.parse::<Uuid>().ok())
        .filter(|id| !id.is_nil())
        .ok_or_else(|| refused("the hub machine ID"))?;
    let inbox = family
        .extension()
        .ok_or_else(|| refused("the report inbox"))?;
    let nodes = family
        .extension()
        .ok_or_else(|| refused("the hub node registry"))?;
    let completion = family
        .extension::<Arc<dyn CompletionDelivery>>()
        .as_deref()
        .cloned()
        .ok_or_else(|| refused("the completion owner"))?;
    let sessions = crate::front_door::hook_runtime::policy::status_sink(family)
        .ok_or_else(|| refused("the session status sink"))?;
    Ok(Arc::new(Step(Arc::new(Job {
        lease,
        machine,
        inbox,
        nodes,
        completion,
        sessions,
        config: family.subscribe_config(),
        clock: context.clock.unwrap_or(SystemTime::now),
        history: Mutex::default(),
    }))))
}

struct Step(Arc<Job>);

struct Job {
    lease: RunLease,
    machine: Uuid,
    inbox: Arc<NodeReportInbox>,
    nodes: Arc<HubNodes>,
    completion: Arc<dyn CompletionDelivery>,
    sessions: StatusSink,
    config: watch::Receiver<ConfigEpoch>,
    clock: fn() -> SystemTime,
    history: Mutex<History>,
}

#[derive(Default)]
struct History {
    reports: RemoteReconcile,
    sweep: RemoteSweep,
}

#[derive(Clone, Copy)]
struct Timing {
    now: DateTime<Utc>,
    in_doubt: TimeDelta,
    stop_timeout_ms: u64,
}

impl NativeStep for Step {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        self.run_attempt(stop, None)
    }

    fn run_attempt(&self, stop: NativeStop, attempt: Option<&AttemptContext>) -> NativeFuture {
        let job = Arc::clone(&self.0);
        let (epoch, anchor) = attempt.map_or_else(
            || (job.config.borrow().clone(), (job.clock)()),
            |attempt| (attempt.epoch.clone(), attempt.utc_anchor),
        );
        Box::pin(job.lease.clone().run(async move {
            match job.pass(&stop, anchor.into(), &epoch).await {
                Ok(count) => NativeOutcome {
                    ok: true,
                    error: None,
                    next_delay: None,
                    count: Some(count),
                },
                Err(_) => NativeOutcome {
                    ok: false,
                    error: Some("remote run reconciliation failed".into()),
                    next_delay: None,
                    count: None,
                },
            }
        }))
    }
}

impl Job {
    async fn pass(
        &self,
        stop: &NativeStop,
        now: DateTime<Utc>,
        epoch: &ConfigEpoch,
    ) -> Result<u64> {
        let timing = Timing {
            now,
            in_doubt: in_doubt(epoch)?,
            stop_timeout_ms: stop_timeout_ms(epoch)?,
        };
        let mut history = self.history.lock().await;
        if *stop.0.borrow() {
            return Ok(0);
        }
        self.check_authority().await?;
        if *stop.0.borrow() {
            return Ok(0);
        }
        let mut settled = 0;
        let mut failure = None;
        for (machine_id, report) in self.inbox.take() {
            let Ok(machine) = machine_id.parse::<Uuid>() else {
                continue;
            };
            if machine == self.machine || machine.is_nil() {
                continue;
            }
            match self
                .reconcile(machine, report, &mut history, timing, stop)
                .await
            {
                Ok(count) => settled += count,
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
        }
        failure.map_or(Ok(settled), Err)
    }

    async fn check_authority(&self) -> Result<()> {
        self.lease.capture()?;
        self.lease
            .pool()
            .fenced_transaction(None, async |_| Ok::<_, RunReadError>(()))
            .await?;
        Ok(())
    }

    async fn reconcile(
        &self,
        machine: Uuid,
        report: TakenReport,
        history: &mut History,
        timing: Timing,
        stop: &NativeStop,
    ) -> Result<u64> {
        let pool = self.lease.pool();
        let machine_key = machine.to_string();
        let mut settled = 0;
        for exit in &report.exits {
            if apply_pending_unlaunched_exit(pool, self.sessions.clone(), machine, exit)
                .await?
                .is_some_and(|settlement| settlement.cleanup_run)
            {
                self.deliver(exit.run_id.parse()?).await?;
                settled += 1;
            }
        }

        let (terminals, runs) = pool
            .fenced_transaction(None, async |tx| {
                let terminals = repository::list_reconcilable(tx, machine).await?;
                Ok::<_, RunReadError>((terminals, read_runs(tx, machine).await?))
            })
            .await?;
        let candidates: Vec<_> = terminals
            .iter()
            .filter_map(|terminal| Candidate::new(terminal, &runs))
            .collect();
        let by_key: HashMap<_, _> = candidates.iter().map(|row| (row.key(), row)).collect();
        let rows: Vec<_> = candidates.iter().map(Candidate::decision_row).collect();
        for decision in history
            .reports
            .consume(&machine_key, &report.snapshot, &rows)
        {
            match decision {
                ReconcileDecision::RecordSpawnIdentity { agent, host_epoch } => {
                    apply_spawn_identity(pool, machine, agent, host_epoch).await?;
                }
                ReconcileDecision::SettleAbsent(key) => {
                    if let Some(candidate) = by_key.get(&key) {
                        settled += self.settle_absent(machine, candidate, timing, stop).await?;
                    }
                }
            }
        }

        let sweep: Vec<_> = runs.values().map(Run::sweep_row).collect();
        for run_id in history.sweep.pass(&machine_key, &sweep) {
            let run_id = run_id.parse()?;
            if let Some(terminal_id) = runs.get(&run_id).and_then(|run| run.bound_terminal) {
                self.hold_exited(machine, run_id, terminal_id).await?;
            }
        }
        Ok(settled)
    }

    async fn settle_absent(
        &self,
        machine: Uuid,
        candidate: &Candidate<'_>,
        timing: Timing,
        stop: &NativeStop,
    ) -> Result<u64> {
        let terminal = candidate.terminal;
        let row = AbsentTerminal {
            machine_id: machine,
            run_id: candidate.run_id,
            terminal_id: terminal.id,
        };
        let pool = self.lease.pool();
        let attempt = terminal.attempt_generation;
        match select_absent_settlement(
            candidate.key(),
            candidate.state,
            terminal.attempt_started_at,
            timing.now,
            timing.in_doubt,
        ) {
            AbsentSettlement::Wait => Ok(0),
            AbsentSettlement::MarkExited => {
                apply_absent_started(
                    pool,
                    self.sessions.clone(),
                    row,
                    attempt,
                    self.dead_inputs(),
                )
                .await?;
                Ok(0)
            }
            AbsentSettlement::Fence(_) => {
                // Finish the drained report on shutdown without initiating more node I/O.
                if *stop.0.borrow() {
                    return Ok(0);
                }
                if terminal.host_epoch.is_none() {
                    self.lease.capture()?;
                    if !hold_absent_without_epoch(pool, row, attempt).await? {
                        return Ok(0);
                    }
                }
                let current = pool
                    .fenced_transaction(None, async |tx| repository::get(tx, row.terminal_id).await)
                    .await?;
                if !current.is_some_and(|current| {
                    current.machine_id == row.machine_id
                        && current.agent_run_id == Some(row.run_id)
                        && current.state == State::Pending
                        && current.attempt_generation == attempt
                        && current.host_epoch == terminal.host_epoch
                }) || *stop.0.borrow()
                {
                    return Ok(0);
                }
                self.lease.capture()?;
                let Some(reply) = self
                    .stop_exact(row, terminal.host_epoch.as_deref(), timing.stop_timeout_ms)
                    .await
                else {
                    return Ok(0);
                };
                let settled = apply_fence_stopped(
                    pool,
                    self.sessions.clone(),
                    row,
                    attempt,
                    Ok(&reply),
                    self.dead_inputs(),
                )
                .await?;
                if settled.is_some_and(|result| result.run_failed) {
                    self.deliver(row.run_id).await?;
                    return Ok(1);
                }
                Ok(0)
            }
        }
    }

    async fn hold_exited(&self, machine_id: Uuid, run_id: Uuid, terminal_id: Uuid) -> Result<()> {
        let pool = self.lease.pool();
        let terminal = pool
            .fenced_transaction(None, async |tx| repository::get(tx, terminal_id).await)
            .await?;
        if let Some(terminal) = terminal.filter(|row| row.state == State::Exited) {
            let row = AbsentTerminal {
                machine_id,
                run_id,
                terminal_id,
            };
            // An exited row proves the CLI exited. Only independent authority can end the hold.
            apply_absent_started(
                pool,
                self.sessions.clone(),
                row,
                terminal.attempt_generation,
                self.dead_inputs(),
            )
            .await?;
        }
        Ok(())
    }

    async fn stop_exact(
        &self,
        row: AbsentTerminal,
        expected_epoch: Option<&str>,
        timeout_ms: u64,
    ) -> Option<crate::node_commands::ReplyResult> {
        let request_id = Uuid::new_v4();
        let reply = super::internal_api::dispatch(
            Some(&self.nodes),
            row.machine_id,
            request_id,
            CommandFrame::StopExact(StopExactCommand {
                frame_type: CommandTag,
                v: CONTRACT_VERSION,
                request_id: request_id.to_string(),
                command: StopExactCommandName,
                payload: StopExactPayload {
                    run_id: row.run_id.to_string(),
                    terminal_id: row.terminal_id.to_string(),
                    expected_host_epoch: expected_epoch.map(str::to_owned),
                    signal: CancelSignal::Kill,
                },
            }),
            timeout_ms,
        )
        .await;
        let ReplyFrame::Ok(reply) = reply else {
            return None;
        };
        // A null-epoch request can stop a late spawn but cannot prove the original group stopped.
        (expected_epoch.is_some() && fence_stop_epoch(Ok(&reply.result)) == expected_epoch)
            .then_some(reply.result)
    }

    fn dead_inputs(&self) -> DeadReasonInputs {
        DeadReasonInputs {
            hub_machine_id: self.machine,
            completion_unsettled: false,
            exits_without_session_end: provider_exits_without_session_end,
        }
    }

    async fn deliver(&self, run_id: Uuid) -> Result<()> {
        self.check_authority().await?;
        self.completion
            .deliver_completion(CompletionHandoff::Existing {
                run_id,
                message: None,
            })
            .await
            .map_err(|_| anyhow::anyhow!("remote reconcile completion handoff refused"))
    }
}

fn in_doubt(epoch: &ConfigEpoch) -> Result<TimeDelta> {
    let seconds = match epoch.active_values.get("terminals.spawn_in_doubt_seconds") {
        Some(value) => value.as_f64().context("invalid spawn in-doubt seconds")?,
        None => 150.0,
    };
    ensure!(seconds > 0.0, "spawn in-doubt seconds must be positive");
    Ok(TimeDelta::from_std(Duration::try_from_secs_f64(seconds)?)?)
}

fn stop_timeout_ms(epoch: &ConfigEpoch) -> Result<u64> {
    let seconds = match epoch
        .active_values
        .get("node_reports.reconcile_stop_timeout_seconds")
    {
        Some(value) => value.as_u64().context("invalid reconcile stop timeout")?,
        None => STOP_TIMEOUT_SECONDS,
    };
    seconds
        .checked_mul(1_000)
        .filter(|timeout| *timeout > 0)
        .context("reconcile stop timeout is outside the millisecond range")
}

struct Candidate<'a> {
    terminal: &'a Terminal,
    run_id: Uuid,
    run_key: String,
    terminal_key: String,
    state: TerminalState<'a>,
}

impl<'a> Candidate<'a> {
    fn new(terminal: &'a Terminal, runs: &HashMap<Uuid, Run>) -> Option<Self> {
        let run_id = terminal.agent_run_id?;
        if runs.get(&run_id).is_some_and(|run| run.protected) {
            return None;
        }
        let state = match terminal.state {
            State::Pending => TerminalState::Pending,
            State::Live | State::Orphaned => TerminalState::Started {
                host_epoch: terminal.host_epoch.as_deref(),
            },
            State::Exited => return None,
        };
        Some(Self {
            terminal,
            run_id,
            run_key: run_id.to_string(),
            terminal_key: terminal.id.to_string(),
            state,
        })
    }

    fn key(&self) -> TerminalKey<'_> {
        TerminalKey {
            run_id: &self.run_key,
            terminal_id: &self.terminal_key,
        }
    }

    fn decision_row(&self) -> ReconcilableTerminal<'_> {
        ReconcilableTerminal {
            key: self.key(),
            state: self.state,
            recovery_protected: false,
        }
    }
}

struct Run {
    key: String,
    protected: bool,
    child: Option<Uuid>,
    bound_terminal: Option<Uuid>,
    terminal_states: Vec<State>,
}

impl Run {
    fn sweep_row(&self) -> SweepRun<'_> {
        SweepRun {
            run_id: &self.key,
            recovery_protected: self.protected,
            has_child_session: self.child.is_some(),
            terminals: &self.terminal_states,
        }
    }
}

async fn read_runs(
    tx: &gobby_core::postgres_pool::Transaction<'_>,
    machine: Uuid,
) -> Result<HashMap<Uuid, Run>, RunReadError> {
    tx.query(
        "SELECT ar.id, ar.resume_metadata_json, ar.child_session_id, ar.terminal_id,
                ARRAY(SELECT t.state::text FROM terminals t WHERE t.session_id = ar.child_session_id)
         FROM agent_runs ar WHERE ar.machine_id = $1 AND ar.status IN ('queued', 'pending', 'running')",
        &[&machine],
    ).await?.into_iter().map(|row| {
        let id: Uuid = row.try_get(0).map_err(TransactionError::from)?;
        let metadata: Option<Value> = row.try_get(1).map_err(TransactionError::from)?;
        let child = row.try_get(2).map_err(TransactionError::from)?;
        let bound_terminal = row.try_get(3).map_err(TransactionError::from)?;
        let states: Vec<String> = row.try_get(4).map_err(TransactionError::from)?;
        let terminal_states = states.iter().map(|state| match state.as_str() {
            "exited" => State::Exited,
            _ => State::Pending,
        }).collect();
        Ok((id, Run { key: id.to_string(), protected: recovery_protected(metadata), child, bound_terminal, terminal_states }))
    }).collect()
}

fn recovery_protected(metadata: Option<Value>) -> bool {
    let metadata = match metadata {
        Some(Value::String(encoded)) => match serde_json::from_str(&encoded) {
            Ok(value) => value,
            Err(_) => return true,
        },
        Some(value) => value,
        None => return false,
    };
    match metadata {
        Value::Null => false,
        Value::Object(fields) => {
            fields.get("reconciliation_pending") == Some(&Value::Bool(true))
                || matches!(
                    fields
                        .get("daemon_stop_resume_phase")
                        .and_then(Value::as_str),
                    Some("prepared" | "launch_requested" | "runtime_persisted")
                )
        }
        _ => true,
    }
}
