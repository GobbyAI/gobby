//! Starts a process on this machine's native terminal host for a pending terminal row, as
//! `prepare_spawn` and `commit_spawn` do in `src/gobby/terminals/native_runtime.py`.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use anyhow::{Context as _, ensure};
use gobby_core::postgres_pool::{Pool, Transaction};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{oneshot, watch};
use tokio::time::{Instant, timeout, timeout_at};
use uuid::Uuid;

use crate::{
    composer_ledger::ComposerLedger,
    control::{ControlClient, ControlError, SpawnPrepared, SpawnRequest},
    host::HostFailure,
    reconcile::same_attempt,
    repository::{self, Backend, State, Terminal},
    settler::Ready,
};

/// How long one host reply may take.
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the commit may hold the write fence. A successor waits five seconds for it.
const COMMIT_WINDOW: Duration = Duration::from_secs(4);
/// The part of the commit window kept for the row after the host has answered.
const PROMOTION_MARGIN: Duration = Duration::from_secs(1);
/// The host ends a prepared child that is not committed within this time.
const PREPARED_FOR_MS: u64 = 30_000;
const KILL_GRACE_MS: u64 = 1_000;

/// Opens authenticated control connections to the terminal host. It never starts a host.
pub trait Dial: Send + Sync + 'static {
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    fn open(&self)
    -> impl Future<Output = Result<ControlClient<Self::Stream>, HostFailure>> + Send;
}

#[cfg(unix)]
impl Dial for crate::host::HostOptions {
    type Stream = tokio::net::UnixStream;

    async fn open(&self) -> Result<ControlClient<Self::Stream>, HostFailure> {
        Ok(crate::host::open_control(self).await?.0)
    }
}

/// What the child of a pending terminal row runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalSpawn {
    pub terminal_id: Uuid,
    pub argv: Vec<String>,
    pub cwd: String,
    pub env: BTreeMap<String, String>,
    pub clear_env: bool,
    pub cols: u16,
    pub rows: u16,
    /// The pane whose colours the child starts on, if it is on the same host.
    pub theme_from: Option<ThemeSource>,
}

/// A native pane, named within its host epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThemeSource {
    pub host_epoch: String,
    pub host_terminal_id: String,
}

impl ThemeSource {
    /// The pane of the spawning session's terminal, if it has one.
    pub fn of(spawner: &Terminal) -> Option<Self> {
        let Backend::Native = spawner.backend;
        let host_epoch = spawner.host_epoch.clone()?;
        let pane = spawner
            .locator
            .as_ref()?
            .get("host_terminal_id")?
            .as_str()?;
        (!host_epoch.is_empty() && !pane.is_empty()).then(|| Self {
            host_epoch,
            host_terminal_id: pane.to_owned(),
        })
    }
}

/// How a launch ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpawnOutcome {
    /// The child runs and its row is live.
    Live {
        host_terminal_id: String,
        host_epoch: String,
        /// The leader of the child's process group.
        pid: i64,
    },
    /// No child runs for this launch.
    Refused(String),
    /// The child may run. Its row stays pending until the settler has asked the host.
    InDoubt(String),
}

/// The launches this process is running right now. The settler leaves their rows alone.
#[derive(Debug, Clone, Default)]
pub struct Launching(Arc<Mutex<BTreeSet<Uuid>>>);

/// Holds one launch's row until it is dropped.
#[derive(Debug)]
pub struct LaunchHold {
    launching: Launching,
    terminal_id: Uuid,
}

impl Launching {
    /// Holds the row of a launch that starts now; `None` while another launch holds it.
    pub fn hold(&self, terminal_id: Uuid) -> Option<LaunchHold> {
        self.held().insert(terminal_id).then(|| LaunchHold {
            launching: self.clone(),
            terminal_id,
        })
    }

    pub fn holds(&self, terminal_id: Uuid) -> bool {
        self.held().contains(&terminal_id)
    }

    fn held(&self) -> MutexGuard<'_, BTreeSet<Uuid>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for LaunchHold {
    fn drop(&mut self) {
        self.launching.held().remove(&self.terminal_id);
    }
}

