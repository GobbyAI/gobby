//! Starts a process on this machine's native terminal host for a pending terminal row, as
//! `prepare_spawn` and `commit_spawn` do in `src/gobby/terminals/native_runtime.py`.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, PoisonError},
};

use gobby_core::postgres_pool::Pool;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;
use uuid::Uuid;

use crate::{control::ControlClient, host::HostFailure, repository::Terminal, settler::Ready};

/// Opens authenticated control connections to the terminal host. It never starts a host.
pub trait Dial: Send + Sync + 'static {
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    fn open(&self)
    -> impl Future<Output = Result<ControlClient<Self::Stream>, HostFailure>> + Send;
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
    pub fn of(_spawner: &Terminal) -> Option<Self> {
        None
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
pub struct LaunchHold;

impl Launching {
    /// Holds the row of a launch that starts now.
    pub fn hold(&self, _terminal_id: Uuid) -> LaunchHold {
        LaunchHold
    }

    pub fn holds(&self, terminal_id: Uuid) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(&terminal_id)
    }
}

/// Launches processes on the native host while the settler is ready.
pub struct LocalSpawner<D> {
    _pool: Arc<Pool>,
    _dial: Arc<D>,
    _ready: watch::Receiver<Option<Ready>>,
    launching: Launching,
}

impl<D: Dial> LocalSpawner<D> {
    pub fn new(pool: Arc<Pool>, dial: Arc<D>, ready: watch::Receiver<Option<Ready>>) -> Self {
        Self {
            _pool: pool,
            _dial: dial,
            _ready: ready,
            launching: Launching::default(),
        }
    }

    pub fn launching(&self) -> Launching {
        self.launching.clone()
    }

    /// Runs one launch to its end, also when the returned future is dropped.
    pub async fn launch(&self, _spawn: LocalSpawn) -> SpawnOutcome {
        SpawnOutcome::InDoubt("the native launch is not implemented".into())
    }
}
