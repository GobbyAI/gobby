//! Lease-scoped state and effect ports for the terminal WebSocket family.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::Duration;

use gobby_core::family::websocket::{WsConnectionId, WsSender};
use serde_json::{Map, Value};
use tokio::sync::OwnedMutexGuard;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::control::Snapshot;
use crate::family::LIFECYCLE_CAPACITY;
use crate::frames::{ClientMessage, FrameError, RenderEncoding, ServerMessage};
use crate::inventory::{InventoryMetadata, InventoryPage, InventoryQuery};
use crate::leases::Registry;
use crate::repository::Terminal;
use crate::turn_observer::{OperatorWriteOutcome, TerminalTurnObserver};
use crate::write::{BoxFuture, Kind, LeaseClaim};

mod attach;
mod control;
mod host;
mod input;
mod inventory;
mod lifecycle;
mod owner;
mod relay;
mod sizing;

pub use attach::require_machine_owned;
pub use host::HostAttach;
pub use lifecycle::TerminalWs;
pub use owner::owner_write;

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The process-wide handle shared by the listener route tables.
#[derive(Default)]
pub struct TerminalHandle {
    lease: RwLock<Option<Arc<TerminalLease>>>,
    /// Every connected client. It outlives a lease, so a client that connected
    /// before the lease was bound still hears of a lost writer lease.
    clients: Mutex<HashMap<WsConnectionId, Arc<dyn WsSender>>>,
}

impl TerminalHandle {
    /// Publish the lease after its active services have started.
    pub fn bind(&self, lease: Arc<TerminalLease>) {
        *self.lease.write().unwrap_or_else(PoisonError::into_inner) = Some(lease);
    }

