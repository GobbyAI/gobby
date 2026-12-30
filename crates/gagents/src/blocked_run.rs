//! Ends a run on its third identical refusal, as `_flush_pending_terminal_denial` does in
//! `src/gobby/workflows/engine/enforcement_checks.py`.
//!
//! Dormant. The daemon-side caller binds [`BlockedRunHost`], and after the ending it recovers
//! the task claim and cleans up.
//! The stop runs outside the write fence, as in [`crate::capture`].

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::StatusSink;
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::hub_enforcement;
use uuid::Uuid;

use crate::capture::{
    RunTerminal, RunTermination, StopEffect, StopFailure, StoppedTerminal, capture_then_stop,
    end_stopped_run,
};
use crate::effects::EffectFailure;
use crate::runs::completion::{CompletionDelivery, CompletionHandoff};
use crate::runs::{RunStatus, TerminalAction};
use crate::termination::{SandboxViolations, TerminationIntent};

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
    /// The runs being ended now. A repeat for one of them starts nothing.
    ending: Mutex<HashSet<Uuid>>,
}

/// Holds a run's place in [`Shared::ending`] until its ending returns, fails or panics.
struct Place {
    shared: Arc<Shared>,
    run_id: Uuid,
}

impl Drop for Place {
    fn drop(&mut self) {
        self.shared
            .ending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.run_id);
    }
}

enum Failure {
    Facts,
    Stop(StopFailure),
}

impl Failure {
    /// Names the failure for the log, without the text of any error.
    const fn kind(&self) -> &'static str {
        match self {
            Self::Facts => "facts",
            Self::Stop(StopFailure::NotFound) => "not_found",
            Self::Stop(StopFailure::NotActive { .. }) => "not_active",
            Self::Stop(StopFailure::Storage(_)) => "storage",
            Self::Stop(StopFailure::CaptureConflict) => "capture_conflict",
            Self::Stop(StopFailure::NotDispatched) => "not_dispatched",
            Self::Stop(StopFailure::Presence(_)) => "presence",
            Self::Stop(StopFailure::Stop(_)) => "stop",
            Self::Stop(StopFailure::StopUncertain) => "stop_uncertain",
            Self::Stop(StopFailure::OtherAttempt) => "other_attempt",
            Self::Stop(StopFailure::Ending(_)) => "ending",
        }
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
                ending: Mutex::default(),
            }),
        }
    }
}

impl hub_enforcement::RunTermination for BlockedRunEnding {
    /// Ends the run in its own task, because stopping the agent drops this future. Answers `Ok`
    /// when the run is ending or has ended already.
    fn fail<'a>(&'a self, run_id: &'a str, error: &'a str) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async move {
            let run_id = Uuid::parse_str(run_id).map_err(|_| DriverError::SeamUnavailable)?;
            let started = self
                .shared
                .ending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(run_id);
            if !started {
                return Ok(());
            }
            let place = Place {
                shared: Arc::clone(&self.shared),
                run_id,
            };
            let error = error.to_owned();
            tokio::spawn(async move {
                let ended = place.shared.end(run_id, &error).await;
                if let Err(failure) = &ended {
                    tracing::error!(
                        %run_id,
                        failure = failure.kind(),
                        "Terminal enforcement cleanup failed for agent run"
                    );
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
            Ok(true) => {
                // The run is already ended, so a refusal while the daemon stops changes nothing
                // here.
                let _ = self
                    .delivery
                    .deliver_completion(CompletionHandoff::Existing {
                        run_id,
                        message: Some(format!("Agent {run_id} failed")),
                    })
                    .await;
                Ok(())
            }
            // Another writer ended the run, or its capture says it is about to.
            Ok(false) | Err(StopFailure::CaptureConflict) => Ok(()),
            Err(StopFailure::NotActive { status }) if status != RunStatus::Queued => Ok(()),
            Err(failure) => Err(Failure::Stop(failure)),
        }
    }

    /// Whether this call stored the ending.
    async fn store(
        &self,
        run_id: Uuid,
        error: &str,
        facts: &BlockedRunFacts,
    ) -> Result<bool, StopFailure> {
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
        let stopped = match &facts.terminal {
            Some((_, terminal)) => {
                capture_then_stop(&self.pool, terminal.as_ref(), &request.intent).await?
            }
            None => StoppedTerminal {
                effect: StopEffect::AlreadyAbsent,
                captured: None,
            },
        };
        let sessions = Arc::clone(&self.sessions);
        let (ended, _) = end_stopped_run(&self.pool, sessions, &request, &stopped, None).await?;
        if ended.status == RunStatus::Queued {
            return Err(StopFailure::NotActive {
                status: ended.status,
            });
        }
        Ok(ended.ended_here)
    }
}
