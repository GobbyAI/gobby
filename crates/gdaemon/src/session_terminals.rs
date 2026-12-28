//! The Sessions family's terminal ports over the terminal rows: expiry's tracked lookup
//! and a CLI session's terminal binding.
//!
//! Dormant: the Sessions family keeps its unbound ports until activation.
//!
//! Tracked termination shares bind's exclusion boundary, the terminals row lock. Before
//! taking it, expiry refuses another machine's row and opens one control connection to
//! the host. Under it expiry rechecks the row's machine and holder, reads the host's
//! identity of the slot on that connection, then commits an `orphaned` fence that every
//! bind refuses. Only after that
//! commit is the kill sent, on the same connection. A kill the host proves, by its
//! `killed` field and a fresh, well-formed inventory in which no entry claims the slot
//! or the terminal, settles the fenced row
//! `exited`; any other outcome leaves the fence for the host health reconciliation.
//! Each state expiry commits is announced to subscribed clients as a `terminal_event`.
//! A pane label a rebind clears is announced as the workspace event `pane.renamed`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::family::FramePublisher;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::postgres_pool::{FenceCapture, Pool, Transaction};
use gobby_core::route_family::BoxFut;
use gobby_sessions::model::TERMINAL_OWNER_STATUSES;
use gobby_sessions::ports::{TerminalBinding, recorded_cli_runs, terminate_untracked};
use gobby_sessions::terminal_kill::ExpiryTerminal;
use gobby_terminals::WorkspaceRead;
use gobby_terminals::control::{ControlClient, ControlError, Inventory};
use gobby_terminals::host::{HostOptions, open_control};
use gobby_terminals::repository::session_binding::{self, BindOutcome};
use gobby_terminals::repository::{self, RepositoryError, State, Terminal};
use gobby_terminals::ws::TerminalHandle;
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::timeout;
use uuid::Uuid;

const UNAVAILABLE: &str = "Terminal runtime not available";
/// Python's default kill grace before SIGKILL.
const KILL_GRACE_MS: u64 = 1000;
/// The longest expiry waits for one host reply other than the kill.
const HOST_REPLY_DEADLINE: Duration = Duration::from_secs(5);
/// The kill's grace, the host's SIGKILL and its bounded reap, with margin.
const KILL_DEADLINE: Duration = Duration::from_secs(10);

/// The gterm host as expiry reaches it: each tracked kill opens one authenticated
/// control connection, so the identity read and the kill reach the same host epoch.
pub trait ExpiryHost: Send + Sync {
    /// The machine this host runs on: expiry refuses another machine's row unopened.
    fn machine(&self) -> Uuid;
    fn open(&self) -> BoxFut<'_, Result<Box<dyn ExpiryControl>, ControlError>>;
}

/// One authenticated control connection to the gterm host.
pub trait ExpiryControl: Send {
    fn list(&mut self) -> BoxFut<'_, Result<Inventory, ControlError>>;
    fn kill_reporting<'a>(
        &'a mut self,
        host_terminal_id: &'a str,
        grace_ms: u64,
    ) -> BoxFut<'a, Result<bool, ControlError>>;
}

impl<S> ExpiryControl for ControlClient<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    fn list(&mut self) -> BoxFut<'_, Result<Inventory, ControlError>> {
        Box::pin(ControlClient::list(self))
    }

    fn kill_reporting<'a>(
        &'a mut self,
        host_terminal_id: &'a str,
        grace_ms: u64,
    ) -> BoxFut<'a, Result<bool, ControlError>> {
        Box::pin(ControlClient::kill_reporting(
            self,
            host_terminal_id,
            grace_ms,
        ))
    }
}

/// The production host: the gterm host `home`'s stored configuration names, dialed and
/// authenticated for each tracked kill and never spawned.
struct HostExpiry {
    pool: Arc<Pool>,
    home: PathBuf,
    machine: Uuid,
}

impl ExpiryHost for HostExpiry {
    fn machine(&self) -> Uuid {
        self.machine
    }