/// Launches processes on the native host while the settler is ready.
pub struct LocalSpawner<D> {
    pool: Arc<Pool>,
    dial: Arc<D>,
    ready: watch::Receiver<Option<Ready>>,
    launching: Launching,
    composer: Option<Arc<tokio::sync::Mutex<ComposerLedger>>>,
}

impl<D: Dial> LocalSpawner<D> {
    pub fn new(pool: Arc<Pool>, dial: Arc<D>, ready: watch::Receiver<Option<Ready>>) -> Self {
        Self {
            pool,
            dial,
            ready,
            launching: Launching::default(),
            composer: None,
        }
    }

    /// Shares the running launches with the settler, which leaves their rows alone.
    pub fn with_launching(mut self, launching: Launching) -> Self {
        self.launching = launching;
        self
    }

    /// Records every committed launch in the daemon's composer ledger.
    pub fn with_composer(mut self, ledger: Arc<tokio::sync::Mutex<ComposerLedger>>) -> Self {
        self.composer = Some(ledger);
        self
    }

    pub fn launching(&self) -> Launching {
        self.launching.clone()
    }

    /// Runs one launch to its end, also when the returned future is dropped. A launch whose
    /// caller is gone before the commit ends its child.
    pub async fn launch(&self, spawn: LocalSpawn) -> SpawnOutcome {
        let Some(hold) = self.launching.hold(spawn.terminal_id) else {
            return SpawnOutcome::Refused("this terminal is already being launched".into());
        };
        let Some(ready) = self.ready.borrow().clone() else {
            return SpawnOutcome::Refused("the terminal host is not ready".into());
        };
        let Some(fence) = self.pool.capture_fence_for(&ready.fence) else {
            return SpawnOutcome::Refused("this daemon no longer owns the terminal host".into());
        };
        let (caller, _waiting) = oneshot::channel();
        let launch = Launch {
            pool: Arc::clone(&self.pool),
            dial: Arc::clone(&self.dial),
            ready,
            current: self.ready.clone(),
            composer: self.composer.clone(),
            caller,
            spawn,
        };
        tokio::spawn(fence.scope(async move {
            let _hold = hold;
            launch.run().await
        }))
        .await
        .unwrap_or_else(|error| SpawnOutcome::InDoubt(format!("the launch broke off: {error}")))
    }
}

/// Why no connection to the expected host exists.
#[derive(Debug, thiserror::Error)]
enum Unconnected {
    #[error("the terminal host was replaced")]
    OtherHost,
    #[error("the terminal host is unavailable: {0}")]
    Unreachable(String),
}

/// Why a prepare gave no child to commit.
enum Unprepared {
    /// The host started nothing.
    Refused(ControlError),
    /// The host may hold a prepared child of this reservation.
    Unknown {
        reservation: String,
        error: ControlError,
    },
}

struct Launch<D> {
    pool: Arc<Pool>,
    dial: Arc<D>,
    ready: Ready,
    /// The host as the settler sees it now; `ready` is the one this launch started on.
    current: watch::Receiver<Option<Ready>>,
    composer: Option<Arc<tokio::sync::Mutex<ComposerLedger>>>,
    /// Closed once the caller is gone.
    caller: oneshot::Sender<()>,
    spawn: LocalSpawn,
}

impl<D: Dial> Launch<D> {
    async fn run(&self) -> SpawnOutcome {
        let (row, spawn_key) = match self.launchable().await {
            Ok(launchable) => launchable,
            Err(error) => return SpawnOutcome::Refused(reason(&error)),
        };
        let mut client = match self.connect().await {
            Ok(client) => client,
            Err(error) => return self.refuse(&row, error.to_string()).await,
        };
        let prepared = match self.prepare(&mut client, &spawn_key).await {
            Ok(prepared) => prepared,
            Err(Unprepared::Refused(error)) => {
                return self.refuse(&row, reason(&error.into())).await;
            }
            Err(Unprepared::Unknown { reservation, error }) => {
                return self
                    .abandon(&row, &spawn_key, &reservation, None, &error.into())
                    .await;
            }
        };
        let reservation = prepared.reservation_id.as_deref().unwrap_or_default();
        let slot = prepared.host_terminal_id.as_str();
        // Recorded before the commit, so the settler can match an exit that follows it at once.
        if let Err(error) = self.record(&row, &prepared).await {
            return self
                .abandon(&row, &spawn_key, reservation, Some(slot), &error)
                .await;
        }
        let mut maybe_sent = false;
        match self
            .commit(&mut client, &row, &prepared, &mut maybe_sent)
            .await
        {
            Ok(()) => SpawnOutcome::Live {
                host_terminal_id: prepared.host_terminal_id,
                host_epoch: self.ready.host_epoch.clone(),
                pid: prepared.pgid,
            },
            Err(error) if maybe_sent => SpawnOutcome::InDoubt(reason(&error)),
            Err(error) => {
                self.abandon(&row, &spawn_key, reservation, Some(slot), &error)
                    .await
            }
        }
    }

