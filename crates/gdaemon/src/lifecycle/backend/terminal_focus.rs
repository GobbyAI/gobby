//! Reports Rust-owned viewer focus to the worker while it still sends terminal wakes.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gobby_terminals::leases::{FocusChange, Registry};
use gobby_terminals::ws::TerminalHandle;
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};
use tokio::time::{Instant, sleep};
use uuid::Uuid;

use super::BackendSupervisor;
use crate::lifecycle::worker_handshake::{WorkerChannel, WorkerSession, perform_recovery_invoke};
use crate::lifecycle::worker_ops::WorkerOpClient;
use crate::lifecycle::worker_phases::{RecoveryFailure, WorkerStartError};

const OP: &str = "terminal_focus_changed";
const START_STEP: &str = "terminal_focus_refill";
const REPORT_TIMEOUT: Duration = Duration::from_secs(2);
const RETRY_INTERVAL: Duration = Duration::from_secs(1);

#[cfg(test)]
mod tests;

pub(super) struct TerminalFocus {
    handle: Arc<TerminalHandle>,
    restored_sequence: AtomicU64,
}

impl BackendSupervisor {
    pub(crate) fn with_terminal_focus(mut self, handle: Arc<TerminalHandle>) -> Self {
        self.terminal_focus = Some(TerminalFocus {
            handle,
            restored_sequence: AtomicU64::new(0),
        });
        self
    }
}

impl TerminalFocus {
    pub(super) fn registry(&self) -> Option<Arc<Registry>> {
        self.handle
            .current()
            .map(|lease| Arc::clone(lease.registry()))
    }

    pub(super) async fn restore<C: WorkerChannel>(
        &self,
        channel: &mut C,
        session: &mut WorkerSession,
    ) -> Result<(), WorkerStartError> {
        let registry = self
            .registry()
            .ok_or_else(|| WorkerStartError::PhaseRefused {
                phase: START_STEP,
                message: "native viewer registry is unavailable".into(),
            })?;
        let snapshot = registry.focus_snapshot().await;
        let params = Report {
            epoch: registry.epoch(),
            generation: session.generation(),
            sequence: 1,
        }
        .params(Update::Snapshot(&snapshot.terminals));
        let answer = perform_recovery_invoke(channel, session, OP, params)
            .await
            .map_err(|error| {
                WorkerStartError::from_exchange(START_STEP, error, |error| {
                    WorkerStartError::Recovery {
                        step: START_STEP,
                        cause: RecoveryFailure::Call(error),
                    }
                })
            })?;
        if answer != Value::Bool(true) {
            return Err(WorkerStartError::PhaseRefused {
                phase: START_STEP,
                message: "worker refused the complete viewer focus set".into(),
            });
        }
        self.restored_sequence
            .store(snapshot.sequence, Ordering::Relaxed);
        Ok(())
    }

    pub(super) fn forward(
        &self,
        mut current: watch::Receiver<Option<WorkerOpClient>>,
        generation: u64,
    ) {
        let Some(client) = current.borrow_and_update().clone() else {
            return;
        };
        let Some(registry) = self.registry() else {
            return;
        };
        let restored = self.restored_sequence.load(Ordering::Relaxed);
        tokio::spawn(async move {
            // This task is owned by the attached generation, including while the registry is idle.
            tokio::select! {
                _ = current.changed() => {},
                () = forward(registry, client, generation, restored) => {},
            }
        });
    }
}

struct Report {
    epoch: Uuid,
    generation: u64,
    sequence: u64,
}

enum Update<'a> {
    RefillPending,
    Snapshot(&'a [Uuid]),
    Change(FocusChange),
}

impl Report {
    fn params(&self, update: Update<'_>) -> Value {
        let mut params = json!({
            "epoch": self.epoch,
            "generation": self.generation,
            "sequence": self.sequence,
            "kind": "refill_pending",
            "focused_terminals": null,
            "terminal_id": null,
            "focused": null,
        });
        match update {
            Update::RefillPending => {}
            Update::Snapshot(terminals) => {
                params["kind"] = json!("snapshot");
                params["focused_terminals"] = json!(terminals);
            }
            Update::Change(change) => {
                params["kind"] = json!("change");
                params["terminal_id"] = json!(change.terminal_id);
                params["focused"] = json!(change.focused);
            }
        }
        params
    }

    async fn send(&mut self, client: &WorkerOpClient, update: Update<'_>) -> bool {
        self.sequence += 1;
        matches!(
            client
                .invoke(OP, self.params(update), Instant::now() + REPORT_TIMEOUT)
                .await,
            Ok(Value::Bool(true))
        )
    }
}

async fn forward(
    registry: Arc<Registry>,
    client: WorkerOpClient,
    generation: u64,
    mut cursor: u64,
) {
    let mut changes = registry.subscribe_focus();
    let mut report = Report {
        epoch: registry.epoch(),
        generation,
        sequence: 1,
    };
    // The worker only attaches after recovery. Close the delivery gap with a complete set.
    let mut refill = registry.focus_snapshot().await.sequence != cursor;
    let mut outage = false;
    loop {
        if refill {
            let pending = report.send(&client, Update::RefillPending).await;
            let snapshot = registry.focus_snapshot().await;
            if pending
                && report
                    .send(&client, Update::Snapshot(&snapshot.terminals))
                    .await
            {
                cursor = snapshot.sequence;
                refill = false;
                outage = false;
            } else {
                if !outage {
                    tracing::warn!(target: "gobby.lifecycle", generation, "terminal focus refill was not acknowledged");
                    outage = true;
                }
                sleep(RETRY_INTERVAL).await;
            }
            continue;
        }
        match changes.recv().await {
            Ok(change) if change.sequence <= cursor => {}
            Ok(change) => {
                if report.send(&client, Update::Change(change)).await {
                    cursor = change.sequence;
                } else {
                    tracing::warn!(target: "gobby.lifecycle", generation, terminal_id = %change.terminal_id, "terminal focus report was not acknowledged; retrying with a complete set");
                    outage = true;
                    refill = true;
                }
            }
            Err(broadcast::error::RecvError::Lagged(_)) => refill = true,
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}
