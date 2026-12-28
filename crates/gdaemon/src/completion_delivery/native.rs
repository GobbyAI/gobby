//! Durable agent completion notices, shared by live delivery and restart recovery.

use std::sync::{Arc, OnceLock};

use gobby_agents::completion_wait::{CompletionRead, CompletionWaiter, DurableCompletion};
use gobby_agents::messaging::{Mailbox, Message, WakeDispatcher};
use gobby_agents::run_outcome::RunOutcomes;
use gobby_agents::runs::completion::CompletionHandoff;
use gobby_core::family::{Extensions, FamilyContext, lifecycle::HookError};
use gobby_core::postgres_pool::{FenceCapture, Pool, TransactionError};
use gobby_core::recovery_step::{
    NativeRecoveryStep, RecoveryRegistry, RecoverySlot, StepInput, StepOutput, StepTiming,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep_until, timeout_at};
use uuid::Uuid;

use super::{OP_DEADLINE, RETRY, halted, run_of};

const FAMILY: &str = "agents";
const UNAVAILABLE: &str = "Native agent completion recovery is missing its runtime bindings";

#[derive(Debug, PartialEq, Eq)]
pub(super) enum DeliveryResult {
    Settled,
    RetryWake,
}

// The agents cut activates both the startup step and the live delivery port.
pub(crate) fn cut_active(_ctx: &FamilyContext) -> bool {
    false
}

#[derive(Clone)]
pub(super) struct NativePort {
    live: Arc<OnceLock<Option<Arc<NativeDelivery>>>>,
    retries: mpsc::UnboundedSender<Replay>,
}

impl NativePort {
    pub(super) fn new() -> (Self, mpsc::UnboundedReceiver<Replay>) {
        let (retries, scheduled) = mpsc::unbounded_channel();
        (
            Self {
                live: Arc::new(OnceLock::new()),
                retries,
            },
            scheduled,
        )
    }

    pub(super) fn live(&self) -> Option<&NativeDelivery> {
        self.live.get().and_then(Option::as_deref)
    }

    pub(super) fn unavailable(&self) -> bool {
        matches!(self.live.get(), Some(None))
    }
}

pub(crate) fn install(
    ctx: &FamilyContext,
    extensions: &mut Extensions,
    pool: Arc<Pool>,
    machine: Uuid,
) {
    // Run waits, pipeline waits and the expansion runtime all share this instance.
    let waiter = Arc::new(CompletionWaiter::default());
    extensions.insert_shared(Arc::clone(&waiter));
    let registry = extensions.get::<RecoveryRegistry>();
    let port = extensions.get::<NativePort>();
    let wakes = extensions.get::<Arc<dyn WakeDispatcher>>();
    let active = cut_active(ctx);
    let (Some(registry), Some(port), Some(wakes)) = (&registry, &port, wakes) else {
        if active {
            tracing::warn!(target: "gobby.agents", "{UNAVAILABLE}");
            if let Some(port) = port {
                let _ = port.live.set(None);
            }
            if let Some(registry) = registry {
                let _ = registry.register(
                    FAMILY,
                    RecoverySlot::CompletionSubscriberRecovery,
                    StepTiming::EveryStart,
                    Arc::new(Unavailable),
                );
            }
        }
        return;
    };
    let mailbox = Arc::new(Mailbox::new(Arc::clone(&pool), Arc::clone(wakes.as_ref())));
    let delivery = Arc::new(NativeDelivery::new(pool, mailbox, machine, waiter));
    if let Err(error) = registry.register(
        FAMILY,
        RecoverySlot::CompletionSubscriberRecovery,
        StepTiming::EveryStart,
        Arc::new(Recover {
            delivery: Arc::clone(&delivery),
            retries: port.retries.clone(),
        }),
    ) {
        tracing::warn!(target: "gobby.agents", ?error, "Could not register completion recovery");
        if active {
            let _ = port.live.set(None);
        }
        return;
    }
    if active {
        let _ = port.live.set(Some(delivery));
    }
}

struct Unavailable;

impl NativeRecoveryStep for Unavailable {
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        _input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async {
            Err(HookError::Ordinary {
                message: UNAVAILABLE.to_owned(),
            })
        })
    }
}

struct Recover {
    delivery: Arc<NativeDelivery>,
    retries: mpsc::UnboundedSender<Replay>,
}