    /// The row and its spawn key, if this launch may start its child.
    async fn launchable(&self) -> anyhow::Result<(Terminal, String)> {
        let id = self.spawn.terminal_id;
        let row = self
            .pool
            .fenced_transaction_bounded(window(), None, async |tx| repository::get(tx, id).await)
            .await?
            .context("the terminal row is gone")?;
        ensure!(
            row.machine_id == self.ready.machine_id,
            "the terminal belongs to another machine"
        );
        ensure!(
            row.state == State::Pending,
            "the terminal is no longer pending"
        );
        ensure!(
            row.process
                .as_ref()
                .is_none_or(|process| process.get("host_terminal_id").is_none()),
            "an earlier launch of this terminal may still run"
        );
        let spawn_key = row
            .spawn_key
            .clone()
            .context("the terminal has no spawn key")?;
        Ok((row, spawn_key))
    }

    /// A new connection to the host this launch started on.
    async fn connect(&self) -> Result<ControlClient<D::Stream>, Unconnected> {
        let client = timeout(REPLY_TIMEOUT, self.dial.open())
            .await
            .map_err(|_| Unconnected::Unreachable("no answer".into()))?
            .map_err(|error| Unconnected::Unreachable(error.to_string()))?;
        if client.host_epoch() == Some(self.ready.host_epoch.as_str()) {
            Ok(client)
        } else {
            Err(Unconnected::OtherHost)
        }
    }

    /// Asks the host for a child that waits for its commit.
    async fn prepare(
        &self,
        client: &mut ControlClient<D::Stream>,
        spawn_key: &str,
    ) -> Result<SpawnPrepared, Unprepared> {
        let terminal_id = self.spawn.terminal_id.to_string();
        let reserve_key = Uuid::new_v4().to_string();
        let reserved = reply(client.reserve_observer(&terminal_id, &reserve_key))
            .await
            .map_err(Unprepared::Refused)?;
        let reservation = reserved
            .get("reservation_id")
            .and_then(Value::as_str)
            .ok_or_else(|| Unprepared::Refused(ControlError::Malformed("reservation_id".into())))?
            .to_owned();

        let mut env = self.spawn.env.clone();
        // Last, so nothing the launch carries can name another terminal.
        env.insert("GOBBY_TERMINAL_ID".into(), terminal_id.clone());
        let request = SpawnRequest {
            terminal_id,
            spawn_key: spawn_key.to_owned(),
            argv: self.spawn.argv.clone(),
            cwd: self.spawn.cwd.clone(),
            env,
            clear_env: self.spawn.clear_env,
            cols: self.spawn.cols,
            rows: self.spawn.rows,
            commit_deadline_ms: PREPARED_FOR_MS,
            reservation_id: Some(reservation.clone()),
            reserve_key: Some(reserve_key),
        };
        // A pane id names a pane only within its host epoch.
        let theme_from = self
            .spawn
            .theme_from
            .as_ref()
            .filter(|source| source.host_epoch == self.ready.host_epoch)
            .map(|source| source.host_terminal_id.as_str());
        let error = match reply(client.spawn_themed(&request, theme_from)).await {
            Ok(prepared)
                if prepared.terminal_id == request.terminal_id
                    && prepared.spawn_key == request.spawn_key =>
            {
                return Ok(SpawnPrepared {
                    reservation_id: Some(reservation),
                    ..prepared
                });
            }
            Ok(_) => ControlError::Malformed("the host prepared another terminal".into()),
            Err(error) => error,
        };
        Err(match error {
            ControlError::Host { .. }
            | ControlError::NotSent(_)
            | ControlError::RequestTooLarge
            | ControlError::NotAuthenticated
            | ControlError::UnsupportedCleanSpawnEnvironment => Unprepared::Refused(error),
            error => Unprepared::Unknown { reservation, error },
        })
    }