    fn open(&self) -> BoxFut<'_, Result<Box<dyn ExpiryControl>, ControlError>> {
        // A refusal names its kind only, never a configured value or path.
        let refused = |kind: &'static str| ControlError::Io(std::io::Error::other(kind));
        Box::pin(async move {
            let Ok(Some(options)) =
                HostOptions::from_pool(&self.pool, &self.home, self.machine.to_string()).await
            else {
                return Err(refused("terminal host is not configured"));
            };
            let (client, _host) = open_control(&options)
                .await
                .map_err(|_| refused("terminal host connection failed"))?;
            Ok(Box::new(client) as Box<dyn ExpiryControl>)
        })
    }
}

/// The process a live row records, as the host must still list it.
#[derive(PartialEq)]
pub(crate) struct SlotIdentity {
    pub(crate) epoch: String,
    pub(crate) slot: String,
    pub(crate) terminal: String,
    pub(crate) pgid: i64,
    pub(crate) born: Birth,
}

/// The durable birth at the precision the row stores it: Python's integer rows match the
/// host's whole second, and a fractional durable value matches exactly.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Birth {
    Second(i64),
    Exact(f64),
}

impl Birth {
    pub(crate) fn durable(value: &Value) -> Option<Self> {
        if let Some(second) = value.as_i64() {
            return Some(Self::Second(second));
        }
        value
            .as_f64()
            .filter(|born| born.is_finite())
            .map(Self::Exact)
    }

    pub(crate) fn matches(self, host: &Value) -> bool {
        match self {
            Self::Second(second) => birth_second(host) == Some(second),
            Self::Exact(born) => host.as_f64() == Some(born),
        }
    }
}

impl SlotIdentity {
    /// The identity of a live row `session_id` holds and no agent run owns, or None when
    /// the row is not that or records no complete identity.
    fn of(row: &Terminal, session_id: Uuid) -> Option<Self> {
        if row.state != State::Live
            || row.session_id != Some(session_id)
            || row.agent_run_id.is_some()
        {
            return None;
        }
        Self::recorded(row)
    }

    fn recorded(row: &Terminal) -> Option<Self> {
        let process = row.process.as_ref()?;
        Some(Self {
            epoch: row.host_epoch.clone()?,
            slot: row
                .locator
                .as_ref()?
                .get("host_terminal_id")?
                .as_str()?
                .to_owned(),
            terminal: row.id.to_string(),
            pgid: process.get("pgid")?.as_i64()?,
            born: Birth::durable(process.get("start_time")?)?,
        })
    }

    /// The entries naming this slot or this terminal, in this epoch. None when the epoch
    /// differs or any entry lacks a nonempty slot or terminal id, so nothing is read from an
    /// inventory whose entries cannot all be told apart.
    fn claimants<'a>(&self, inventory: &'a Inventory) -> Option<Vec<&'a Value>> {
        if inventory.epoch != self.epoch {
            return None;
        }
        let mut claimants = Vec::new();
        for entry in &inventory.terminals {
            let slot = identifier(entry, "host_terminal_id")?;
            let terminal = identifier(entry, "terminal_id")?;
            if slot == self.slot || terminal == self.terminal {
                claimants.push(entry);
            }
        }
        Some(claimants)
    }

    /// Exactly one entry claims this slot or terminal, and it is this slot, terminal and
    /// process, committed.
    pub(crate) fn listed_by(&self, inventory: &Inventory) -> bool {
        let Some(claimants) = self.claimants(inventory) else {
            return false;
        };
        let [entry] = claimants.as_slice() else {
            return false;
        };
        entry.get("host_terminal_id").and_then(Value::as_str) == Some(self.slot.as_str())
            && entry.get("terminal_id").and_then(Value::as_str) == Some(self.terminal.as_str())
            && entry.get("pgid").and_then(Value::as_i64) == Some(self.pgid)
            && entry
                .get("start_time")
                .is_some_and(|born| self.born.matches(born))
            && entry.get("commit_state").and_then(Value::as_str) == Some("committed")
    }

    /// A well-formed inventory in this epoch in which no entry claims this slot or terminal.
    pub(crate) fn proven_absent(&self, inventory: &Inventory) -> bool {
        self.claimants(inventory)
            .is_some_and(|claimants| claimants.is_empty())
    }
}

/// An inventory entry's nonempty string id under `key`.
fn identifier<'a>(entry: &'a Value, key: &str) -> Option<&'a str> {
    entry
        .get(key)?
        .as_str()
        .filter(|identifier| !identifier.is_empty())
}

