//! Ends a run on its third identical refusal, as `_flush_pending_terminal_denial` does in
//! `src/gobby/workflows/engine/enforcement_checks.py`.
//!
//! Dormant. The daemon-side caller binds [`BlockedRunHost`], and after the ending it recovers
//! the task claim and cleans up.
//! The capture, the stop and the ending are bound to the run instance and terminal attempt read
//! under their locks, as in [`crate::self_end`].

use std::collections::HashSet;
use std::sync::Arc;

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::StatusSink;
use gobby_terminals::repository::{State, get_for_update};
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::hub_enforcement;
use tokio::sync::watch;
use tokio::time::{Instant, timeout_at};
use uuid::Uuid;

use crate::capture::{
    EndBinding, RunTerminal, RunTermination, StopEffect, StopFailure, StoppedTerminal,
    TerminalIncarnation, end_bound_run, stop_recorded,
};
use crate::effects::EffectFailure;
use crate::runs::completion::{CompletionDelivery, CompletionHandoff};
use crate::runs::{RunReadError, RunStatus, TerminalAction};
use crate::termination::{
    Admitted, CaptureState, IntentOutcome, SandboxViolations, TerminationIntent, bind_intent,
    release_intent, status_from_stored, store_intent,
};
use crate::unhealthy::is_active;

/// What only the daemon side knows about a run that is about to end.
pub struct BlockedRunFacts {
    /// The machine the host answers for, which the run and its terminal must be on.
    pub machine_id: Uuid,
    /// The run's terminal and its id. `None` when the run has no terminal.
    pub terminal: Option<(Uuid, Arc<dyn RunTerminal>)>,
    /// Tool calls, then turns.
    pub counters: [i32; 2],
    /// `None` when the run has no trusted violation log, which keeps a stored count.
    pub sandbox_violations: Option<SandboxViolations>,
    /// Terminals whose spawn is still in doubt, which keep their state.
    pub held_terminals: Vec<Uuid>,
}

/// The daemon side of an ending.
pub trait BlockedRunHost: Send + Sync {
    /// Looks up what the ending of `run_id` needs.
    fn facts(&self, run_id: Uuid) -> BoxFut<'_, Result<BlockedRunFacts, EffectFailure>>;

    /// Releases the task claim of a run that ended without a terminal, before its waiters hear
    /// of the ending. The host logs its own failure: the run has ended already.
    fn recover_claim(&self, _run_id: Uuid) -> BoxFut<'_, ()> {
        Box::pin(async {})
    }

    /// Cleans up after a run that ended, whoever ended it. `reap_sandbox` when this ending
    /// proved that no terminal of the run is left. The host logs its own failure.
    fn clean_up(&self, _run_id: Uuid, _reap_sandbox: bool) -> BoxFut<'_, ()> {
        Box::pin(async {})
    }
}

/// Ends runs that their own refusals blocked.
pub struct BlockedRunEnding {
    shared: Arc<Shared>,
}

struct Shared {
    pool: Arc<Pool>,
    host: Arc<dyn BlockedRunHost>,
    delivery: Arc<dyn CompletionDelivery>,
    sessions: StatusSink,
    endings: watch::Sender<Endings>,
}

/// Admission and the admitted endings, under one lock, so none starts once a drain has closed it.
#[derive(Default)]
struct Endings {
    closed: bool,
    /// The shutdown deadline has passed: endings still at work stop where they are.
    cut_off: bool,
    /// The runs being ended now. A repeat for one of them starts nothing.
    at_work: HashSet<Uuid>,
}

/// Holds a run's place in [`Endings::at_work`] until its ending returns, fails or panics.
struct Place {
    shared: Arc<Shared>,
    run_id: Uuid,
}

impl Drop for Place {
    fn drop(&mut self) {
        self.shared.endings.send_modify(|endings| {
            endings.at_work.remove(&self.run_id);
        });
    }
}

