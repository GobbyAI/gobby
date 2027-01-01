//! Stores a run's terminal output, then stops the terminal, as `capture_then_kill_async` does
//! in `src/gobby/agents/capture.py`.
//!
//! Dormant. No host binds [`RunTerminal`] yet. Nothing may call [`terminate_run`] until the
//! caller hands each run it ended to the daemon's completion deliverer after commit, which
//! also revokes the run's credentials, as Python's terminal transition does.
//! The capture runs outside the write fence. The stop runs inside it, holding the run row from
//! its last check through the host stop.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::repository::{Terminal, get_for_update};
use tokio::time::{Instant, timeout_at};
use tokio_postgres::error::SqlState;
use uuid::Uuid;

use crate::effects::EffectFailure;
use crate::release::{release_clone, release_session_worktrees};
use crate::runs::completion::ComposedResult;
use crate::runs::{RunReadError, RunStatus, TerminalAction};
use crate::termination::{
    Admitted, CaptureState, IntentOutcome, RunEnding, SandboxViolations, TerminalCapture,
    TerminationIntent, bind_intent, status_from_stored, store_capture_as, store_ending,
    store_intent, superseded, superseded_in,
};

/// A terminal's full text, and how much of it the host dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedOutput {
    pub text: String,
    pub truncated: bool,
    /// `None` when the host could not count them.
    pub dropped_bytes: Option<u64>,
    pub total_bytes: Option<u64>,
}

/// The terminal attempt a host effect is bound to, read under the terminal row's lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalIncarnation {
    pub terminal_id: Uuid,
    pub attempt_generation: i32,
    /// Routing only, as `terminate` in `src/gobby/terminals/native_runtime.py` uses it: the
    /// host's current epoch stops by host id, and a stale or missing one takes the proven
    /// reap. A host never refuses an effect on it.
    pub host_epoch: Option<String>,
}

impl From<&Terminal> for TerminalIncarnation {
    fn from(terminal: &Terminal) -> Self {
        Self {
            terminal_id: terminal.id,
            attempt_generation: terminal.attempt_generation,
            host_epoch: terminal.host_epoch.clone(),
        }
    }
}

/// What the host found under the terminal's id. Only a bound call can get `OtherAttempt`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Held<T> {
    Attempt(T),
    /// The host holds another attempt of the terminal, so it did nothing.
    OtherAttempt,
}

/// One run's terminal, on the machine that owns it. `bound` names the attempt an effect is
/// for. `None` is an unbound call, which acts on whatever the host holds under the id.
pub trait RunTerminal: Send + Sync {
    /// Whether the host still holds the terminal.
    fn present<'a>(
        &'a self,
        bound: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<bool>, EffectFailure>>;

    /// The terminal's output, or `None` when the host returned none.
    fn capture<'a>(
        &'a self,
        bound: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<Option<CapturedOutput>>, EffectFailure>>;

    /// Stops the terminal, settling the stop within `deadline` at the effect boundary. One
    /// stop per bound attempt runs at a time: while an earlier one can still take effect, the
    /// call dispatches nothing and answers that stop's outcome.
    fn stop<'a>(
        &'a self,
        bound: Option<&'a TerminalIncarnation>,
        deadline: Duration,
    ) -> BoxFut<'a, Result<Held<StopOutcome>, EffectFailure>>;
}

/// How a host settled a stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    /// The terminal stopped.
    Confirmed,
    /// The stop was withdrawn, and the host guarantees it can have no later effect.
    Cancelled,
    /// The stop was dispatched, and whether it took effect or still can is unknown.
    Uncertain,
}

/// The longest an admitted stop holds the run row, through its release.
pub const STOP_CEILING: Duration = Duration::from_secs(4);

/// The deadline a host is given to settle a stop, leaving the rest of [`STOP_CEILING`] for
/// the row lock, the presence checks and the release.
pub const HOST_DEADLINE: Duration = Duration::from_millis(2_500);

/// How long past [`HOST_DEADLINE`] the host's answer is still awaited: the host enforces
/// the deadline at its effect boundary, and the grace covers the answer's trip back, so an
/// answer given in time is not taken as lost.
const HOST_GRACE: Duration = Duration::from_millis(250);