/// A process birth in whole seconds: Python stores the integer, the host an f64.
fn birth_second(value: &Value) -> Option<i64> {
    if let Some(second) = value.as_i64() {
        return Some(second);
    }
    let born = value.as_f64()?.floor();
    // In range, the floored f64 converts exactly.
    (born.is_finite() && born.abs() < 9.0e15).then_some(born as i64)
}

/// Fence, kill and settle one tracked terminal; see the module documentation.
async fn terminate_fenced(
    owner: &SessionTerminals,
    host: &dyn ExpiryHost,
    session_id: Uuid,
    terminal_id: Uuid,
    chat: Option<(&FenceCapture, Uuid)>,
) -> Result<bool, DomainError> {
    let pool = &owner.pool;
    // Another machine's row, or a slot the session does not hold, is refused unopened.
    let seen = pool
        .transaction(None, async |tx| -> Result<_, RepositoryError> {
            repository::get(tx, terminal_id).await
        })
        .await
        .map_err(DomainError::internal)?;
    let Some(identity) = seen
        .filter(|row| row.machine_id == host.machine())
        .and_then(|row| SlotIdentity::of(&row, session_id))
    else {
        return Ok(false);
    };
    // The host opens before the row lock, so its handshake never holds a bind waiting.
    let Ok(Ok(mut control)) = timeout(HOST_REPLY_DEADLINE, host.open()).await else {
        return Ok(false);
    };
    let fenced = pool
        .transaction(None, async |tx| -> Result<_, RepositoryError> {
            let Some(row) = repository::get_for_update(tx, terminal_id).await? else {
                return Ok(None);
            };
            if row.machine_id != host.machine()
                || SlotIdentity::of(&row, session_id).as_ref() != Some(&identity)
                || chat.is_some_and(|(fence, project)| {
                    row.project_id != project || !fence.is_current_for(pool)
                })
            {
                return Ok(None);
            }
            let Ok(Ok(inventory)) = timeout(HOST_REPLY_DEADLINE, control.list()).await else {
                return Ok(None);
            };
            if !identity.listed_by(&inventory)
                || !session_binding::fence_expiry(tx, &row, session_id).await?
            {
                return Ok(None);
            }
            Ok(Some(row))
        })
        .await
        .map_err(DomainError::internal)?;
    // No kill byte is sent unless the fence committed.
    let Some(row) = fenced else {
        return Ok(false);
    };
    if chat.is_some_and(|(fence, _)| !fence.is_current_for(pool)) {
        return Ok(false);
    }
    owner.announce(terminal_id, State::Orphaned);
    let killed = timeout(
        KILL_DEADLINE,
        control.kill_reporting(&identity.slot, KILL_GRACE_MS),
    )
    .await;
    if !matches!(killed, Ok(Ok(true))) {
        return Ok(false);
    }
    let Ok(Ok(after)) = timeout(HOST_REPLY_DEADLINE, control.list()).await else {
        return Ok(false);
    };
    if !identity.proven_absent(&after) {
        return Ok(false);
    }
    // The kill is proven whatever this settle finds: Python's exit settlement may have
    // settled the row first, and a failed settle leaves the fence to the reconciliation.
    let settled: Result<bool, RepositoryError> = pool
        .transaction(None, async |tx| {
            session_binding::settle_fenced_expiry(tx, &row).await
        })
        .await;
    if matches!(settled, Ok(true)) {
        owner.announce(terminal_id, State::Exited);
    }
    Ok(true)
}

fn settled_chat_owner(row: &Terminal, session: Uuid, project: Uuid, machine: Uuid) -> bool {
    row.backend == repository::Backend::Native
        && row.state == State::Exited
        && row.session_id == Some(session)
        && row.project_id == project
        && row.machine_id == machine
        && row.agent_run_id.is_none()
}

/// Recheck the exact settled terminal under the conversion transaction's source lock.
pub(crate) async fn verify_chat_release(
    tx: &Transaction<'_>,
    proof: &Terminal,
    session: Uuid,
    project: Uuid,
    machine: Uuid,
) -> Result<bool, RepositoryError> {
    let Some(row) = repository::get_for_update(tx, proof.id).await? else {
        return Ok(false);
    };
    let identity = SlotIdentity::recorded(proof);
    Ok(settled_chat_owner(&row, session, project, machine)
        && row.attempt_generation == proof.attempt_generation
        && identity.is_some()
        && SlotIdentity::recorded(&row) == identity)
}

