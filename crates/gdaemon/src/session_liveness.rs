//! Lease-owned liveness checks for local terminal sessions.

use std::{future::Future, sync::Arc, time::Duration};

use chrono::{DateTime, Utc};
use gobby_core::family::FamilyContext;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use gobby_ingress::maintenance::retire_session_hook_effects_in;
use gobby_sessions::{
    guarded_expiry::{expire_if_active, expire_if_paused_terminal_exited},
    hook_rows::HookMutationScope,
    model::{SessionRow, TERMINAL_OWNER_STATUSES},
    mutate::StatusSink,
    processor::{Processor, RegistrationSnapshot},
};
use gobby_terminals::{
    host::HostStatus,
    native_seat::{Foreground, inspect_foreground, recorded_pid},
    repository::{mark_exited_in, session_binding::live_for_session},
};
use serde_json::{Map, Value};
use tokio::{sync::watch, task::JoinHandle};
use uuid::Uuid;

use crate::front_door::hook_execution::lanes::{SummaryScheduler, summary_scheduler};
use crate::hook_handlers::compaction::CompactionTarget;
use crate::lifecycle::ownership::{OwnerKey, ProcessorOwner};
use crate::lifecycle::services::LifespanEntry;
use crate::native_seat_repair::SystemProbe;

#[expect(dead_code, reason = "shared Codex activation is owned by P6")]
pub(crate) mod codex_shared;

pub(crate) const OWNER: OwnerKey = OwnerKey::Lifespan(LifespanEntry::SessionLivenessMonitor);
const POLL_INTERVAL_KEY: &str = "session_lifecycle.liveness_poll_interval_seconds";

pub(crate) fn owner_cut(_: &FamilyContext) -> bool {
    false
}

pub(crate) struct Lease {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Lease {
    pub(crate) async fn stop(&mut self) -> Result<(), tokio::task::JoinError> {
        self.stop.send_replace(true);
        (&mut self.task).await
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) fn start(
    pool: Arc<Pool>,
    machine_id: Uuid,
    ctx: &FamilyContext,
    host: Option<watch::Receiver<HostStatus>>,
) -> Lease {
    let interval = Duration::from_secs(
        ctx.config_epoch()
            .active_values
            .get(POLL_INTERVAL_KEY)
            .and_then(Value::as_u64)
            .filter(|&seconds| seconds > 0)
            .unwrap_or(30),
    );
    let processor = match ctx.extension::<ProcessorOwner>().as_deref() {
        Some(ProcessorOwner::Native(processor)) => Some(Arc::clone(processor)),
        _ => None,
    };
    let capture = pool.capture_fence();
    let monitor = Arc::new(Monitor {
        pool,
        machine_id,
        status_sink: gobby_sessions::status_sink(ctx),
        summaries: summary_scheduler(),
        processor,
    });
    let (stop, stopping) = watch::channel(false);
    let task = tokio::spawn(capture.scope(poll_loop(
        interval,
        || {
            let progress = crate::startup::progress::shared().health_snapshot();
            progress.done && progress.recovery_ready
        },
        stopping,
        move || {
            let monitor = Arc::clone(&monitor);
            let host = host.clone();
            async move {
                let terminals = host
                    .as_ref()
                    .map_or(TerminalProbe::Unavailable, TerminalProbe::Host);
                if let Err(error) = monitor.poll(terminals, system_foreground).await {
                    tracing::warn!(%error, "session liveness sweep failed");
                }
            }
        },
    )));
    Lease { stop, task }
}

fn system_foreground(context: &Map<String, Value>) -> impl Future<Output = Foreground> + use<> {
    let context = context.clone();
    async move {
        tokio::task::spawn_blocking(move || inspect_foreground(&SystemProbe, &context))
            .await
            .unwrap_or(Foreground::Indeterminate)
    }
}

struct Monitor {
    pool: Arc<Pool>,
    machine_id: Uuid,
    status_sink: StatusSink,
    summaries: Arc<dyn SummaryScheduler>,
    processor: Option<Arc<Processor>>,
}

#[derive(Clone, Copy)]
enum TerminalProbe<'a> {
    Unavailable,
    Host(&'a watch::Receiver<HostStatus>),
    #[cfg(test)]
    Available {
        host_epoch: Option<&'a str>,
    },
}

impl TerminalProbe<'_> {
    fn epoch(self) -> Option<String> {
        match self {
            Self::Unavailable => None,
            Self::Host(host) => match &*host.borrow() {
                HostStatus::Ready(info) => Some(info.epoch.clone()),
                _ => None,
            },
            #[cfg(test)]
            Self::Available { host_epoch } => host_epoch.map(str::to_owned),
        }
    }
}

impl Monitor {
    async fn poll<Fut: Future<Output = Foreground>>(
        &self,
        terminal: TerminalProbe<'_>,
        foreground: impl Fn(&Map<String, Value>) -> Fut,
    ) -> anyhow::Result<()> {
        let rows = self
            .pool
            .get()
            .await?
            .query(
                "SELECT s.id, s.machine_id, s.status, s.updated_at, s.terminal_context
                 FROM sessions s
                 WHERE s.machine_id = $1 AND s.status = ANY($2)
                   AND s.updated_at IS NOT NULL
                   AND jsonb_typeof(s.terminal_context) = 'object'
                   AND NOT EXISTS (
                       SELECT 1 FROM agent_runs r
                       WHERE r.id = s.agent_run_id AND r.status IN ('pending', 'running')
                   )",
                &[&self.machine_id, &&TERMINAL_OWNER_STATUSES[..]],
            )
            .await?;
        for row in rows {
            let Value::Object(terminal_context) = row.try_get(4)? else {
                continue;
            };
            let candidate = Candidate {
                id: row.try_get(0)?,
                machine_id: row.try_get(1)?,
                status: row.try_get(2)?,
                updated_at: row.try_get(3)?,
                terminal_context,
            };
            if let Err(error) = self.check(&candidate, terminal, &foreground).await {
                tracing::warn!(session_id = %candidate.id, %error, "session liveness check failed");
            }
        }
        Ok(())
    }