    async fn record(&self, row: &Terminal, prepared: &SpawnPrepared) -> anyhow::Result<()> {
        let process = json!({
            "host_terminal_id": prepared.host_terminal_id,
            "pgid": prepared.pgid,
            "start_time": prepared.start_time as i64,
        });
        let recorded = self
            .pool
            .fenced_transaction_bounded(window(), None, async |tx| {
                repository::record_process_in(tx, row, &process).await
            })
            .await?;
        ensure!(recorded, "the terminal changed during its launch");
        Ok(())
    }

    /// Commits the child and makes its row live under one hold of the write fence, so a
    /// successor cannot start in between. `maybe_sent` tells whether the host may have
    /// received the commit without refusing it.
    async fn commit(
        &self,
        client: &mut ControlClient<D::Stream>,
        row: &Terminal,
        prepared: &SpawnPrepared,
        maybe_sent: &mut bool,
    ) -> anyhow::Result<()> {
        let deadline = window();
        let slot = prepared.host_terminal_id.as_str();
        let epoch = self.ready.host_epoch.as_str();
        self.pool
            .fenced_transaction_bounded(deadline, None, async |tx| {
                let current = repository::get_for_update(tx, row.id).await?;
                ensure!(
                    current.is_some_and(|current| same_attempt(row, &current)),
                    "the terminal changed during its launch"
                );
                self.send_commit(
                    tx,
                    client,
                    prepared,
                    deadline - PROMOTION_MARGIN,
                    maybe_sent,
                )
                .await?;
                self.record_composer(deadline - PROMOTION_MARGIN).await;
                let key = format!("native:{epoch}:{slot}");
                let live = repository::promote_live_in(tx, row.id, slot, &key, epoch).await?;
                ensure!(live, "the committed terminal could not go live");
                Ok(())
            })
            .await
    }

    /// Starts the committed child on an empty composer, before anyone can type into it. A pane
    /// that is not recorded stays untracked, so nothing is delivered into it.
    async fn record_composer(&self, by: Instant) {
        let Some(composer) = &self.composer else {
            return;
        };
        let terminal_id = self.spawn.terminal_id;
        let Ok(mut ledger) = timeout_at(by, composer.lock()).await else {
            tracing::warn!(%terminal_id, "the composer ledger was busy; the new pane stays untracked");
            return;
        };
        // Recording an older host would clear every pane of the current one.
        let epoch = self.ready.host_epoch.as_str();
        let current = self.current.borrow();
        if current
            .as_ref()
            .is_some_and(|host| host.host_epoch == epoch)
        {
            ledger.record_spawn(&terminal_id.to_string(), epoch);
        }
    }

    /// Sends the commit, and once more to the same child if no byte of it was sent.
    async fn send_commit(
        &self,
        tx: &Transaction<'_>,
        client: &mut ControlClient<D::Stream>,
        prepared: &SpawnPrepared,
        answer_by: Instant,
        maybe_sent: &mut bool,
    ) -> anyhow::Result<()> {
        let mut resent = false;
        loop {
            ensure!(!self.caller.is_closed(), "the caller of the launch is gone");
            tx.check_external_authority(&self.pool).await?;
            *maybe_sent = true;
            let sent = timeout_at(
                answer_by,
                client.spawn_commit(&prepared.terminal_id, &prepared.spawn_key, None),
            )
            .await
            .unwrap_or(Err(ControlError::AckTimeout));
            match sent {
                Ok(()) => return Ok(()),
                Err(ControlError::NotSent(_)) if !resent => {
                    *maybe_sent = false;
                    resent = true;
                }
                Err(error) => {
                    *maybe_sent =
                        !matches!(error, ControlError::NotSent(_) | ControlError::Host { .. });
                    return Err(error.into());
                }
            }
            *client = timeout_at(answer_by, self.connect())
                .await
                .context("the terminal host did not answer in time")??;
            let inventory = timeout_at(answer_by, client.list())
                .await
                .context("the terminal host did not answer in time")??;
            let child = child(
                &inventory.terminals,
                &prepared.terminal_id,
                &prepared.spawn_key,
            )
            .context("the prepared child is gone")?;
            ensure!(
                is_prepared(
                    child,
                    prepared.reservation_id.as_deref().unwrap_or_default(),
                    Some(&prepared.host_terminal_id)
                ),
                "the terminal host holds another child"
            );
        }
    }

