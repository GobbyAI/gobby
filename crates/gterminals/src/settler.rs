//! Settles terminal rows from what the owned native host reports: its inventory after an
//! event gap, its exit events, and its death. Launches read [`Ready`] before they reserve.

use std::{sync::Arc, time::Duration};

use gobby_core::{postgres_pool::Pool, write_fence::WriteFence};
use tokio::sync::watch;
use uuid::Uuid;

use crate::{
    control::{HostEvent, Inventory},
    host::EpochSnapshot,
    reconcile,
    repository::Terminal,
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

pub struct Settler<E> {
    #[expect(dead_code, reason = "tests first")]
    pool: Arc<Pool>,
    #[expect(dead_code, reason = "tests first")]
    machine: Uuid,
    #[expect(dead_code, reason = "tests first")]
    fence: WriteFence,
    #[expect(dead_code, reason = "tests first")]
    spawn_in_doubt: Duration,
    effects: E,
    ready: watch::Sender<Option<Ready>>,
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
        }
    }

    pub fn effects(&self) -> &E {
        &self.effects
    }

    pub fn ready(&self) -> watch::Receiver<Option<Ready>> {
        self.ready.subscribe()
    }

    /// Withdraws readiness; the event stream broke or the host is unavailable.
    pub fn interrupt(&self) {}

    /// Reconciles a complete inventory, then applies the events seen after its cut.
    pub async fn recover(
        &self,
        _epochs: &EpochSnapshot,
        _inventory: &Inventory,
        _replay: &[HostEvent],
    ) -> anyhow::Result<()> {
        Ok(())
    }

    /// Applies one event of the recovered epoch, once and in sequence.
    pub async fn observe(&self, _event: &HostEvent) -> anyhow::Result<()> {
        Ok(())
    }

    /// Orphans the live rows of a dead host, interrupts their runs and reaps their processes.
    pub async fn host_died(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Drops the write latches a dead daemon left for web viewers on this machine's rows, under
/// the lease `ready` names. Every other key and the quarantine stay. Returns how many went.
pub async fn clear_viewer_latches(_pool: &Pool, _ready: &Ready) -> anyhow::Result<u64> {
    Ok(0)
}
