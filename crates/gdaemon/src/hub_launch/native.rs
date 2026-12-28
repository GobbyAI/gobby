//! Dormant launch of an admitted hub attempt on this machine's native terminal host, in place
//! of the worker operation. The attempt's terminal row already exists and is pending.

use std::collections::BTreeMap;

use gobby_core::route_family::BoxFut;
use gobby_terminals::local_spawn::{LocalSpawn, SpawnOutcome, ThemeSource};
use tokio::time::Instant;
use uuid::Uuid;

use super::composition::{AdmittedLaunch, LaunchOutcome, LaunchReceipt};

/// Runs one launch to its end on the native terminal host.
pub trait NativeRuntime: Send + Sync {
    fn launch(&self, spawn: LocalSpawn) -> BoxFut<'_, SpawnOutcome>;
}

/// What the worker reads for itself and a native launch is given.
pub struct Surroundings<'a> {
    /// This daemon's own environment.
    pub ambient: &'a BTreeMap<String, String>,
    pub theme_from: Option<ThemeSource>,
}

/// Launches once, with the same receipt as [`super::composition::dispatch_launch`].
pub async fn launch_natively(
    _runtime: &dyn NativeRuntime,
    _hub_machine: Uuid,
    launch: AdmittedLaunch<'_>,
    _surroundings: Surroundings<'_>,
    _deadline: Instant,
) -> LaunchReceipt {
    LaunchReceipt {
        identity: launch.identity,
        outcome: LaunchOutcome::NotDispatched,
    }
}