/// The part of [`STOP_CEILING`] kept back before the stop is dispatched, for the commit
/// that releases the run row, so the release still lands inside the ceiling.
const RELEASE_MARGIN: Duration = Duration::from_millis(500);

/// The terminal of a run that has none: absent, with no output, and no call reaches a host.
pub(crate) struct NoTerminal;

impl RunTerminal for NoTerminal {
    fn present<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<bool>, EffectFailure>> {
        Box::pin(std::future::ready(Ok(Held::Attempt(false))))
    }

    fn capture<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
    ) -> BoxFut<'a, Result<Held<Option<CapturedOutput>>, EffectFailure>> {
        Box::pin(std::future::ready(Ok(Held::Attempt(None))))
    }

    fn stop<'a>(
        &'a self,
        _: Option<&'a TerminalIncarnation>,
        _: Duration,
    ) -> BoxFut<'a, Result<Held<StopOutcome>, EffectFailure>> {
        Box::pin(std::future::ready(Ok(Held::Attempt(
            StopOutcome::Cancelled,
        ))))
    }
}

/// How a terminal came to be gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopEffect {
    Killed,
    AlreadyAbsent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoppedTerminal {
    pub effect: StopEffect,
    /// The text captured by this call, or the note stored in its place when capture failed.
    pub captured: Option<String>,
}

/// Why a termination did not finish.
#[derive(Debug)]
pub enum StopFailure {
    NotFound,
    /// The run is not pending or running.
    NotActive {
        status: RunStatus,
    },
    /// The intent or the capture could not be stored, so nothing was stopped.
    Storage(RunReadError),
    /// Another capture took the slot, or the admitted run changed before the stop, so
    /// nothing was stopped.
    CaptureConflict,
    /// The run row was not held with time left to dispatch the stop inside
    /// [`STOP_CEILING`], so nothing was stopped and the intent stays.
    NotDispatched,
    /// The recovery guard refused before dispatch. The watchdog may withdraw its own intent.
    WatchdogIneligible,
    /// The host could not say whether the terminal is there.
    Presence(EffectFailure),
    /// The host failed to stop the terminal, or it outlived the stop.
    Stop(Option<EffectFailure>),
    /// The terminal is still there and the stop's outcome is unknown, so no other stop is
    /// dispatched until the host settles it.
    StopUncertain,
    /// A bound call found the host holding another attempt, so nothing more was stored or
    /// stopped.
    OtherAttempt,
    /// The terminal is gone, but the run's ending could not be stored.
    Ending(RunReadError),
}

#[derive(Debug, Clone, Copy)]
pub struct RunTermination<'a> {
    pub intent: TerminationIntent<'a>,
    /// Stored for a completed run. A cancelled run stores the intent's reason.
    pub terminal_reason: Option<&'a str>,
    /// The closed task's details, appended once to a completed run's result.
    pub close_details: Option<&'a str>,
    /// Tool calls, then turns. A cancelled run keeps its stored counts.
    pub counters: [i32; 2],
    /// `None` when the run has no trusted violation log, which keeps a stored count.
    pub sandbox_violations: Option<SandboxViolations>,
    /// Terminals whose spawn is still in doubt, which keep their state.
    pub held_terminals: &'a [Uuid],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndedRun {
    /// The stored status, which another writer may have set first.
    pub status: RunStatus,
    /// Whether this call stored that status.
    pub ended_here: bool,
    pub effect: StopEffect,
}

/// The ended row's facts that decide the claim release and what the waiters are told.
#[derive(Debug)]
pub(crate) struct StoredEnding {
    pub error: Option<String>,
    pub terminal_reason: Option<String>,
    pub task_id: Option<Uuid>,
    pub child_session_id: Option<Uuid>,
}

/// Records the intent, stores the terminal's output and stops the terminal. The run stays
/// active, with its intent, for the caller to end.
pub async fn capture_then_stop(
    pool: &Pool,
    terminal: &dyn RunTerminal,
    intent: &TerminationIntent<'_>,
) -> Result<StoppedTerminal, StopFailure> {
    stop_attempt(pool, terminal, intent)
        .await
        .map(|(stopped, _)| stopped)
}