impl NativeRecoveryStep for Recover {
    fn run<'a>(
        &'a self,
        _ctx: &'a FamilyContext,
        input: StepInput<'a>,
    ) -> BoxFut<'a, Result<StepOutput, HookError>> {
        Box::pin(async move {
            let held = input
                .outcome
                .into_iter()
                .flat_map(|outcome| &outcome.queued_session_ids)
                .filter_map(|id| id.parse().ok())
                .collect::<Vec<Uuid>>();
            let fence = self.delivery.capture();
            let first = fence
                .clone()
                .scope(self.delivery.recover_except(&held))
                .await;
            let class = match first {
                Ok(DeliveryResult::Settled) => return Ok(StepOutput::Done),
                Err(error) if lost_authority(&error) => {
                    return Err(HookError::Ordinary {
                        message: "Agent completion recovery lost write authority".to_owned(),
                    });
                }
                Err(error) => error_class(&error),
                Ok(DeliveryResult::RetryWake) => "wake_dispatch",
            };
            tracing::warn!(
                target: "gobby.agents",
                error_class = class,
                "Agent completion recovery will retry"
            );
            self.retries
                .send(Replay {
                    delivery: Arc::clone(&self.delivery),
                    fence,
                    held,
                    due: Instant::now() + RETRY,
                })
                .map_err(|_| HookError::Ordinary {
                    message: "agent completion recovery admission is closed".to_owned(),
                })?;
            Ok(StepOutput::Done)
        })
    }
}

pub(super) struct Replay {
    delivery: Arc<NativeDelivery>,
    fence: FenceCapture,
    held: Vec<Uuid>,
    due: Instant,
}

pub(super) async fn retry(
    mut scheduled: mpsc::UnboundedReceiver<Replay>,
    mut halt: watch::Receiver<bool>,
) {
    let mut pending: Option<Replay> = None;
    loop {
        let due = pending.as_ref().map(|job| job.due);
        tokio::select! {
            biased;
            () = halted(&mut halt) => return,
            next = scheduled.recv() => {
                let Some(next) = next else { return };
                pending = Some(next);
            }
            () = sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {
                let Some(job) = pending.as_mut() else { continue };
                let result = tokio::select! {
                    biased;
                    () = halted(&mut halt) => return,
                    result = job.fence.clone().scope(job.delivery.recover_except(&job.held)) => result,
                };
                match result {
                    Ok(DeliveryResult::Settled) => pending = None,
                    Err(error) if lost_authority(&error) => pending = None,
                    _ => job.due = Instant::now() + RETRY,
                }
            }
        }
    }
}

pub(super) fn lost_authority(error: &TransactionError) -> bool {
    matches!(
        error,
        TransactionError::Stale(_) | TransactionError::Unfenced
    )
}

pub(super) fn error_class(error: &TransactionError) -> &'static str {
    match error {
        TransactionError::Pool(_) => "pool",
        TransactionError::Server(_) => "statement",
        TransactionError::DeadlinePassed => "deadline",
        TransactionError::Row(_) => "row",
        _ => "transaction",
    }
}

const TERMINAL_RUN: &str = "run.status IN ('success', 'error', 'timeout', 'cancelled')
    AND NOT (
        run.status = 'cancelled'
        AND run.terminal_reason IS NOT DISTINCT FROM 'daemon_stop'
        AND COALESCE(run.resume_metadata_json ->> 'daemon_stop_resume_consumed_at', '') = ''
        AND COALESCE(run.resume_metadata_json ->> 'daemon_stop_orphan_reap_started_at', '') = ''
        AND COALESCE(run.resume_metadata_json ->> 'daemon_stop_orphan_reaped_at', '') = ''
    )";

pub(super) struct NativeDelivery {
    pool: Arc<Pool>,
    mailbox: Arc<Mailbox>,
    machine: Uuid,
    waiter: Arc<CompletionWaiter>,
}

impl NativeDelivery {
    pub(super) fn new(
        pool: Arc<Pool>,
        mailbox: Arc<Mailbox>,
        machine: Uuid,
        waiter: Arc<CompletionWaiter>,
    ) -> Self {
        Self {
            pool,
            mailbox,
            machine,
            waiter,
        }
    }

