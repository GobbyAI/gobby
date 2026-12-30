//! Settles terminal rows from what the owned native host reports: its inventory after an
//! event gap, its exit events, and its death. Launches read [`Ready`] before they reserve.

use std::{sync::Arc, time::Duration};

use anyhow::{Context as _, ensure};
use chrono::Utc;
use gobby_core::{postgres_pool::Pool, write_fence::WriteFence};
use serde_json::Value;
use tokio::sync::{Mutex, watch};
use uuid::Uuid;

use crate::{
    control::{HostEvent, HostEventKind, Inventory},
    host::EpochSnapshot,
    reconcile::{self, Observation, ProcessStatus, ReconcileError},
    repository::{self, Backend, State, Terminal},
};

/// The authority under which every reconcilable row matches the host's inventory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ready {
    pub machine_id: Uuid,
    pub host_epoch: String,
    pub fence: WriteFence,
}

pub trait HostEffects: reconcile::Effects {
    /// Runs after the reconcile and before readiness is published; an error withholds it.
    fn reconciled(&self, ready: &Ready) -> impl Future<Output = anyhow::Result<()>> + Send;

    /// Ends the recorded process group of a row whose host died, unless its id was reused.
    fn reap(&self, terminal: &Terminal) -> impl Future<Output = ()> + Send;
}

/// The recovered epoch and the last event applied to it.
struct Cursor {
    epoch: String,
    seq: u64,
}

pub struct Settler<E> {
    pool: Arc<Pool>,
    machine: Uuid,
    fence: WriteFence,
    spawn_in_doubt: Duration,
    effects: E,
    ready: watch::Sender<Option<Ready>>,
    /// Held through each operation, so they never interleave.
    cursor: Mutex<Option<Cursor>>,
}

impl<E: HostEffects> Settler<E> {
    pub fn new(
        pool: Arc<Pool>,
        machine: Uuid,
        fence: WriteFence,
        spawn_in_doubt: Duration,
        effects: E,
    ) -> Self {
        Self {
            pool,
            machine,
            fence,
            spawn_in_doubt,
            effects,
            ready: watch::Sender::new(None),
            cursor: Mutex::new(None),
        }
    }

    pub fn effects(&self) -> &E {
        &self.effects
    }

    pub fn ready(&self) -> watch::Receiver<Option<Ready>> {
        self.ready.subscribe()
    }

    /// Withdraws readiness; the event stream broke or the host is unavailable. A recovery
    /// still running must be dropped by its caller, or it publishes readiness again.
    pub fn interrupt(&self) {
        self.ready.send_if_modified(|ready| ready.take().is_some());
    }

    /// Reconciles a complete inventory, then applies the events seen after its cut.
    pub async fn recover(
        &self,
        epochs: &EpochSnapshot,
        inventory: &Inventory,
        replay: &[HostEvent],
    ) -> anyhow::Result<()> {
        self.interrupt();
        let mut cursor = self.cursor.lock().await;
        ensure!(
            epochs.machine_id == self.machine
                && epochs.current_epoch.as_deref() == Some(inventory.epoch.as_str())
                && !epochs.exited_epochs.contains(&inventory.epoch),
            "the inventory is not of the current terminal host"
        );
        reconcile::ensure_complete(inventory)?;
        let options = reconcile::Options {
            now: Utc::now(),
            spawn_in_doubt: self.spawn_in_doubt,
            // Only a launch's owner can tell a prepared child from an abandoned one.
            settle_indeterminate: false,
            dead_host_epochs: epochs.exited_epochs.clone(),
        };
        let current = cursor.insert(Cursor {
            epoch: inventory.epoch.clone(),
            seq: inventory.seq,
        });
        self.fenced(async {
            reconcile::reconcile(
                &self.pool,
                self.machine,
                Observation::Accepted(inventory),
                &options,
                &self.effects,
            )
            .await?;
            for event in replay {
                self.apply(current, event).await?;
            }
            let ready = Ready {
                machine_id: self.machine,
                host_epoch: inventory.epoch.clone(),
                fence: self.fence.clone(),
            };
            self.effects.reconciled(&ready).await?;
            ensure!(!self.fence.is_lost(), "the write fence was lost");
            self.ready.send_replace(Some(ready));
            Ok(())
        })
        .await
    }

    /// Applies one event of the recovered epoch, once and in sequence.
    pub async fn observe(&self, event: &HostEvent) -> anyhow::Result<()> {
        let mut cursor = self.cursor.lock().await;
        let current = cursor
            .as_mut()
            .filter(|_| self.ready.borrow().is_some())
            .context("no recovered terminal inventory")?;
        let applied = self.fenced(self.apply(current, event)).await;
        if applied.is_err() {
            self.interrupt();
        }
        applied
    }

    /// Orphans the live rows of a dead host, interrupts their runs and reaps their processes.
    pub async fn host_died(&self) -> anyhow::Result<()> {
        self.interrupt();
        let mut cursor = self.cursor.lock().await;
        let Some(epoch) = cursor.as_ref().map(|cursor| cursor.epoch.clone()) else {
            return Ok(());
        };
        self.fenced(async {
            let rows = self
                .pool
                .transaction(None, async |tx| {
                    repository::list_reconcilable(tx, self.machine).await
                })
                .await?;
            for row in rows {
                let own = row.host_epoch.as_ref().is_none_or(|bound| *bound == epoch);
                if !own || row.state == State::Orphaned || self.effects.holds(row.id) {
                    continue;
                }
                if row.state == State::Live {
                    self.settle(row.id, row.agent_run_id, State::Orphaned, |now| {
                        now.state == State::Live && reconcile::same_attempt(&row, now)
                    })
                    .await?;
                }
                self.effects.reap(&row).await;
            }
            Ok(())
        })
        .await?;
        *cursor = None;
        Ok(())
    }