    async fn check<Fut: Future<Output = Foreground>>(
        &self,
        candidate: &Candidate,
        terminal: TerminalProbe<'_>,
        foreground: &impl Fn(&Map<String, Value>) -> Fut,
    ) -> anyhow::Result<bool> {
        if candidate.machine_id != self.machine_id
            || !TERMINAL_OWNER_STATUSES.contains(&candidate.status.as_str())
        {
            return Ok(false);
        }
        let registration = self
            .processor
            .as_ref()
            .and_then(|processor| processor.registration_snapshot(candidate.id));
        let expired = if let Some(native) = candidate.native_terminal() {
            if matches!(terminal, TerminalProbe::Unavailable) {
                return Ok(false);
            }
            let Ok(native) = Uuid::parse_str(native) else {
                return Ok(false);
            };
            let bound = self
                .pool
                .transaction(None, async |tx| live_for_session(tx, candidate.id).await)
                .await?;
            if bound.is_some() {
                return Ok(false);
            }
            let host_epoch = terminal.epoch();
            expire_if_paused_terminal_exited(
                &self.pool,
                candidate.id,
                native,
                self.machine_id,
                candidate.updated_at,
                host_epoch.as_deref(),
                &self.status_sink,
            )
            .await?
        } else {
            if recorded_pid(&candidate.terminal_context).is_none()
                || !matches!(
                    foreground(&candidate.terminal_context).await,
                    Foreground::Ownerless
                )
            {
                return Ok(false);
            }
            expire_if_active(
                &self.pool,
                candidate.id,
                self.machine_id,
                candidate.updated_at,
                &self.status_sink,
            )
            .await?
        };
        let Some(row) = expired else {
            return Ok(false);
        };
        self.clean_up(&row, terminal, registration.as_ref()).await;
        Ok(true)
    }

