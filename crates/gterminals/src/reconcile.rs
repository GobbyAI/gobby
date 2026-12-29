//! Reconcile an accepted host inventory under its observed machine and epoch.

use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    time::Duration,
};

use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::{Pool, Transaction};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::timeout;
use uuid::Uuid;

use crate::{
    control::Inventory,
    repository::{self, Backend, State, Terminal},
    workspace_placement::PlacementAttempt,
};

const RUNTIME_DEADLINE: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum ReconcileError {
    #[error(transparent)]
    Database(#[from] gobby_core::postgres_pool::TransactionError),
    #[error(transparent)]
    Repository(#[from] repository::RepositoryError),
    #[error("invalid host inventory: {0}")]
    Inventory(String),
    #[error("terminal runtime operation timed out")]
    RuntimeTimeout,
    #[error("untracked host child could not be proven dead")]
    UnprovenKill,
    #[error("terminal runtime or paired run settlement failed")]
    Runtime(#[from] anyhow::Error),
}

#[derive(Debug, Clone, Copy)]
pub enum Observation<'a> {
    Accepted(&'a Inventory),
    Refused,
}

/// Match a post-reconciliation inventory to durable rows for occupancy recovery.
/// The caller must authenticate the observation and fence the startup lease.
pub fn match_reconciled_inventory<'a>(
    machine: Uuid,
    epochs: &crate::host::EpochSnapshot,
    observation: Observation<'_>,
    rows: &'a [Terminal],
) -> Result<Vec<&'a Terminal>, ReconcileError> {
    let Observation::Accepted(inventory) = observation else {
        return Err(ReconcileError::Inventory("host observation refused".into()));
    };
    if epochs.machine_id != machine
        || epochs.current_epoch.as_deref() != Some(inventory.epoch.as_str())
        || epochs.exited_epochs.contains(&inventory.epoch)
    {
        return Err(ReconcileError::Inventory(
            "host epoch is not current".into(),
        ));
    }
    let entries = complete_entries(inventory)?;
    let mut matched = Vec::with_capacity(entries.len());
    let mut seen = BTreeSet::new();
    for row in rows {
        if row.machine_id != machine || row.backend != Backend::Native || !seen.insert(row.id) {
            return Err(ReconcileError::Inventory(
                "invalid durable terminal set".into(),
            ));
        }
        if let Some(entry) = entries.get(&row.id) {
            if !entry.matches_reconciled(row, &inventory.epoch) {
                return Err(ReconcileError::Inventory(format!(
                    "host and durable identity differ for terminal {}",
                    row.id
                )));
            }
            matched.push(row);
        } else if !undispatched_workspace_placement(row) {
            return Err(ReconcileError::Inventory(format!(
                "durable terminal {} is absent from the host",
                row.id
            )));
        }
    }
    if matched.len() != entries.len() {
        return Err(ReconcileError::Inventory(
            "host contains a child without a reconciled durable terminal".into(),
        ));
    }
    Ok(matched)
}

// Placement restore separately claims the durable attempt even if it never
// reached the host. Any record of dispatch requires a matching child here.
fn undispatched_workspace_placement(row: &Terminal) -> bool {
    row.state == State::Pending
        && row.host_epoch.is_none()
        && row.locator.is_none()
        && row.locator_key.is_none()
        && row.process.is_none()
        && row
            .spawn_key
            .as_deref()
            .is_some_and(|key| PlacementAttempt::from_key(row.id, key).is_ok())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessStatus {
    Alive,
    Dead,
    Unknown,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub now: DateTime<Utc>,
    pub spawn_in_doubt: Duration,
    pub settle_indeterminate: bool,
    /// Proven-dead native host epochs on this machine; use an empty set without evidence.
    /// Epochs are opaque, unique identities and death must be monotonic. A producer
    /// may snapshot this machine's native row epochs, then confirm the observed
    /// epoch is still live by ping, and supply the snapshot minus that epoch.
    /// Reversing that order could include a newly live epoch; a stale snapshot
    /// cannot authorize settlement of epochs absent from the snapshot.
    pub dead_host_epochs: std::collections::BTreeSet<String>,
}

/// Runtime truth and run-family settlement share the row transaction.
/// Implementations write paired run evidence through `tx`, never a separate connection,
/// and reject a missing run or a run bound to a different machine/terminal. `kill`
/// must send the observed epoch to the host and return true only after proven death.
pub trait Effects: Sync {
    /// Local prepared spawns are settled exclusively by their current owner.
    fn holds(&self, _terminal_id: Uuid) -> bool {
        false
    }
    fn process_status(
        &self,
        terminal: &Terminal,
    ) -> impl Future<Output = anyhow::Result<ProcessStatus>> + Send;
    fn kill(
        &self,
        host_epoch: &str,
        host_terminal_id: &str,
    ) -> impl Future<Output = anyhow::Result<bool>> + Send;
    fn settle_run(
        &self,
        tx: &Transaction<'_>,
        before: &Terminal,
        after: &Terminal,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// Told of each row whose new state has committed. It only queues, so an announcement
    /// can neither delay nor fail a settlement.
    fn settled(&self, _row: &Terminal) {}
}

#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum CommitState {
    Prepared,
    #[default]
    Committed,
}

#[derive(Debug, Deserialize)]
struct HostEntry {
    spawn_key: String,
    host_terminal_id: Option<String>,
    #[serde(default)]
    commit_state: CommitState,
    pgid: Option<i32>,
    start_time: Option<Value>,
}

impl HostEntry {
    fn matches_reconciled(&self, row: &Terminal, epoch: &str) -> bool {
        let Some(slot) = self.host_terminal_id.as_deref() else {
            return false;
        };
        let process = row.process.as_ref();
        let locator_slot = row
            .locator
            .as_ref()
            .and_then(|locator| locator["host_terminal_id"].as_str());
        let locator_key_matches = row
            .locator_key
            .as_ref()
            .is_some_and(|key| *key == format!("native:{epoch}:{slot}"));
        let state_matches = match (self.commit_state, row.state) {
            (CommitState::Committed, State::Live) => {
                row.host_epoch.as_deref() == Some(epoch)
                    && locator_slot == Some(slot)
                    && locator_key_matches
            }
            (CommitState::Prepared, State::Pending) => {
                // Before commit, the durable process can precede the live epoch and locator.
                row.host_epoch.as_deref().is_none_or(|bound| bound == epoch)
                    && (row.locator.is_none() || locator_slot == Some(slot))
                    && (row.locator_key.is_none() || locator_key_matches)
            }
            _ => false,
        };
        state_matches
            && row.spawn_key.as_deref() == Some(self.spawn_key.as_str())
            && process.and_then(|value| value["host_terminal_id"].as_str()) == Some(slot)
            && process.and_then(|value| value["pgid"].as_i64()) == self.pgid.map(i64::from)
            && self.matches_start_time(process.and_then(|value| value.get("start_time")))
    }

    fn matches_start_time(&self, stored: Option<&Value>) -> bool {
        let Some(observed) = self.start_time.as_ref().and_then(Value::as_f64) else {
            return false;
        };
        // The Python launcher persists integer seconds. Preserve full precision
        // when the durable value carries a fractional timestamp.
        match stored {
            Some(value) if value.is_i64() => value.as_f64() == Some(observed.trunc()),
            Some(value) => value.as_f64() == Some(observed),
            None => false,
        }
    }

    fn slot(&self, id: Uuid) -> String {
        self.host_terminal_id
            .clone()
            .unwrap_or_else(|| id.to_string())
    }

    fn merge_process(&self, row: &mut Terminal) {
        let mut process = row.process.clone().unwrap_or_else(|| json!({}));
        if let Some(map) = process.as_object_mut() {
            map.insert("host_terminal_id".into(), json!(self.slot(row.id)));
            if let Some(pgid) = self.pgid {
                map.insert("pgid".into(), json!(pgid));
                if let Some(start) = &self.start_time {
                    map.insert("start_time".into(), start.clone());
                }
            }
        }
        row.process = Some(process);
    }
}

fn inventory_entries(inventory: &Inventory) -> Result<BTreeMap<Uuid, HostEntry>, ReconcileError> {
    if inventory.epoch.is_empty() {
        return Err(ReconcileError::Inventory("empty host epoch".into()));
    }
    let mut entries = BTreeMap::new();
    let mut spawn_keys = BTreeSet::new();
    let mut host_slots = BTreeSet::new();
    for value in &inventory.terminals {
        let raw_id = value
            .get("terminal_id")
            .and_then(Value::as_str)
            .ok_or_else(|| ReconcileError::Inventory("missing terminal identity".into()))?;
        // Non-UUID inventory identities are not native children.
        let Ok(id) = Uuid::parse_str(raw_id) else {
            continue;
        };
        let entry: HostEntry = serde_json::from_value(value.clone())
            .map_err(|error| ReconcileError::Inventory(error.to_string()))?;
        if entry.spawn_key.is_empty()
            || entry.host_terminal_id.as_deref() == Some("")
            || entry.pgid.is_some_and(|pgid| pgid <= 0)
        {
            return Err(ReconcileError::Inventory(
                "invalid native process identity".into(),
            ));
        }
        if !spawn_keys.insert(entry.spawn_key.clone()) || !host_slots.insert(entry.slot(id)) {
            return Err(ReconcileError::Inventory(
                "duplicate spawn key or host slot".into(),
            ));
        }
        if entries.insert(id, entry).is_some() {
            return Err(ReconcileError::Inventory(format!(
                "duplicate durable identity {id}"
            )));
        }
    }
    Ok(entries)
}

/// Refuses an inventory that leaves a child without its proven process identity.
pub(crate) fn ensure_complete(inventory: &Inventory) -> Result<(), ReconcileError> {
    complete_entries(inventory).map(drop)
}

fn complete_entries(inventory: &Inventory) -> Result<BTreeMap<Uuid, HostEntry>, ReconcileError> {
    let entries = inventory_entries(inventory)?;
    if entries.len() != inventory.terminals.len()
        || inventory
            .terminals
            .iter()
            .any(|value| value.get("commit_state").is_none())
        || entries.values().any(|entry| {
            entry.host_terminal_id.is_none()
                || entry.pgid.is_none()
                || !entry
                    .start_time
                    .as_ref()
                    .and_then(Value::as_f64)
                    .is_some_and(|time| time > 0.0)
        })
    {
        return Err(ReconcileError::Inventory(
            "incomplete host child identity".into(),
        ));
    }
    Ok(entries)
}

pub(crate) fn same_attempt(snapshot: &Terminal, current: &Terminal) -> bool {
    snapshot.id == current.id
        && snapshot.backend == current.backend
        && snapshot.ownership == current.ownership
        && snapshot.machine_id == current.machine_id
        && snapshot.project_id == current.project_id
        && snapshot.session_id == current.session_id
        && snapshot.agent_run_id == current.agent_run_id
        && snapshot.host_epoch == current.host_epoch
        && snapshot.spawn_key == current.spawn_key
        && snapshot.state == current.state
        && snapshot.attempt_generation == current.attempt_generation
        && snapshot.attempt_started_at == current.attempt_started_at
}

async fn kill(effects: &impl Effects, epoch: &str, slot: &str) -> Result<bool, ReconcileError> {
    Ok(timeout(RUNTIME_DEADLINE, effects.kill(epoch, slot))
        .await
        .map_err(|_| ReconcileError::RuntimeTimeout)??)
}

async fn kill_untracked(
    effects: &impl Effects,
    epoch: &str,
    slot: &str,
) -> Result<(), ReconcileError> {
    if kill(effects, epoch, slot).await? {
        Ok(())
    } else {
        Err(ReconcileError::UnprovenKill)
    }
}

/// Returns the row to announce once the transaction has committed a new state.
pub(crate) async fn persist(
    tx: &Transaction<'_>,
    before: &Terminal,
    after: &Terminal,
    effects: &impl Effects,
) -> Result<Option<Terminal>, ReconcileError> {
    if before == after || !repository::settle(tx, before, after).await? {
        return Ok(None);
    }
    effects.settle_run(tx, before, after).await?;
    Ok((before.state != after.state).then(|| after.clone()))
}

/// Rejected adoption never reads rows or invokes runtime effects. Accepted inventories
/// settle each captured attempt in its own locked transaction; replay performs no writes.
pub async fn reconcile(
    pool: &Pool,
    machine: Uuid,
    observation: Observation<'_>,
    options: &Options,
    effects: &impl Effects,
) -> Result<(), ReconcileError> {
    let Observation::Accepted(inventory) = observation else {
        return Ok(());
    };
    let entries = inventory_entries(inventory)?;
    let (rows, snapshots) = pool
        .transaction(None, async |tx| {
            let rows = repository::list_reconcilable(tx, machine).await?;
            let mut snapshots = BTreeMap::new();
            for id in entries.keys() {
                snapshots.insert(*id, repository::get(tx, *id).await?);
            }
            Ok::<_, ReconcileError>((rows, snapshots))
        })
        .await?;

    for (id, entry) in &entries {
        if effects.holds(*id) {
            continue;
        }
        let mut settled = None;
        pool.transaction(None, async |tx| {
            let current = repository::get_for_update(tx, *id).await?;
            let snapshot = snapshots.get(id).and_then(Option::as_ref);
            match (snapshot, current.as_ref()) {
                (Some(before), Some(now)) if !same_attempt(before, now) => return Ok(()),
                (None, Some(now)) if matches!(now.state, State::Pending | State::Live) => {
                    return Ok(());
                }
                (Some(_), None) => return Ok(()),
                _ => {}
            }
            if effects.holds(*id) {
                return Ok(());
            }
            let Some(current) = current else {
                kill_untracked(effects, &inventory.epoch, &entry.slot(*id)).await?;
                return Ok(());
            };
            // A row rebound to a newer host is outside this observation's authority.
            if current.machine_id == machine
                && current
                    .host_epoch
                    .as_deref()
                    .is_some_and(|epoch| epoch != inventory.epoch)
            {
                return Ok(());
            }
            if current.machine_id != machine
                || current.backend != Backend::Native
                || current.spawn_key.as_deref() != Some(&entry.spawn_key)
            {
                kill_untracked(effects, &inventory.epoch, &entry.slot(*id)).await?;
                return Ok(());
            }
            let mut after = current.clone();
            match (current.state, entry.commit_state) {
                (State::Pending, CommitState::Committed) => {
                    after.state = State::Live;
                    after.host_epoch = Some(inventory.epoch.clone());
                    after.locator = Some(json!({"host_terminal_id": entry.slot(*id)}));
                    after.locator_key =
                        Some(format!("native:{}:{}", inventory.epoch, entry.slot(*id)));
                    entry.merge_process(&mut after);
                }
                (State::Pending, CommitState::Prepared) => {
                    entry.merge_process(&mut after);
                    if options.settle_indeterminate
                        && kill(effects, &inventory.epoch, &entry.slot(*id)).await?
                    {
                        after.state = State::Exited;
                    }
                }
                (State::Orphaned, _) => {
                    after.host_epoch = Some(inventory.epoch.clone());
                    after.locator = Some(json!({"host_terminal_id": entry.slot(*id)}));
                    after.locator_key =
                        Some(format!("native:{}:{}", inventory.epoch, entry.slot(*id)));
                    // An omitted field cannot inherit the prior host's kill proof.
                    if let Some(process) = after.process.as_mut().and_then(Value::as_object_mut) {
                        for key in ["host_terminal_id", "pgid", "start_time"] {
                            process.remove(key);
                        }
                    }
                    entry.merge_process(&mut after);
                }
                _ => return Ok(()),
            }
            if after != current {
                after.updated_at = options.now;
                settled = persist(tx, &current, &after, effects).await?;
            }
            Ok::<_, ReconcileError>(())
        })
        .await?;
        if let Some(row) = &settled {
            effects.settled(row);
        }
    }

    for snapshot in rows {
        if effects.holds(snapshot.id)
            || entries
                .get(&snapshot.id)
                .is_some_and(|entry| snapshot.spawn_key.as_deref() == Some(&entry.spawn_key))
        {
            continue;
        }
        let mut settled = None;
        pool.transaction(None, async |tx| {
            // Orphaning a live terminal also parks its run.
            if snapshot.state == State::Live
                && let Some(run) = snapshot.agent_run_id
            {
                repository::lock_run(tx, run).await?;
            }
            let Some(current) = repository::get_for_update(tx, snapshot.id).await? else {
                return Ok(());
            };
            if !same_attempt(&snapshot, &current)
                || effects.holds(current.id)
                || current.machine_id != machine
                || current.backend != Backend::Native
            {
                return Ok(());
            }
            let mut after = current.clone();
            let dead_epoch = current.host_epoch.as_deref().is_some_and(|epoch| {
                epoch != inventory.epoch && options.dead_host_epochs.contains(epoch)
            });
            match current.state {
                State::Pending => {
                    let age = options
                        .now
                        .signed_duration_since(current.attempt_started_at);
                    if !options.settle_indeterminate
                        && (options.now < current.attempt_started_at
                            || age.to_std().unwrap_or_default() < options.spawn_in_doubt)
                    {
                        return Ok(());
                    }
                    after.state = State::Exited;
                }
                State::Live if current.host_epoch.as_deref() == Some(&inventory.epoch) => {
                    match absent_process_status(effects, &current).await? {
                        ProcessStatus::Alive => return Ok(()),
                        ProcessStatus::Dead => after.state = State::Exited,
                        ProcessStatus::Unknown => after.state = State::Orphaned,
                    }
                }
                State::Orphaned if current.host_epoch.as_deref() == Some(&inventory.epoch) => {
                    after.state = State::Exited;
                }
                State::Live if dead_epoch => after.state = State::Orphaned,
                State::Orphaned if dead_epoch => {
                    if absent_process_status(effects, &current).await? != ProcessStatus::Dead {
                        return Ok(());
                    }
                    after.state = State::Exited;
                }
                _ => return Ok(()),
            }
            after.updated_at = options.now;
            settled = persist(tx, &current, &after, effects).await?;
            Ok::<_, ReconcileError>(())
        })
        .await?;
        if let Some(row) = &settled {
            effects.settled(row);
        }
    }
    Ok(())
}

pub(crate) async fn absent_process_status(
    effects: &impl Effects,
    terminal: &Terminal,
) -> Result<ProcessStatus, ReconcileError> {
    if terminal
        .process
        .as_ref()
        .and_then(|process| process.get("pgid"))
        .is_none_or(Value::is_null)
    {
        return Ok(ProcessStatus::Dead);
    }
    timeout(RUNTIME_DEADLINE, effects.process_status(terminal))
        .await
        .map_err(|_| ReconcileError::RuntimeTimeout)?
        .map_err(Into::into)
}