    /// Settles orphaned rows of recorded dead hosts as exited once their processes are gone.
    pub async fn settle_orphans(&self, epochs: &EpochSnapshot) -> anyhow::Result<()> {
        ensure!(
            epochs.machine_id == self.machine,
            "the host epochs belong to another machine"
        );
        // A running recovery or host death settles rows itself. The next pass comes back.
        let Ok(_settling) = self.cursor.try_lock() else {
            return Ok(());
        };
        self.fenced(async {
            let rows = self
                .pool
                .transaction(None, async |tx| {
                    repository::list_reconcilable(tx, self.machine).await
                })
                .await?;
            for row in rows {
                let dead_host = row
                    .host_epoch
                    .as_ref()
                    .is_some_and(|epoch| epochs.exited_epochs.contains(epoch));
                if !dead_host || row.state != State::Orphaned || self.effects.holds(row.id) {
                    continue;
                }
                // Anything but a proven death keeps the row for a later pass.
                if !matches!(
                    reconcile::absent_process_status(&self.effects, &row).await,
                    Ok(ProcessStatus::Dead)
                ) {
                    continue;
                }
                self.settle(row.id, None, State::Exited, |now| {
                    reconcile::same_attempt(&row, now)
                })
                .await?;
            }
            Ok(())
        })
        .await
    }

    async fn apply(&self, cursor: &mut Cursor, event: &HostEvent) -> anyhow::Result<()> {
        if event.epoch != cursor.epoch || event.seq <= cursor.seq {
            return Ok(());
        }
        ensure!(
            cursor.seq.checked_add(1) == Some(event.seq),
            "terminal host events were skipped"
        );
        if let HostEventKind::TerminalExited {
            terminal_id,
            host_terminal_id,
            exit_code,
        } = &event.kind
            && let Ok(id) = Uuid::parse_str(terminal_id)
        {
            // Nothing else keeps a dead terminal's exit code, so the log is its record.
            tracing::info!(target: "gobby.terminals", terminal_id = %id, ?exit_code, "Terminal exited");
            // A running launch's row too: its exit is reported once, and the row lock orders
            // it with the launch that makes the row live.
            self.settle(id, None, State::Exited, |row| {
                let slot = row
                    .process
                    .as_ref()
                    .and_then(|process| process.get("host_terminal_id"))
                    .and_then(Value::as_str);
                matches!(row.state, State::Pending | State::Live)
                    && row
                        .host_epoch
                        .as_ref()
                        .is_none_or(|bound| *bound == event.epoch)
                    && slot == Some(host_terminal_id)
            })
            .await?;
        }
        cursor.seq = event.seq;
        Ok(())
    }

    /// Moves a row of this machine to `state` if `applies` still holds under its lock. `run`
    /// names the run that is settled with it; `applies` must check that the row still names it.
    async fn settle(
        &self,
        id: Uuid,
        run: Option<Uuid>,
        state: State,
        applies: impl Fn(&Terminal) -> bool + Send + Sync,
    ) -> Result<(), ReconcileError> {
        let mut settled = None;
        self.pool
            .transaction(None, async |tx| {
                if let Some(run) = run {
                    repository::lock_run(tx, run).await?;
                }
                let Some(current) = repository::get_for_update(tx, id).await? else {
                    return Ok(());
                };
                if current.machine_id != self.machine
                    || current.backend != Backend::Native
                    || !applies(&current)
                {
                    return Ok(());
                }
                let mut after = current.clone();
                after.state = state;
                after.updated_at = Utc::now();
                settled = reconcile::persist(tx, &current, &after, &self.effects).await?;
                Ok::<_, ReconcileError>(())
            })
            .await?;
        if let Some(row) = &settled {
            self.effects.settled(row);
        }
        Ok(())
    }

    /// Runs `work` under the write fence this settler was given, whatever the pool holds next.
    async fn fenced<T>(&self, work: impl Future<Output = anyhow::Result<T>>) -> anyhow::Result<T> {
        self.pool
            .capture_fence_for(&self.fence)
            .context("the terminal settler's write fence is not bound")?
            .scope(work)
            .await
    }
}

/// Drops the write latches a dead daemon left for web viewers on this machine's rows, under
/// the lease `ready` names. Every other key and the quarantine stay. Returns how many went.
/// This daemon stores no `ws:` latch of its own, so each one it finds is from a dead daemon.
pub async fn clear_viewer_latches(pool: &Pool, ready: &Ready) -> anyhow::Result<u64> {
    let rows = pool
        .capture_fence_for(&ready.fence)
        .context("the viewer latch cleanup's write fence is not bound")?
        .scope(pool.fenced_transaction(None, async |tx| {
            tx.query(
                "WITH stale AS (
                     SELECT t.id, array_agg(latch) AS latches
                     FROM terminals t
                     CROSS JOIN LATERAL jsonb_object_keys(
                         CASE jsonb_typeof(t.unresolved_writes)
                             WHEN 'object' THEN t.unresolved_writes ELSE '{}'::jsonb END) latch
                     WHERE t.machine_id=$1::text::uuid AND starts_with(latch, 'ws:')
                     GROUP BY t.id)
                 UPDATE terminals t
                 SET unresolved_writes=t.unresolved_writes - stale.latches, updated_at=now()
                 FROM stale WHERE t.id=stale.id
                 RETURNING cardinality(stale.latches)::bigint",
                &[&ready.machine_id.to_string()],
            )
            .await
        }))
        .await?;
    let mut cleared = 0;
    for row in rows {
        cleared += u64::try_from(row.try_get::<_, i64>(0)?)?;
    }
    Ok(cleared)
}