enum Failure {
    Shutdown,
    Facts,
    Stop(StopFailure),
}

impl Failure {
    /// Names the failure for the log, without the text of any error.
    const fn kind(&self) -> &'static str {
        match self {
            Self::Shutdown => "shutdown",
            Self::Facts => "facts",
            Self::Stop(StopFailure::NotFound) => "not_found",
            Self::Stop(StopFailure::NotActive { .. }) => "not_active",
            Self::Stop(StopFailure::Storage(_)) => "storage",
            Self::Stop(StopFailure::CaptureConflict) => "capture_conflict",
            Self::Stop(StopFailure::NotDispatched) => "not_dispatched",
            Self::Stop(StopFailure::WatchdogIneligible) => "watchdog_ineligible",
            Self::Stop(StopFailure::Presence(_)) => "presence",
            Self::Stop(StopFailure::Stop(_)) => "stop",
            Self::Stop(StopFailure::StopUncertain) => "stop_uncertain",
            Self::Stop(StopFailure::OtherAttempt) => "other_attempt",
            Self::Stop(StopFailure::Ending(_)) => "ending",
        }
    }

    /// One line for each failed attempt, with nothing of the refusal.
    fn log(&self, run_id: Uuid) {
        tracing::error!(
            %run_id,
            failure = self.kind(),
            "Terminal enforcement cleanup failed for agent run"
        );
    }
}

impl BlockedRunEnding {
    #[must_use]
    pub fn new(
        pool: Arc<Pool>,
        host: Arc<dyn BlockedRunHost>,
        delivery: Arc<dyn CompletionDelivery>,
        sessions: StatusSink,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                pool,
                host,
                delivery,
                sessions,
                endings: watch::Sender::default(),
            }),
        }
    }

    /// Closes admission and lets accepted endings finish until the caller's shutdown deadline, as
    /// `_settle_terminal_delivery_barrier` does in `src/gobby/runner_lifecycle_shutdown.py`.
    /// Overdue endings are cut off. What they stored stays for the next start.
    pub async fn drain_until(&self, deadline: Instant) {
        let endings = &self.shared.endings;
        endings.send_modify(|endings| endings.closed = true);
        let mut seen = endings.subscribe();
        let idle = seen.wait_for(|endings| endings.at_work.is_empty());
        if timeout_at(deadline, idle).await.is_ok() {
            return;
        }
        let mut overdue = Vec::new();
        endings.send_modify(|endings| {
            endings.cut_off = true;
            overdue.extend(endings.at_work.iter().copied());
        });
        if !overdue.is_empty() {
            tracing::error!(runs = ?overdue, "Detached overdue agent run endings");
        }
    }
}

impl hub_enforcement::RunTermination for BlockedRunEnding {
    /// Ends the run in its own task, because stopping the agent drops this future. Answers `Ok`
    /// when the run is ending or has ended already. Once a drain has closed admission, it leaves
    /// the run alone and answers the error.
    fn fail<'a>(&'a self, run_id: &'a str, error: &'a str) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let run_id = Uuid::parse_str(run_id).map_err(|_| DriverError::SeamUnavailable)?;
            let mut closed = false;
            let started = self.shared.endings.send_if_modified(|endings| {
                closed = endings.closed;
                !closed && endings.at_work.insert(run_id)
            });
            if closed {
                Failure::Shutdown.log(run_id);
                return Err(DriverError::SeamUnavailable);
            }
            if !started {
                return Ok(());
            }
            let place = Place {
                shared: Arc::clone(&self.shared),
                run_id,
            };
            let error = error.to_owned();
            tokio::spawn(async move {
                let mut endings = place.shared.endings.subscribe();
                let cut_off = async {
                    let _ = endings.wait_for(|endings| endings.cut_off).await;
                };
                let ended = tokio::select! {
                    biased;
                    ended = place.shared.end(run_id, &error) => ended,
                    () = cut_off => Err(Failure::Shutdown),
                };
                if let Err(failure) = &ended {
                    failure.log(run_id);
                }
                ended.map_err(|_| DriverError::SeamUnavailable)
            })
            .await
            .unwrap_or(Err(DriverError::SeamUnavailable))
        })
    }
}