/// The run instance a stop was recorded for, and the attempt its terminal held. `None` when the
/// run has no terminal row, which leaves no attempt to bind.
struct Attempt {
    admitted: Admitted,
    incarnation: Option<TerminalIncarnation>,
}

/// [`capture_then_stop`], which also returns the attempt it stopped.
async fn stop_attempt(
    pool: &Pool,
    terminal: &dyn RunTerminal,
    intent: &TerminationIntent<'_>,
) -> Result<(StoppedTerminal, Attempt), StopFailure> {
    let (state, attempt) = pool
        .fenced_transaction(None, async |tx| admit(tx, intent).await)
        .await
        .map_err(StopFailure::Storage)??;
    // A run with no terminal has no attempt to bind, so no call reaches the host.
    let terminal: &dyn RunTerminal = if attempt.incarnation.is_some() {
        terminal
    } else {
        &NoTerminal
    };
    let stopped = stop_recorded(
        pool,
        terminal,
        intent,
        state,
        &attempt.admitted,
        attempt.incarnation.as_ref(),
    )
    .await?;
    Ok((stopped, attempt))
}

/// Stores `intent` for the run instance and the terminal attempt it locks. A terminal row of
/// another run or machine is refused before anything is stored.
async fn admit(
    tx: &Transaction<'_>,
    intent: &TerminationIntent<'_>,
) -> Result<Result<(CaptureState, Attempt), StopFailure>, RunReadError> {
    let Some(row) = tx
        .query_opt(
            "SELECT status, machine_id, terminal_id, started_at, child_session_id
             FROM agent_runs WHERE id = $1 FOR UPDATE",
            &[&intent.run_id],
        )
        .await?
    else {
        return Ok(Err(StopFailure::NotFound));
    };
    let status = status_from_stored(row.get(0))?;
    if !matches!(status, RunStatus::Pending | RunStatus::Running) {
        return Ok(Err(StopFailure::NotActive { status }));
    }
    let terminal_id: Option<Uuid> = row.get(2);
    let locked = match terminal_id {
        Some(terminal_id) => get_for_update(tx, terminal_id).await?,
        None => None,
    };
    if locked.as_ref().is_some_and(|terminal| {
        terminal.machine_id != row.get::<_, Uuid>(1) || terminal.agent_run_id != Some(intent.run_id)
    }) {
        return Ok(Err(StopFailure::OtherAttempt));
    }
    let state = match store_intent(tx, intent).await? {
        IntentOutcome::Recorded(state) => state,
        IntentOutcome::NotActive { status } => return Ok(Err(StopFailure::NotActive { status })),
        IntentOutcome::NotFound => return Ok(Err(StopFailure::NotFound)),
    };
    // The intent outlives this call when the stop fails or the daemon goes, so it names its
    // attempt.
    bind_intent(tx, intent.run_id).await?;
    let attempt = Attempt {
        admitted: Admitted {
            terminal_id,
            started_at: row.get(3),
            child_session: Some(row.get(4)),
            // Another writer's ending clears the request time. The terminal is still stopped
            // then, and that ending stands.
            requested_at: None,
        },
        incarnation: locked.as_ref().map(TerminalIncarnation::from),
    };
    Ok(Ok((state, attempt)))
}

/// The rest of [`capture_then_stop`], once the intent is recorded with `state`. A capture made
/// after the run became another instance than `admitted` is not stored, so nothing is stopped
/// and the call fails with [`StopFailure::CaptureConflict`]; so does a stop once the admitted
/// run has changed, which [`fenced_stop`] checks with the run row held through the stop. With
/// `bound`, every host call names that attempt, and the first that finds another one fails
/// the call with [`StopFailure::OtherAttempt`].
pub(crate) async fn stop_recorded(
    pool: &Pool,
    terminal: &dyn RunTerminal,
    intent: &TerminationIntent<'_>,
    state: CaptureState,
    admitted: &Admitted,
    bound: Option<&TerminalIncarnation>,
) -> Result<StoppedTerminal, StopFailure> {
    stop_recorded_guarded(
        pool,
        terminal,
        intent,
        state,
        admitted,
        bound,
        &mut async || true,
    )
    .await
    .map(|(stopped, _)| stopped)
}