    pub(super) fn capture(&self) -> FenceCapture {
        FenceCapture::current_for(&self.pool).unwrap_or_else(|| self.pool.capture_fence())
    }

    fn check_binding(&self) -> Result<(), TransactionError> {
        self.capture().with_current_binding(&self.pool, || ())
    }

    pub(super) async fn deliver(
        &self,
        handoff: &CompletionHandoff,
    ) -> Result<DeliveryResult, TransactionError> {
        self.capture()
            .scope(async {
                self.check_binding()?;
                let run = run_of(handoff);
                let deadline = Instant::now() + OP_DEADLINE;
                match self.settle_run(run, Some(handoff), deadline).await {
                    Err(error) if lost_authority(&error) => Err(error),
                    settled => {
                        let wakes = self.dispatch_wakes(Some(run), &[], deadline).await?;
                        settled.map(|()| wakes)
                    }
                }
            })
            .await
    }

    #[cfg(test)]
    pub(super) async fn recover(&self) -> Result<DeliveryResult, TransactionError> {
        self.recover_except(&[]).await
    }

    pub(super) async fn recover_except(
        &self,
        held: &[Uuid],
    ) -> Result<DeliveryResult, TransactionError> {
        self.recover_before(held, Instant::now() + RETRY).await
    }

    pub(super) async fn recover_before(
        &self,
        held: &[Uuid],
        deadline: Instant,
    ) -> Result<DeliveryResult, TransactionError> {
        timeout_at(
            deadline,
            self.capture().scope(async {
                self.check_binding()?;
                let runs = self
                    .pool
                    .read_snapshot(async |tx| -> Result<_, TransactionError> {
                        // Runs of every machine: nodes deliver nothing themselves.
                        let rows = tx
                            .query(
                                &format!(
                                    "SELECT DISTINCT run.id FROM agent_runs run
                                     JOIN completion_subscribers sub ON sub.completion_id = run.id
                                     WHERE {TERMINAL_RUN}
                                     ORDER BY run.id"
                                ),
                                &[],
                            )
                            .await?;
                        Ok(rows
                            .into_iter()
                            .map(|row| row.get(0))
                            .collect::<Vec<Uuid>>())
                    })
                    .await?;
                let mut failed = Ok(());
                for run in runs {
                    if let Err(error) = self.settle_run(run, None, deadline).await {
                        if lost_authority(&error) {
                            return Err(error);
                        }
                        failed = Err(error);
                    }
                }
                let wakes = self.dispatch_wakes(None, held, deadline).await?;
                failed?;
                Ok(wakes)
            }),
        )
        .await
        .unwrap_or(Err(TransactionError::DeadlinePassed))
    }

    /// Releases this process's waits on an ended run with its stored outcome. A failed or slow
    /// read is left to each wait's own recheck of the row.
    async fn release_waiters(&self, run: Uuid, deadline: Instant) -> Result<(), TransactionError> {
        self.check_binding()?;
        let limit = deadline.min(Instant::now() + RETRY);
        if let Ok(Ok(DurableCompletion::Settled(outcome))) =
            timeout_at(limit, RunOutcomes(&self.pool).read(run)).await
        {
            self.capture()
                .with_current_binding(&self.pool, || self.waiter.notify(run, &outcome))?;
        }
        Ok(())
    }

    /// Releases the run's waits and settles its subscribers side by side, so neither holds up
    /// the other.
    async fn settle_run(
        &self,
        run: Uuid,
        handoff: Option<&CompletionHandoff>,
        deadline: Instant,
    ) -> Result<(), TransactionError> {
        let (released, settled) = tokio::join!(
            self.release_waiters(run, deadline),
            self.settle_subscribers(run, handoff, deadline),
        );
        released.and(settled)
    }