impl Shared {
    async fn end(&self, run_id: Uuid, error: &str) -> Result<(), Failure> {
        let facts = self.host.facts(run_id).await.map_err(|_| Failure::Facts)?;
        match self.store(run_id, error, &facts).await {
            Ok(Some(left)) => {
                if left == Left::NoTerminal {
                    self.host.recover_claim(run_id).await;
                }
                // The run is already ended, so a refusal while the daemon stops changes nothing
                // here.
                let _ = self
                    .delivery
                    .deliver_completion(CompletionHandoff::Existing {
                        run_id,
                        message: Some(format!("Agent {run_id} failed")),
                    })
                    .await;
                self.host.clean_up(run_id, left != Left::Terminal).await;
                Ok(())
            }
            // Another writer ended the run, or has stored only its intent or capture. Its stop can
            // still fail then, so a run that is still active keeps everything.
            Ok(None) | Err(StopFailure::CaptureConflict) => {
                let active = is_active(&self.pool, run_id)
                    .await
                    .map_err(|error| Failure::Stop(StopFailure::Storage(error)))?;
                if !active {
                    self.host.clean_up(run_id, false).await;
                }
                Ok(())
            }
            Err(StopFailure::NotActive { status }) if status != RunStatus::Queued => {
                self.host.clean_up(run_id, false).await;
                Ok(())
            }
            Err(failure) => Err(Failure::Stop(failure)),
        }
    }

    /// What the run had left to stop. `None` when this call did not store the ending.
    async fn store(
        &self,
        run_id: Uuid,
        error: &str,
        facts: &BlockedRunFacts,
    ) -> Result<Option<Left>, StopFailure> {
        let request = RunTermination {
            intent: TerminationIntent {
                run_id,
                action: TerminalAction::Fail,
                reason: Some(error),
                result_prefix: None,
            },
            terminal_reason: None,
            close_details: None,
            counters: facts.counters,
            sandbox_violations: facts.sandbox_violations,
            held_terminals: &facts.held_terminals,
        };
        let intent = &request.intent;
        let Admission {
            admitted,
            attempt,
            left,
        } = self
            .pool
            .fenced_transaction(None, async |tx| admit(tx, intent, facts).await)
            .await
            .map_err(StopFailure::Storage)??;
        let requested_at = admitted.requested_at.flatten();
        let release = |superseded_only| {
            release_intent(&self.pool, intent, &admitted, requested_at, superseded_only)
        };
        let bound = attempt.as_ref().map(|(_, bound)| bound.clone());
        let stopped = match (attempt, &facts.terminal) {
            (Some((state, bound)), Some((_, terminal))) => {
                let stopped = stop_recorded(
                    &self.pool,
                    terminal.as_ref(),
                    intent,
                    state,
                    &admitted,
                    Some(&bound),
                )
                .await;
                match stopped {
                    // The host holds an attempt this intent does not own.
                    Err(StopFailure::OtherAttempt) => {
                        release(false).await.map_err(StopFailure::Storage)?;
                        return Err(StopFailure::OtherAttempt);
                    }
                    // The run was replaced. Without a release, another writer has it.
                    Err(StopFailure::CaptureConflict) => {
                        return Err(if release(true).await.map_err(StopFailure::Storage)? {
                            StopFailure::OtherAttempt
                        } else {
                            StopFailure::CaptureConflict
                        });
                    }
                    stopped => stopped?,
                }
            }
            _ => StoppedTerminal {
                effect: StopEffect::AlreadyAbsent,
                captured: None,
            },
        };
        let (ended, _) = end_bound_run(
            &self.pool,
            Arc::clone(&self.sessions),
            &request,
            &stopped,
            None,
            Some(&admitted),
            bound.as_ref().map_or(EndBinding::Run, EndBinding::Terminal),
        )
        .await?;
        if ended.status == RunStatus::Queued {
            return Err(StopFailure::NotActive {
                status: ended.status,
            });
        }
        // Still active: the run or its terminal's attempt was replaced, unless another writer's
        // intent took this one's place.
        if !ended.ended_here
            && matches!(ended.status, RunStatus::Pending | RunStatus::Running)
            && (bound.is_none() || release(false).await.map_err(StopFailure::Storage)?)
        {
            return Err(StopFailure::OtherAttempt);
        }
        Ok(ended.ended_here.then_some(left))
    }
}