pub(crate) async fn stop_recorded_guarded(
    pool: &Pool,
    terminal: &dyn RunTerminal,
    intent: &TerminationIntent<'_>,
    state: CaptureState,
    admitted: &Admitted,
    bound: Option<&TerminalIncarnation>,
    still_eligible: &mut impl AsyncFnMut() -> bool,
) -> Result<(StoppedTerminal, bool), StopFailure> {
    let present = is_present(terminal, bound).await?;
    let has_result = state
        .result
        .as_deref()
        .is_some_and(|result| !result.trim().is_empty());
    let wanted = intent.action != TerminalAction::Complete || !has_result;
    let mut captured = None;
    let mut stored = false;
    if wanted && (present || state.capture_id.is_none()) {
        let (output, failed) = match terminal.capture(bound).await {
            Ok(Held::Attempt(Some(output))) => (output, false),
            Ok(Held::Attempt(None)) => (failure_note("capture-pane returned no output"), true),
            Ok(Held::OtherAttempt) => return Err(StopFailure::OtherAttempt),
            Err(failure) => (failure_note(&failure.code), true),
        };
        // The output of an attempt that was replaced meanwhile is not stored.
        is_present(terminal, bound).await?;
        if !still_eligible().await {
            return Err(StopFailure::WatchdogIneligible);
        }
        // A capture stored earlier outlives a later failure to read the terminal. Python keeps
        // it only once the terminal is gone (`src/gobby/agents/capture.py`).
        if !failed || state.capture_id.is_none() {
            let capture = TerminalCapture {
                text: &output.text,
                truncated: output.truncated,
                dropped_bytes: output.dropped_bytes,
                total_bytes: output.total_bytes,
            };
            store_capture_as(pool, intent.run_id, &state, &capture, Some(admitted))
                .await
                .map_err(StopFailure::Storage)?
                .ok_or(StopFailure::CaptureConflict)?;
            stored = true;
        }
        captured = Some(output.text);
    }
    // Presence is read before the run row is held, so a host that writes the run while it
    // answers cannot wait on this call's own lock; only an unconfirmed stop reads it again
    // inside the hold.
    let present = is_present(terminal, bound).await?;
    let effect = if present {
        fenced_stop(
            pool,
            terminal,
            intent.run_id,
            admitted,
            bound,
            still_eligible,
        )
        .await?
    } else if !stored
        && superseded(pool, intent.run_id, admitted)
            .await
            .map_err(StopFailure::Storage)?
    {
        // With no capture stored, the intent was the last fenced write.
        return Err(StopFailure::CaptureConflict);
    } else {
        StopEffect::AlreadyAbsent
    };
    Ok((StoppedTerminal { effect, captured }, present))
}