/// The terminal ports Sessions needs, over the daemon's pool.
pub struct SessionTerminals {
    pool: Arc<Pool>,
    host: Option<Arc<dyn ExpiryHost>>,
    events: Option<(Arc<TerminalHandle>, Arc<dyn FramePublisher>)>,
    workspaces: Option<Arc<WorkspaceRead>>,
}

impl SessionTerminals {
    /// No host: tracked termination is unavailable.
    pub fn new(pool: Arc<Pool>) -> Self {
        Self {
            pool,
            host: None,
            events: None,
            workspaces: None,
        }
    }

    /// Tracked termination through `host`.
    pub fn with_host(pool: Arc<Pool>, host: Arc<dyn ExpiryHost>) -> Self {
        Self {
            host: Some(host),
            ..Self::new(pool)
        }
    }

    /// Release the tracked terminal before continuing its session as a chat.
    pub(crate) async fn release_for_chat(
        &self,
        session_id: Uuid,
        project_id: Uuid,
    ) -> Result<Option<Terminal>, DomainError> {
        let Some(host) = &self.host else {
            return Ok(None);
        };
        let fence = self.pool.capture_fence();
        if !fence.is_current_for(&self.pool) {
            return Ok(None);
        }
        let machine = host.machine();
        let tracked = self.find_tracked(session_id).await?;
        if let Some(terminal_id) = tracked
            && !terminate_fenced(
                self,
                host.as_ref(),
                session_id,
                terminal_id,
                Some((&fence, project_id)),
            )
            .await?
        {
            return Ok(None);
        }
        let row =
            self.pool
                .transaction(None, async |tx| -> Result<_, RepositoryError> {
                    let id = match tracked {
                        Some(id) => id,
                        None => {
                            let Some(settled) = tx.query_opt(
                        "SELECT id FROM terminals WHERE session_id = $1 AND project_id = $2
                         AND machine_id = $3 AND state = 'exited' AND backend = 'native'
                         AND agent_run_id IS NULL ORDER BY updated_at DESC, id DESC LIMIT 1",
                        &[&session_id, &project_id, &machine],
                    ).await? else {
                        return Ok(None);
                    };
                            settled
                                .try_get(0)
                                .map_err(gobby_core::postgres_pool::TransactionError::from)?
                        }
                    };
                    repository::get(tx, id).await
                })
                .await
                .map_err(DomainError::internal)?;
        let Some(row) = row.filter(|row| settled_chat_owner(row, session_id, project_id, machine))
        else {
            return Ok(None);
        };
        let Some(identity) = SlotIdentity::recorded(&row) else {
            return Ok(None);
        };
        let Ok(Ok(mut control)) = timeout(HOST_REPLY_DEADLINE, host.open()).await else {
            return Ok(None);
        };
        let Ok(Ok(inventory)) = timeout(HOST_REPLY_DEADLINE, control.list()).await else {
            return Ok(None);
        };
        Ok((fence.is_current_for(&self.pool) && identity.proven_absent(&inventory)).then_some(row))
    }

    /// Tracked termination through the gterm host `home` configures, on the machine its
    /// `machine_id` names. A missing or non-UUID machine id binds no host.
    pub fn for_home(pool: Arc<Pool>, home: &Path) -> Self {
        let machine = read_machine_id_from_home(home)
            .ok()
            .and_then(|machine| Uuid::parse_str(&machine).ok());
        let Some(machine) = machine else {
            return Self::new(pool);
        };
        let host = HostExpiry {
            pool: Arc::clone(&pool),
            home: home.to_owned(),
            machine,
        };
        Self::with_host(pool, Arc::new(host))
    }

    /// Announce expiry's committed terminal states through `publisher`, numbered by the
    /// lease `handle` holds when each one commits.
    pub fn announcing(
        mut self,
        handle: Arc<TerminalHandle>,
        publisher: Arc<dyn FramePublisher>,
    ) -> Self {
        self.events = Some((handle, publisher));
        self
    }