/// What a run had left to stop when its ending was admitted.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Left {
    NoTerminal,
    /// Its own terminal, which had exited.
    Exited,
    /// A terminal not proven to be gone, or not proven to be its own.
    Terminal,
}

/// The run instance the ending is for.
struct Admission {
    left: Left,
    admitted: Admitted,
    /// The attempt to stop, with the capture state its stored intent left. `None` when the run
    /// has no terminal, or only one in doubt that is not proven to be its own.
    attempt: Option<(CaptureState, TerminalIncarnation)>,
}

/// Locks the run, then its terminal, and stores the intent when that terminal is the one the
/// facts name, on the host's machine and owned by the run. A terminal that is not proven to be
/// the run's own is never stopped: the run still ends while its spawn is in doubt, and is
/// refused with [`StopFailure::OtherAttempt`] otherwise. Only a proven terminal stores an
/// intent.
async fn admit(
    tx: &Transaction<'_>,
    intent: &TerminationIntent<'_>,
    facts: &BlockedRunFacts,
) -> Result<Result<Admission, StopFailure>, RunReadError> {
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
    if row.get::<_, Uuid>(1) != facts.machine_id {
        return Ok(Err(StopFailure::OtherAttempt));
    }
    let terminal_id: Option<Uuid> = row.get(2);
    let mut admitted = Admitted {
        terminal_id,
        started_at: row.get(3),
        child_session: Some(row.get(4)),
        requested_at: None,
        terminal_attempt: None,
    };
    let locked = match terminal_id {
        Some(terminal_id) => get_for_update(tx, terminal_id).await?,
        None => None,
    };
    let named = facts.terminal.as_ref().map(|(terminal_id, _)| *terminal_id);
    let own = locked.filter(|terminal| {
        named == Some(terminal.id)
            && terminal.machine_id == facts.machine_id
            && terminal.agent_run_id == Some(intent.run_id)
    });
    let Some(own) = own else {
        let nothing_to_stop = match terminal_id {
            Some(terminal_id) => facts.held_terminals.contains(&terminal_id),
            None => named.is_none(),
        };
        return Ok(if nothing_to_stop {
            Ok(Admission {
                left: if terminal_id.is_none() {
                    Left::NoTerminal
                } else {
                    Left::Terminal
                },
                admitted,
                attempt: None,
            })
        } else {
            Err(StopFailure::OtherAttempt)
        });
    };
    let state = match store_intent(tx, intent).await? {
        IntentOutcome::Recorded(state) => state,
        IntentOutcome::NotActive { status } => return Ok(Err(StopFailure::NotActive { status })),
        IntentOutcome::NotFound => return Ok(Err(StopFailure::NotFound)),
    };
    // The intent outlives this call when the stop fails or the daemon goes, so it names its
    // attempt.
    admitted.requested_at = Some(bind_intent(tx, intent.run_id).await?);
    Ok(Ok(Admission {
        left: if own.state == State::Exited {
            Left::Exited
        } else {
            Left::Terminal
        },
        admitted,
        attempt: Some((state, TerminalIncarnation::from(&own))),
    }))
}