/// Stops an admitted run's present terminal while its run row is held, so no run write
/// lands between the last check and the stop. The hold, the stop and the release together
/// stay inside [`STOP_CEILING`]: the write fence and the row lock wait only until the time
/// the host needs is all that is left, the stop is not dispatched after that, the host's
/// answer is awaited within the ceiling less [`RELEASE_MARGIN`], and past the ceiling the
/// transaction is dropped. The ceiling bounds this call's wait. The release reaches the
/// server afterwards, asynchronously: the dropped transaction's driver queues its rollback,
/// or mid-commit the pool discards the connection.
async fn fenced_stop(
    pool: &Pool,
    terminal: &dyn RunTerminal,
    run_id: Uuid,
    admitted: &Admitted,
    bound: Option<&TerminalIncarnation>,
    still_eligible: &mut impl AsyncFnMut() -> bool,
) -> Result<StopEffect, StopFailure> {
    let ceiling = Instant::now() + STOP_CEILING;
    let release_by = ceiling - RELEASE_MARGIN;
    let dispatch_by = release_by - (HOST_DEADLINE + HOST_GRACE);
    let dispatched = AtomicBool::new(false);
    let entered = AtomicBool::new(false);
    // The write fence's wait ends at the same time, so a fence wait ended there leaves
    // nothing waiting in the server and is not dispatched.
    let fenced = pool.fenced_transaction_until(dispatch_by, None, async |tx| {
        entered.store(true, Ordering::Relaxed);
        let wait = dispatch_by.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            return Ok(Err(StopFailure::NotDispatched));
        }
        // Our own lock deadline ends the wait with 55P03, so the pool rolls back and the
        // intent stays, with no host call. At least 1ms, since 0 turns the deadline off.
        let lock_timeout = format!("{}ms", wait.as_millis().max(1));
        tx.execute(
            "SELECT set_config('lock_timeout', $1, true)",
            &[&lock_timeout],
        )
        .await?;
        if superseded_in(tx, run_id, admitted, true).await? {
            return Ok(Err(StopFailure::CaptureConflict));
        }
        if !still_eligible().await {
            return Ok(Err(StopFailure::WatchdogIneligible));
        }
        let now = Instant::now();
        if now >= dispatch_by {
            return Ok(Err(StopFailure::NotDispatched));
        }
        dispatched.store(true, Ordering::Relaxed);
        let answer_by = release_by.min(now + HOST_DEADLINE + HOST_GRACE);
        let outcome = match timeout_at(answer_by, terminal.stop(bound, HOST_DEADLINE)).await {
            Err(_) => return Ok(Err(StopFailure::StopUncertain)),
            Ok(Err(failure)) => return Ok(Err(StopFailure::Stop(Some(failure)))),
            Ok(Ok(Held::OtherAttempt)) => return Ok(Err(StopFailure::OtherAttempt)),
            Ok(Ok(Held::Attempt(outcome))) => outcome,
        };
        if outcome == StopOutcome::Confirmed {
            return Ok(Ok(StopEffect::Killed));
        }
        let unsettled = if outcome == StopOutcome::Uncertain {
            StopFailure::StopUncertain
        } else {
            StopFailure::Stop(None)
        };
        let settled = match timeout_at(release_by, is_present(terminal, bound)).await {
            Ok(Ok(false)) => Ok(StopEffect::AlreadyAbsent),
            Ok(Ok(true)) | Err(_) => Err(unsettled),
            Ok(Err(failure)) => Err(failure),
        };
        Ok(settled)
    });
    match timeout_at(ceiling, fenced).await {
        Ok(Ok(settled)) => settled,
        Ok(Err(failure)) if !entered.load(Ordering::Relaxed) && missed_dispatch(&failure) => {
            Err(StopFailure::NotDispatched)
        }
        Ok(Err(failure)) => Err(StopFailure::Storage(failure)),
        Err(_) if dispatched.load(Ordering::Relaxed) => Err(StopFailure::StopUncertain),
        Err(_) => Err(StopFailure::NotDispatched),
    }
}

/// The transaction began with no time left, or its fence wait reached the deadline
/// (SQLSTATE 55P03). Any other failure keeps its identity.
fn missed_dispatch(failure: &RunReadError) -> bool {
    match failure {
        RunReadError::Transaction(TransactionError::DeadlinePassed) => true,
        RunReadError::Transaction(TransactionError::Server(error)) => {
            error.code() == Some(&SqlState::LOCK_NOT_AVAILABLE)
        }
        _ => false,
    }
}

async fn is_present(
    terminal: &dyn RunTerminal,
    bound: Option<&TerminalIncarnation>,
) -> Result<bool, StopFailure> {
    held(
        terminal
            .present(bound)
            .await
            .map_err(StopFailure::Presence)?,
    )
}

/// Another attempt under the terminal's id ends the call, so it neither reads as absent nor
/// lets anything more be stored or stopped.
fn held<T>(reply: Held<T>) -> Result<T, StopFailure> {
    match reply {
        Held::Attempt(value) => Ok(value),
        Held::OtherAttempt => Err(StopFailure::OtherAttempt),
    }
}

fn failure_note(reason: &str) -> CapturedOutput {
    CapturedOutput {
        text: format!("[capture failed: {reason}]"),
        truncated: false,
        dropped_bytes: Some(0),
        total_bytes: None,
    }
}