    /// Resolve the current lease without holding the slot lock across I/O.
    pub fn current(&self) -> Option<Arc<TerminalLease>> {
        self.lease
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Clear the slot before the lease's services stop. The caller settles the lease.
    pub fn retire(&self) -> Option<Arc<TerminalLease>> {
        self.lease
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

/// Shared state for the lifetime of a daemon lease.
pub struct TerminalLease {
    registry: Arc<Registry>,
    effects: Arc<dyn TerminalEffects>,
    wire: Mutex<lifecycle::Stamp>,
    connections: Mutex<HashMap<WsConnectionId, lifecycle::Connection>>,
    lifecycle: Option<JoinHandle<()>>,
    turn_observer: Option<(Arc<dyn TerminalTurnObserver>, JoinHandle<()>)>,
}

impl TerminalLease {
    /// Build the lease on the active Tokio runtime.
    pub fn new(effects: Arc<dyn TerminalEffects>) -> Arc<Self> {
        Self::build(effects, Self::own_registry(), None)
    }

    /// A lease over the registry its write route also locks and reads. That route drains
    /// the events of the registry.
    pub fn over_registry(effects: Arc<dyn TerminalEffects>, registry: Arc<Registry>) -> Arc<Self> {
        Self::build(effects, (registry, None), None)
    }

    /// Own the optional observer and its consumer for this terminal lease.
    pub fn with_turn_observer(
        effects: Arc<dyn TerminalEffects>,
        observer: Arc<dyn TerminalTurnObserver>,
        consumer: JoinHandle<()>,
    ) -> Arc<Self> {
        Self::build(effects, Self::own_registry(), Some((observer, consumer)))
    }

    /// The handlers publish the wire events themselves. The registry faults when its own
    /// events have no receiver, so drain them.
    fn own_registry() -> (Arc<Registry>, Option<JoinHandle<()>>) {
        let (registry, mut events) = Registry::new(LIFECYCLE_CAPACITY);
        let drain = tokio::spawn(async move { while events.recv().await.is_some() {} });
        (Arc::new(registry), Some(drain))
    }

    fn build(
        effects: Arc<dyn TerminalEffects>,
        (registry, lifecycle): (Arc<Registry>, Option<JoinHandle<()>>),
        turn_observer: Option<(Arc<dyn TerminalTurnObserver>, JoinHandle<()>)>,
    ) -> Arc<Self> {
        Arc::new(Self {
            wire: Mutex::new(lifecycle::Stamp::new(registry.epoch())),
            registry,
            effects,
            connections: Mutex::default(),
            lifecycle,
            turn_observer,
        })
    }

    pub fn registry(&self) -> &Arc<Registry> {
        &self.registry
    }

    pub fn effects(&self) -> &Arc<dyn TerminalEffects> {
        &self.effects
    }

    fn turn_observer(&self) -> Option<Arc<dyn TerminalTurnObserver>> {
        self.turn_observer
            .as_ref()
            .map(|(observer, _)| Arc::clone(observer))
    }

    fn stop_turn_observer(&self) {
        if let Some((_, consumer)) = &self.turn_observer {
            consumer.abort();
        }
    }
}

impl Drop for TerminalLease {
    fn drop(&mut self) {
        self.stop_turn_observer();
        if let Some(drain) = &self.lifecycle {
            drain.abort();
        }
    }
}

/// The store or host authority could not answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectUnavailable;

/// Terminal storage and host effects for the current lease.
pub trait TerminalEffects: Send + Sync + 'static {
    fn terminal(&self, id: Uuid) -> BoxFuture<'_, Result<Option<Terminal>, EffectUnavailable>>;
    fn machine_owner(
        &self,
        machine: Uuid,
    ) -> BoxFuture<'_, Result<Option<Uuid>, EffectUnavailable>>;
    fn locate<'a>(
        &'a self,
        terminal: &'a Terminal,
    ) -> BoxFuture<'a, Result<Locator, AttachFailure>>;
    fn open<'a>(
        &'a self,
        locator: &'a Locator,
        encoding: RenderEncoding,
    ) -> BoxFuture<'a, Result<Box<dyn FrameStream>, AttachFailure>>;
    fn history<'a>(
        &'a self,
        terminal: &'a Terminal,
    ) -> BoxFuture<'a, Result<Snapshot, EffectUnavailable>>;
    fn create(&self, request: CreateTerminal) -> BoxFuture<'_, CreateOutcome>;
    fn kill<'a>(&'a self, terminal: &'a Terminal) -> BoxFuture<'a, Result<bool, String>>;

    fn inventory(
        &self,
        _query: InventoryQuery,
    ) -> BoxFuture<'_, Result<InventoryPage, EffectUnavailable>> {
        Box::pin(async { Err(EffectUnavailable) })
    }

    fn inventory_metadata<'a>(
        &'a self,
        _rows: &'a [Terminal],
    ) -> BoxFuture<'a, HashMap<Uuid, InventoryMetadata>> {
        Box::pin(async { HashMap::new() })
    }

    fn resize<'a>(
        &'a self,
        _terminal: &'a Terminal,
        _rows: u16,
        _cols: u16,
    ) -> BoxFuture<'a, Result<(), EffectUnavailable>> {
        Box::pin(async { Err(EffectUnavailable) })
    }

    fn record_dimensions(
        &self,
        _terminal: Uuid,
        _rows: u16,
        _cols: u16,
    ) -> BoxFuture<'_, Result<(), EffectUnavailable>> {
        Box::pin(async { Err(EffectUnavailable) })
    }

    fn record_dimensions_for<'a>(
        &'a self,
        terminal: &'a Terminal,
        rows: u16,
        cols: u16,
    ) -> BoxFuture<'a, Result<(), EffectUnavailable>> {
        self.record_dimensions(terminal.id, rows, cols)
    }

    /// Dispatch an admitted operator write through the configured host owner.
    fn operator_write<'a>(
        &'a self,
        _held: &'a OwnedMutexGuard<()>,
        _terminal: &'a Terminal,
        _request: &'a OperatorWrite,
    ) -> BoxFuture<'a, Result<OperatorWriteOutcome, EffectUnavailable>> {
        Box::pin(async { Err(EffectUnavailable) })
    }

    /// Whether the lease these effects act under was lost.
    fn authority_lost(&self) -> bool {
        false
    }

    /// How long a relay waits for an upgraded host to answer before a lost frame
    /// stream ends its attachment.
    fn reopen_window(&self) -> Duration {
        HOST_UPGRADE_BUDGET
    }
}