    /// Announce the pane labels a rebind clears through `workspaces`.
    pub fn announcing_labels(mut self, workspaces: Arc<WorkspaceRead>) -> Self {
        self.workspaces = Some(workspaces);
        self
    }

    /// Broadcast the current row of `pane`, whose label a committed rebind cleared. It runs
    /// detached, as Python's does: registration awaits the bind, and a workspace sweep can
    /// hold the fence this waits for.
    pub(crate) fn announce_label(&self, pane: Uuid) {
        if let Some(workspaces) = self.workspaces.clone() {
            tokio::spawn(async move { workspaces.publish_pane_label(pane).await });
        }
    }

    /// Broadcast the `terminal_event` of a terminal whose row committed `state`. Without a
    /// current lease nothing is sent.
    pub(crate) fn announce(&self, terminal_id: Uuid, state: State) {
        if let Some((handle, publisher)) = &self.events
            && let Some(lease) = handle.current()
        {
            lease.publish_event(publisher.as_ref(), state.as_str(), terminal_id, None);
        }
    }
}

impl ExpiryTerminal for SessionTerminals {
    fn find_tracked(&self, session_id: Uuid) -> BoxFut<'_, Result<Option<Uuid>, DomainError>> {
        Box::pin(async move {
            self.pool
                .transaction(None, async |tx| -> Result<_, RepositoryError> {
                    match session_binding::live_for_session(tx, session_id).await? {
                        Some(live) => Ok(Some(live)),
                        // A fenced row stays tracked, so a retried expiry refuses it and
                        // never falls back to signalling the recorded process.
                        None => session_binding::orphaned_for_session(tx, session_id).await,
                    }
                })
                .await
                .map_err(DomainError::internal)
        })
    }

    /// Kills only a live terminal `session_id` still holds, through the fence and proof
    /// the module documentation describes. No host means the runtime is unavailable.
    fn terminate_tracked(
        &self,
        session_id: Uuid,
        terminal_id: Uuid,
    ) -> BoxFut<'_, Result<bool, DomainError>> {
        let host = self.host.clone();
        Box::pin(async move {
            let Some(host) = host else {
                return Err(DomainError::new(DomainErrorClass::Unavailable, UNAVAILABLE));
            };
            terminate_fenced(self, host.as_ref(), session_id, terminal_id, None).await
        })
    }

    fn verify_and_terminate_untracked<'a>(
        &'a self,
        context: &'a Map<String, Value>,
    ) -> BoxFut<'a, bool> {
        let killed = terminate_untracked(context);
        Box::pin(async move { killed })
    }

    /// Python's activity trackers live in its own process; the daemon keeps none.
    fn clear_trackers(&self, _session_id: Uuid) {}
}

impl TerminalBinding for SessionTerminals {
    /// A pane whose holder still owns a terminal and whose recorded CLI still runs is never
    /// taken, so a nested CLI cannot take its parent's pane. The holder is read before the
    /// binding's transaction, as Python does; the binding's guard refuses a row whose
    /// holder changed since. A storage failure leaves the terminal as it was.
    fn bind_session<'a>(
        &'a self,
        terminal_id: &'a str,
        session_id: Uuid,
        project_id: Uuid,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let Ok(terminal) = terminal_id.parse::<Uuid>() else {
                return;
            };
            let Ok(holder) = self
                .pool
                .transaction(None, async |tx| -> Result<_, RepositoryError> {
                    session_binding::bound_holder(tx, terminal, session_id).await
                })
                .await
            else {
                return;
            };
            if holder.as_ref().is_some_and(|holder| {
                holder
                    .status
                    .as_deref()
                    .is_some_and(|status| TERMINAL_OWNER_STATUSES.contains(&status))
                    && recorded_cli_runs(holder.terminal_context.as_ref())
            }) {
                return;
            }
            let previous = holder.map(|holder| holder.session_id);
            let outcome = self
                .pool
                .transaction(None, async |tx| -> Result<_, RepositoryError> {
                    session_binding::bind_session(tx, terminal, session_id, project_id, previous)
                        .await
                })
                .await;
            if let Ok(BindOutcome::Bound {
                cleared_pane: Some(pane),
            }) = outcome
            {
                self.announce_label(pane);
            }
        })
    }
}