    /// Ends a child that was not committed, then its row.
    async fn abandon(
        &self,
        row: &Terminal,
        spawn_key: &str,
        reservation: &str,
        slot: Option<&str>,
        cause: &anyhow::Error,
    ) -> SpawnOutcome {
        match self.end_child(row.id, spawn_key, reservation, slot).await {
            Ok(()) => self.refuse(row, reason(cause)).await,
            Err(error) => SpawnOutcome::InDoubt(format!(
                "{}; the prepared child may remain: {error}",
                reason(cause)
            )),
        }
    }

    /// Returns once no prepared child of this launch is left. `slot` is its host terminal, if
    /// the host named it.
    async fn end_child(
        &self,
        terminal: Uuid,
        spawn_key: &str,
        reservation: &str,
        slot: Option<&str>,
    ) -> anyhow::Result<()> {
        let mut client = match self.connect().await {
            Ok(client) => client,
            // A prepared child does not outlive its host.
            Err(Unconnected::OtherHost) => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let inventory = reply(client.list()).await?;
        let Some(child) = child(&inventory.terminals, &terminal.to_string(), spawn_key) else {
            ensure!(slot.is_some(), "the host may still be preparing it");
            return Ok(());
        };
        ensure!(
            is_prepared(child, reservation, slot),
            "the terminal host holds another child"
        );
        let id = child["host_terminal_id"]
            .as_str()
            .context("the host names no terminal")?;
        reply(client.kill_reporting(id, KILL_GRACE_MS)).await?;
        Ok(())
    }

    /// Ends the row of a launch without a child. A row that stays pending is the settler's.
    async fn refuse(&self, row: &Terminal, reason: String) -> SpawnOutcome {
        let ended = self
            .pool
            .fenced_transaction_bounded(window(), None, async |tx| {
                let current = repository::get_for_update(tx, row.id).await?;
                if current.is_some_and(|current| same_attempt(row, &current)) {
                    repository::fail_pending_in(tx, row.id).await?;
                }
                anyhow::Ok(())
            })
            .await;
        if let Err(error) = ended {
            tracing::warn!(terminal_id = %row.id, "a refused launch keeps its pending row for now: {error:#}");
        }
        SpawnOutcome::Refused(reason)
    }
}

fn window() -> Instant {
    Instant::now() + COMMIT_WINDOW
}

/// `request` bounded by [`REPLY_TIMEOUT`]; the host may have acted on one that timed out.
async fn reply<T>(
    request: impl Future<Output = Result<T, ControlError>>,
) -> Result<T, ControlError> {
    timeout(REPLY_TIMEOUT, request)
        .await
        .unwrap_or(Err(ControlError::AckTimeout))
}

/// The host's own error code, as the worker reports it, else the error's text.
fn reason(error: &anyhow::Error) -> String {
    match error.downcast_ref::<ControlError>() {
        Some(ControlError::Host { error, .. }) => error.clone(),
        _ => error.to_string(),
    }
}

fn child<'a>(listed: &'a [Value], terminal_id: &str, spawn_key: &str) -> Option<&'a Value> {
    listed
        .iter()
        .find(|child| child["terminal_id"] == terminal_id && child["spawn_key"] == spawn_key)
}

/// Whether `child` is the one this launch prepared and never committed.
fn is_prepared(child: &Value, reservation: &str, slot: Option<&str>) -> bool {
    child["reservation_id"] == reservation
        && child["commit_state"] == "prepared"
        && slot.is_none_or(|slot| child["host_terminal_id"] == slot)
}