/// `HOST_BUDGET_SECONDS` in Python's `terminals/host_upgrade.py`.
pub const HOST_UPGRADE_BUDGET: Duration = Duration::from_secs(15);

/// A host frame connection after attachment.
pub trait FrameStream: Send {
    fn recv(&mut self) -> BoxFuture<'_, Result<HostFrame, FrameError>>;

    fn control(&self) -> Option<Arc<dyn FrameControl>> {
        None
    }
}

/// Write to one frame attachment while its reader continues draining output.
pub trait FrameControl: Send + Sync {
    fn send<'a>(&'a self, message: &'a ClientMessage) -> BoxFuture<'a, Result<(), FrameError>>;
}

pub struct HostFrame {
    pub message: ServerMessage,
    /// Host frame payload without its length prefix.
    pub raw: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Locator {
    pub host_epoch: String,
    pub generation: Option<u64>,
    pub frame_socket: PathBuf,
    pub host_terminal_id: Option<String>,
    pub capabilities: Vec<String>,
}

/// Input already admitted against a connection and its attachment by the family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorWrite {
    pub lease: LeaseClaim,
    pub action_key: String,
    pub kind: Kind,
    pub payload: String,
}

pub struct CreateTerminal {
    pub project_id: String,
    pub rows: i64,
    pub cols: i64,
    pub cwd: Option<Value>,
    pub command: Vec<String>,
    pub terminal_theme: Option<Map<String, Value>>,
}

pub struct CreateOutcome {
    pub terminal_id: Option<Uuid>,
    pub success: bool,
    pub error: Option<String>,
    pub error_detail: Option<String>,
}

/// Host failures reported by terminal attach.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachFailure {
    TerminalExited,
    HostEpochStale,
    HostNotReady,
    RuntimeUnavailable,
    ProxyUnavailable,
    LocatorFailed,
    LocatorInvalid,
    HostUnavailable,
    FrameInvalid,
    HostCapacity,
    DescriptorExhausted,
    ProxyStartFailed,
    HostOpenTimeout,
    ProxyStartTimeout,
}

impl AttachFailure {
    pub const fn code(self) -> &'static str {
        self.wire().0
    }

    pub const fn reason(self) -> &'static str {
        self.wire().1
    }

    const fn wire(self) -> (&'static str, &'static str) {
        match self {
            Self::TerminalExited => (
                "terminal_exited",
                "terminal row is exited or orphaned; nothing to attach",
            ),
            Self::HostEpochStale => (
                "host_epoch_stale",
                "terminal belongs to an earlier gterm host incarnation",
            ),
            Self::HostNotReady => (
                "host_not_ready",
                "terminal host or terminal spawn is not ready",
            ),
            Self::RuntimeUnavailable => ("runtime_unavailable", "no terminal runtime for backend"),
            Self::ProxyUnavailable => ("proxy_unavailable", "proxy frame opener is not available"),
            Self::LocatorFailed => ("locator_failed", "attach_locator raised"),
            Self::LocatorInvalid => (
                "locator_invalid",
                "attach_locator did not return an AttachLocator",
            ),
            Self::HostUnavailable => (
                "host_unavailable",
                "opening the proxy frame connection failed",
            ),
            Self::FrameInvalid => (
                "frame_invalid",
                "proxy frame opener returned an unusable frame",
            ),
            Self::HostCapacity => ("capacity", "terminal host attachment capacity is full"),
            Self::DescriptorExhausted => (
                "descriptor_exhausted",
                "no file descriptor is available for the terminal frame connection",
            ),
            Self::ProxyStartFailed => (
                "proxy_start_failed",
                "proxy frame handshake or relay start failed",
            ),
            Self::HostOpenTimeout => (
                "host_open_timeout",
                "opening the proxy frame connection did not finish in time",
            ),
            Self::ProxyStartTimeout => (
                "proxy_start_timeout",
                "proxy frame handshake did not finish in time",
            ),
        }
    }
}