/// [`capture_then_stop`], then ends the run, its terminal row and its sessions in one
/// transaction. Delivers no completion. A run or terminal attempt that replaced the stopped one
/// is left as it is, and the call fails with [`StopFailure::CaptureConflict`].
pub async fn terminate_run(
    pool: &Pool,
    terminal: &dyn RunTerminal,
    sessions: StatusSink,
    request: &RunTermination<'_>,
) -> Result<EndedRun, StopFailure> {
    let (ended, _) = stop_and_end_run(pool, terminal, sessions, request, None).await?;
    Ok(ended)
}

/// [`terminate_run`] with the `composed` result of the run's own exit, which also returns what
/// the ending stored.
pub(crate) async fn stop_and_end_run(
    pool: &Pool,
    terminal: &dyn RunTerminal,
    sessions: StatusSink,
    request: &RunTermination<'_>,
    composed: Option<&ComposedResult>,
) -> Result<(EndedRun, StoredEnding), StopFailure> {
    let (stopped, attempt) = stop_attempt(pool, terminal, &request.intent).await?;
    let (ended, stored) = end_bound_run(
        pool,
        sessions,
        request,
        &stopped,
        composed,
        Some(&attempt.admitted),
        attempt
            .incarnation
            .as_ref()
            .map_or(EndBinding::Run, EndBinding::Terminal),
    )
    .await?;
    // A run still active was not ended because it, or its terminal's attempt, was replaced.
    if matches!(ended.status, RunStatus::Pending | RunStatus::Running) {
        return Err(StopFailure::CaptureConflict);
    }
    Ok((ended, stored))
}

/// Ends a run whose caller has no terminal to stop, in one transaction.
pub(crate) async fn end_stopped_run(
    pool: &Pool,
    sessions: StatusSink,
    request: &RunTermination<'_>,
    stopped: &StoppedTerminal,
    composed: Option<&ComposedResult>,
) -> Result<(EndedRun, StoredEnding), StopFailure> {
    end_admitted_run(pool, sessions, request, stopped, composed, None).await
}

/// [`end_stopped_run`], which with `admitted` leaves the run as it is once it is another
/// instance, reporting its stored status with `ended_here` false.
pub(crate) async fn end_admitted_run(
    pool: &Pool,
    sessions: StatusSink,
    request: &RunTermination<'_>,
    stopped: &StoppedTerminal,
    composed: Option<&ComposedResult>,
    admitted: Option<&Admitted>,
) -> Result<(EndedRun, StoredEnding), StopFailure> {
    end_bound_run(
        pool,
        sessions,
        request,
        stopped,
        composed,
        admitted,
        EndBinding::Run,
    )
    .await
}

/// The sweep owns checkout release when it ends a run directly. Other callers
/// handle their releases through session cleanup.
pub(crate) enum EndBinding<'a> {
    Run,
    Terminal(&'a TerminalIncarnation),
    Sweep {
        machine_id: Uuid,
        terminal: Option<&'a TerminalIncarnation>,
    },
}

pub(crate) struct EndAdmission<'a> {
    pub(crate) run: Option<&'a Admitted>,
    pub(crate) binding: EndBinding<'a>,
    pub(crate) classified_provider_error: bool,
    pub(crate) check_eligibility: bool,
}

enum EndResult {
    Missing,
    Ineligible,
    Stored(RunStatus, bool, StoredEnding),
}

impl EndResult {
    fn into_stored(self) -> Result<(RunStatus, bool, StoredEnding), StopFailure> {
        match self {
            Self::Missing => Err(StopFailure::NotFound),
            Self::Ineligible => Err(StopFailure::WatchdogIneligible),
            Self::Stored(status, ended_here, stored) => Ok((status, ended_here, stored)),
        }
    }
}