    async fn settle_subscribers(
        &self,
        run: Uuid,
        handoff: Option<&CompletionHandoff>,
        deadline: Instant,
    ) -> Result<(), TransactionError> {
        let read = self
            .pool
            .read_snapshot(async |tx| -> Result<_, TransactionError> {
                let rows = tx
                    .query(
                        "SELECT session_id FROM completion_subscribers
                         WHERE completion_id = $1 ORDER BY session_id",
                        &[&run],
                    )
                    .await?;
                Ok(rows
                    .into_iter()
                    .map(|row| row.get(0))
                    .collect::<Vec<Uuid>>())
            });
        let subscribers = timeout_at(deadline, read)
            .await
            .unwrap_or(Err(TransactionError::DeadlinePassed))?;
        let mut failed = Ok(());
        for subscriber in subscribers {
            self.check_binding()?;
            let settled = self
                .pool
                .fenced_transaction_until(
                    deadline,
                    None,
                    async |tx| -> Result<(), TransactionError> {
                        let Some(row) = tx
                            .query_opt(
                                &format!(
                                    "SELECT status, error FROM agent_runs run
                                     JOIN completion_subscribers sub
                                       ON sub.completion_id = run.id AND sub.session_id = $2
                                     WHERE run.id = $1 AND {TERMINAL_RUN}
                                     FOR UPDATE OF run, sub"
                                ),
                                &[&run, &subscriber],
                            )
                            .await?
                        else {
                            return Ok(());
                        };
                        let status: String = row.try_get(0)?;
                        let error: Option<String> = row.try_get(1)?;
                        let Some((payload, text)) = notice(run, &status, error, handoff) else {
                            return Ok(());
                        };
                        self.check_binding()?;
                        Mailbox::write_agent_completion_notice_in(
                            tx, subscriber, run, payload, &text,
                        )
                        .await?;
                        self.check_binding()?;
                        tx.execute(
                            "DELETE FROM completion_subscribers
                             WHERE completion_id = $1 AND session_id = $2",
                            &[&run, &subscriber],
                        )
                        .await?;
                        self.check_binding()
                    },
                )
                .await;
            if let Err(error) = settled {
                if lost_authority(&error) {
                    return Err(error);
                }
                failed = Err(error);
            }
        }
        failed
    }

    async fn dispatch_wakes(
        &self,
        run: Option<Uuid>,
        held: &[Uuid],
        deadline: Instant,
    ) -> Result<DeliveryResult, TransactionError> {
        self.check_binding()?;
        let messages = self
            .pool
            .fenced_transaction_until(deadline, None, async |tx| {
                tx.query_as::<Message>(
                    &format!(
                        "SELECT m.* FROM inter_session_messages m
                         JOIN sessions s ON s.id = m.to_session
                         JOIN agent_runs run ON run.id::text = m.metadata_json->>'completion_id'
                         WHERE s.machine_id = $1 AND {TERMINAL_RUN}
                           AND ($2::uuid IS NULL OR run.id = $2)
                           AND NOT (s.id = ANY($3))
                           AND m.message_type = 'completion_notification' AND m.delivered_at IS NULL
                           AND m.from_session = m.to_session
                           AND m.metadata_json->'wake_requested' = 'true'::jsonb
                         ORDER BY m.sent_at, m.id"
                    ),
                    &[&self.machine, &run, &held],
                )
                .await
            })
            .await?;
        self.check_binding()?;
        let outcomes = match self.mailbox.dispatch_mailbox_wakes(&messages).await {
            Ok(outcomes) => outcomes,
            Err(error) => {
                tracing::warn!(
                    target: "gobby.agents",
                    error_class = error.class().as_str(),
                    "Pending agent completion wakes could not be read"
                );
                return Ok(DeliveryResult::RetryWake);
            }
        };
        let retry = outcomes.iter().any(|outcome| {
            outcome.details.get("error_code").and_then(Value::as_str)
                == Some("wake_dispatch_failed")
        });
        Ok(if retry {
            DeliveryResult::RetryWake
        } else {
            DeliveryResult::Settled
        })
    }
}

fn notice(
    run: Uuid,
    status: &str,
    error: Option<String>,
    handoff: Option<&CompletionHandoff>,
) -> Option<(Map<String, Value>, String)> {
    let (payload, message) = match handoff {
        Some(CompletionHandoff::Existing { message, .. }) => (
            json!({"status": status, "run_id": run, "error": error}),
            message
                .as_deref()
                .filter(|text| !text.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Agent {run} {status}")),
        ),
        Some(CompletionHandoff::Composed {
            result, message, ..
        }) => (result.as_ref()?.to_value(), message.clone()),
        None => (
            json!({"status": status, "run_id": run}),
            format!("Agent {run} reached terminal status {status}"),
        ),
    };
    match payload {
        Value::Object(payload) => Some((payload, message)),
        _ => None,
    }
}
