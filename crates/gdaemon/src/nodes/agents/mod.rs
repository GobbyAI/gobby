//! Durable node-local agent ownership.
#[cfg(unix)]
pub mod agy_gate;
pub mod checkouts;
#[cfg(unix)]
pub(crate) mod code_index;
#[cfg(unix)]
pub mod codex_prompt;
pub mod commands;
#[cfg(unix)]
pub mod executable;
#[cfg(unix)]
pub mod host;
#[cfg(unix)]
mod lanes;
pub mod launch;
#[cfg(unix)]
pub mod provider_command;
#[cfg(unix)]
pub mod provider_env;
pub mod removal_lock;
pub mod repair;
pub mod reports;
pub mod sandbox;
pub mod state;
pub mod state_store;
#[cfg(unix)]
pub mod trust;
pub mod workspace;
mod workspace_bind;

use anyhow::Result;
use state::AgentState;
use state_store::{FileRunStateStore, RunStateStore};
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::{collections::HashMap, sync::Arc};
#[cfg(unix)]
use tokio::sync::watch;
use tokio::sync::{Mutex, Notify};

pub struct NodeAgents {
    pub home: PathBuf,
    pub state: std::sync::Arc<Mutex<AgentState>>,
    pub changed: Notify,
    /// Serializes node reports, so a slower report never posts after a newer one.
    pub report_lock: Mutex<()>,
    /// Checkout roots the hub has accepted from this node. A root is added only after a 2xx.
    pub registered: Mutex<std::collections::BTreeSet<PathBuf>>,
    /// Checkout roots with a registration in flight. The flag records a hook that arrived during it.
    pub checkout_attempts: Mutex<std::collections::BTreeMap<PathBuf, bool>>,
    /// The node's services, set once they exist. Background delivery reaches the hub relay here.
    pub services: std::sync::OnceLock<std::sync::Weak<crate::state::NodeServices>>,
    /// Arrival-ordered turns for the commands that name each run.
    #[cfg(unix)]
    lanes: Arc<lanes::Lanes>,
    /// Runs whose preparation task is still live.
    #[cfg(unix)]
    preparing: std::sync::Mutex<HashMap<String, Preparing>>,
    #[cfg(unix)]
    pub host: host::HostControl,
}

/// A live preparation task. The task holds `busy` until it ends, so a cancel that waits on
/// `busy` reads the run's final phase.
#[cfg(unix)]
struct Preparing {
    /// Set by a cancel; the task selects on it, which stops an awaited seed child.
    cancel: watch::Sender<bool>,
    busy: Arc<Mutex<()>>,
}

impl NodeAgents {
    pub fn open(home: &Path) -> Result<Self> {
        let mut state = FileRunStateStore::new(home).load()?;
        state.recover_after_restart();
        #[cfg(unix)]
        launch::artifacts::sweep_orphans(home, &state);
        let changed = Notify::new();
        // No handle has escaped yet; recovery is persisted before consumers
        // can acquire the mutex or launch a report.
        state.commit(home, &changed)?;
        Ok(Self {
            home: home.to_owned(),
            state: std::sync::Arc::new(Mutex::new(state)),
            changed,
            report_lock: Mutex::new(()),
            registered: Mutex::default(),
            checkout_attempts: Mutex::default(),
            services: Default::default(),
            #[cfg(unix)]
            lanes: Arc::default(),
            #[cfg(unix)]
            preparing: Default::default(),
            #[cfg(unix)]
            host: host::HostControl::new(home),
        })
    }
}