/// [`end_admitted_run`], which with a terminal binding also leaves the run as it is once its terminal
/// row is gone or holds another attempt than the one admitted.
pub(crate) async fn end_bound_run(
    pool: &Pool,
    sessions: StatusSink,
    request: &RunTermination<'_>,
    stopped: &StoppedTerminal,
    composed: Option<&ComposedResult>,
    admitted: Option<&Admitted>,
    binding: EndBinding<'_>,
) -> Result<(EndedRun, StoredEnding), StopFailure> {
    let error = error_text(request.intent.reason, stopped.captured.as_deref());
    let (status, ended_here, stored) = pool
        .fenced_transaction(None, async |tx| {
            end_run(
                tx,
                sessions,
                request,
                &error,
                composed,
                EndAdmission {
                    run: admitted,
                    binding,
                    classified_provider_error: false,
                    check_eligibility: false,
                },
                &mut async || true,
            )
            .await
        })
        .await
        .map_err(StopFailure::Ending)?
        .into_stored()?;
    let ended = EndedRun {
        status,
        ended_here,
        effect: stopped.effect,
    };
    Ok((ended, stored))
}

/// [`end_admitted_run`] in the caller's transaction. `None` when the run is gone.
pub(crate) async fn end_admitted_run_in(
    tx: &Transaction<'_>,
    sessions: StatusSink,
    request: &RunTermination<'_>,
    stopped: &StoppedTerminal,
    composed: Option<&ComposedResult>,
    admitted: Option<&Admitted>,
) -> Result<Option<(EndedRun, StoredEnding)>, RunReadError> {
    let error = error_text(request.intent.reason, stopped.captured.as_deref());
    let admission = EndAdmission {
        run: admitted,
        binding: EndBinding::Run,
        classified_provider_error: false,
        check_eligibility: false,
    };
    let ended = end_run(
        tx,
        sessions,
        request,
        &error,
        composed,
        admission,
        &mut async || true,
    )
    .await?;
    Ok(match ended {
        EndResult::Stored(status, ended_here, stored) => Some((
            EndedRun {
                status,
                ended_here,
                effect: stopped.effect,
            },
            stored,
        )),
        EndResult::Missing | EndResult::Ineligible => None,
    })
}

/// Finish an admitted watchdog intent and recheck a terminal-less ending under the run lock.
pub(crate) async fn end_watchdog_run(
    pool: &Pool,
    sessions: StatusSink,
    request: &RunTermination<'_>,
    stopped: &StoppedTerminal,
    admission: EndAdmission<'_>,
    still_eligible: &mut impl AsyncFnMut() -> bool,
) -> Result<EndedRun, StopFailure> {
    let captured = if admission.classified_provider_error {
        None
    } else {
        stopped.captured.as_deref()
    };
    let error = error_text(request.intent.reason, captured);
    let (status, ended_here, _) = pool
        .fenced_transaction(None, async move |tx| {
            end_run(
                tx,
                sessions,
                request,
                &error,
                None,
                admission,
                still_eligible,
            )
            .await
        })
        .await
        .map_err(StopFailure::Ending)?
        .into_stored()?;
    Ok(EndedRun {
        status,
        ended_here,
        effect: stopped.effect,
    })
}