    async fn clean_up(
        &self,
        row: &SessionRow,
        terminal: TerminalProbe<'_>,
        registration: Option<&RegistrationSnapshot>,
    ) {
        let scope = HookMutationScope {
            machine_id: row.machine_id,
            project_id: row.project_id,
        };
        match self
            .pool
            .transaction(None, async |tx| -> Result<bool, TransactionError> {
                if !lock_expired_version(tx, row).await? {
                    return Ok(false);
                }
                if let (Some(processor), Some(snapshot)) = (&self.processor, registration) {
                    processor.unregister_if_current(snapshot);
                }
                retire_session_hook_effects_in(tx, row.id, Utc::now()).await?;
                Ok(true)
            })
            .await
        {
            Ok(false) => return,
            Ok(true) => {}
            Err(error) => {
                tracing::warn!(session_id = %row.id, %error, "failed to retire session hook effects");
            }
        }
        if !matches!(terminal, TerminalProbe::Unavailable) {
            match self.settle_terminal(row).await {
                Ok(false) => return,
                Ok(true) => {}
                Err(error) => {
                    tracing::warn!(session_id = %row.id, %error, "failed to settle expired session terminal");
                }
            }
        }
        if self
            .summaries
            .schedule(CompactionTarget { id: row.id, scope })
            .is_err()
        {
            tracing::warn!(session_id = %row.id, "failed to schedule expired session summary");
        }
    }

    async fn settle_terminal(&self, row: &SessionRow) -> anyhow::Result<bool> {
        self.pool
            .transaction(None, async |tx| -> anyhow::Result<bool> {
                let observed = tx
                    .query_opt(
                        "SELECT id, agent_run_id
                         FROM terminals WHERE session_id = $1 AND machine_id = $2 AND project_id = $3
                           AND state IN ('pending', 'live')
                         ORDER BY updated_at DESC LIMIT 1",
                        &[&row.id, &row.machine_id, &row.project_id],
                    )
                    .await?;
                let Some(observed) = observed else {
                    return Ok(lock_expired_version(tx, row).await?);
                };
                let id: Uuid = observed.try_get(0)?;
                let run_id: Option<Uuid> = observed.try_get(1)?;

                // Seat binding locks the session first. Run termination locks its pane first.
                if run_id.is_none() && !lock_expired_version(tx, row).await? {
                    return Ok(false);
                }
                let bound = tx
                    .query_opt(
                        "SELECT ownership = 'gobby' AND agent_run_id IS NULL
                         FROM terminals WHERE id = $1 AND session_id = $2
                           AND machine_id = $3 AND project_id = $4
                           AND agent_run_id IS NOT DISTINCT FROM $5
                           AND state IN ('pending', 'live') FOR UPDATE",
                        &[&id, &row.id, &row.machine_id, &row.project_id, &run_id],
                    )
                    .await?;
                if run_id.is_some() && !lock_expired_version(tx, row).await? {
                    return Ok(false);
                }
                if let Some(bound) = bound {
                    if bound.try_get(0)? {
                        tx.execute(
                            "UPDATE terminals SET session_id = NULL, updated_at = now() WHERE id = $1",
                            &[&id],
                        )
                        .await?;
                    } else {
                        mark_exited_in(tx, id).await?;
                    }
                }
                Ok(true)
            })
            .await
    }
}

async fn lock_expired_version(
    tx: &Transaction<'_>,
    row: &SessionRow,
) -> Result<bool, TransactionError> {
    // Revival updates this row. SHARE blocks that update while allowing terminal FK checks.
    Ok(tx
        .query_opt(
            "SELECT id FROM sessions
             WHERE id = $1 AND machine_id = $2 AND project_id = $3
               AND source = $4 AND external_id = $5 AND status = 'expired' AND updated_at = $6
             FOR SHARE",
            &[
                &row.id,
                &row.machine_id,
                &row.project_id,
                &row.source,
                &row.external_id,
                &row.updated_at,
            ],
        )
        .await?
        .is_some())
}

struct Candidate {
    id: Uuid,
    machine_id: Uuid,
    status: String,
    updated_at: DateTime<Utc>,
    terminal_context: Map<String, Value>,
}

impl Candidate {
    fn native_terminal(&self) -> Option<&str> {
        if !matches!(self.status.as_str(), "paused" | "waiting" | "idle") {
            return None;
        }
        self.terminal_context
            .get("gobby_terminal_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
    }
}

async fn poll_loop<Fut: Future<Output = ()>>(
    interval: Duration,
    ready: impl Fn() -> bool,
    mut stop: watch::Receiver<bool>,
    mut sweep: impl FnMut() -> Fut,
) {
    tracing::info!(target: "gobby.sessions", "session liveness monitor started");
    while !*stop.borrow() {
        tokio::select! {
            biased;
            result = stop.changed() => {
                if result.is_err() || *stop.borrow_and_update() {
                    break;
                }
            }
            () = tokio::time::sleep(interval) => {
                if ready() {
                    sweep().await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