/// The status the run ends with, whether this call stored it and the ended row's facts, or
/// `None` when the run is gone. An ending stored first wins.
async fn end_run(
    tx: &Transaction<'_>,
    sessions: StatusSink,
    request: &RunTermination<'_>,
    error: &str,
    composed: Option<&ComposedResult>,
    admission: EndAdmission<'_>,
    still_eligible: &mut impl AsyncFnMut() -> bool,
) -> Result<EndResult, RunReadError> {
    let intent = &request.intent;
    let Some(row) = tx
        .query_opt(
            "SELECT status, terminal_id, result, error, terminal_reason, task_id, child_session_id,
                    started_at, termination_requested_at, clone_id
             FROM agent_runs WHERE id = $1 FOR UPDATE",
            &[&intent.run_id],
        )
        .await?
    else {
        return Ok(EndResult::Missing);
    };
    let status = status_from_stored(row.get(0))?;
    let stored = StoredEnding {
        error: row.get(3),
        terminal_reason: row.get(4),
        task_id: row.get(5),
        child_session_id: row.get(6),
    };
    if !matches!(status, RunStatus::Pending | RunStatus::Running) {
        return Ok(EndResult::Stored(status, false, stored));
    }
    let terminal_id: Option<Uuid> = row.get(1);
    if let Some(admitted) = admission.run {
        let started_at: Option<SystemTime> = row.get(7);
        let requested_at: Option<SystemTime> = row.get(8);
        if terminal_id != admitted.terminal_id
            || started_at != admitted.started_at
            || admitted
                .child_session
                .is_some_and(|admitted| stored.child_session_id != admitted)
            || admitted
                .requested_at
                .is_some_and(|admitted| requested_at != admitted)
        {
            return Ok(EndResult::Stored(status, false, stored));
        }
    }
    let locked = match terminal_id {
        Some(terminal_id) => get_for_update(tx, terminal_id).await?,
        None => None,
    };
    let expected = match admission.binding {
        EndBinding::Run => None,
        EndBinding::Terminal(terminal) => Some(terminal),
        EndBinding::Sweep { terminal, .. } => terminal,
    };
    if let Some(expected) = expected
        && locked.as_ref().is_none_or(|terminal| {
            terminal.id != expected.terminal_id
                || terminal.attempt_generation != expected.attempt_generation
        })
    {
        return Ok(EndResult::Stored(status, false, stored));
    }
    if admission.check_eligibility && !still_eligible().await {
        return Ok(EndResult::Ineligible);
    }
    let cancelled = intent.action == TerminalAction::Cancel;
    let (status, error, terminal_reason) = match intent.action {
        TerminalAction::Complete => (RunStatus::Success, None, request.terminal_reason),
        TerminalAction::Fail => (
            RunStatus::Error,
            Some(error),
            request
                .terminal_reason
                .filter(|_| admission.classified_provider_error),
        ),
        TerminalAction::Timeout => (RunStatus::Timeout, Some(error), None),
        TerminalAction::Cancel => (RunStatus::Cancelled, None, intent.reason),
    };
    let result = request
        .close_details
        .filter(|_| status == RunStatus::Success)
        .map(|details| with_close_details(row.get(2), details));
    let ending = RunEnding {
        run_id: intent.run_id,
        terminal_id,
        status,
        error,
        result: result.as_deref(),
        terminal_reason,
        counters: (!cancelled).then_some(request.counters),
        sandbox_violations: request.sandbox_violations,
        held_terminals: request.held_terminals,
        composed,
    };
    store_ending(tx, sessions, &ending).await?;
    if let EndBinding::Sweep { machine_id, .. } = admission.binding
        && let Some(session_id) = stored.child_session_id
    {
        release_session_worktrees(tx, machine_id, intent.run_id, session_id).await?;
        if let Some(clone_id) = row.get("clone_id") {
            release_clone(tx, machine_id, intent.run_id, clone_id, session_id).await?;
        }
    }
    // A cancelled run keeps its stored error.
    let stored = StoredEnding {
        error: if cancelled {
            stored.error
        } else {
            error.map(str::to_owned)
        },
        terminal_reason: terminal_reason.map(str::to_owned),
        ..stored
    };
    Ok(EndResult::Stored(status, true, stored))
}

/// The stored result with the closed task's details at its end, once.
fn with_close_details(result: Option<&str>, details: &str) -> String {
    // Python's `rstrip` also strips the information separators.
    let result = result
        .unwrap_or_default()
        .trim_end_matches(|c: char| c.is_whitespace() || ('\x1c'..='\x1f').contains(&c));
    if result.is_empty() {
        details.to_owned()
    } else if result.ends_with(details) {
        result.to_owned()
    } else {
        format!("{result}\n\n{details}")
    }
}

fn error_text(reason: Option<&str>, captured: Option<&str>) -> String {
    let message = reason
        .filter(|reason| !reason.is_empty())
        .unwrap_or("Agent termination requested");
    let Some(captured) = captured.filter(|captured| !captured.is_empty()) else {
        return message.to_owned();
    };
    let lines: Vec<&str> = captured.lines().collect();
    let tail = lines[lines.len().saturating_sub(20)..].join("\n");
    format!(
        "{message}\n\n--- Last 20 lines of terminal output ---\n{tail}\n\
         [full capture in agent_runs.result]"
    )
}
