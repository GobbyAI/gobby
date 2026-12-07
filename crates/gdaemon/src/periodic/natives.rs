//! The native steps bound before admission at each lease's start.

use std::io;
use std::path::Path;
use std::sync::Arc;

use gobby_core::family::ConfigEpoch;
use gobby_core::write_fence::WriteFence;
use tokio::sync::watch;

use crate::periodic::agent_monitor;
use crate::periodic::claim_sweep::{self, CLAIM_SWEEP_GROUP, CLAIM_SWEEP_STEP};
use crate::periodic::registry::NativeStep;
use crate::periodic::runtime_rotation::{self, ROTATION_STEP};
use crate::periodic::sweep::{SWEEP_GROUP, SWEEP_STEP, SweepLauncher, SweepStep};

/// What a lease gives each native step's constructor.
pub struct NativeContext<'a> {
    /// The daemon's own database URL.
    pub database_url: &'a str,
    /// The daemon's home.
    pub home: &'a Path,
    /// The lease lifetime's write fence, which the step's writes run under.
    pub fence: Option<&'a WriteFence>,
    /// The process's configuration epoch, whose active values a step reads at each run
    /// (`None`: no epoch, so each key reads its contract default).
    pub config: Option<&'a watch::Receiver<ConfigEpoch>>,
}

/// One native step: the loop-list step it runs, its group, the family whose activity gates
/// its binding (`None`: no family gate), and whether it binds only on a hub.
pub struct NativeEntry {
    pub step: &'static str,
    pub group: &'static str,
    pub family: Option<&'static str>,
    /// Binds only when the lease is a hub; on a node the step stays unbound, so the worker
    /// keeps it and applies its own hub-only rule.
    pub hub_only: bool,
    /// Builds the step from the lease's context.
    pub construct: fn(&NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>>,
}

fn sweep_step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    Ok(Arc::new(SweepStep::new(SweepLauncher::production(
        context.database_url,
        context.fence.cloned(),
    )?)))
}

/// Every native step, in the order they bind.
pub static NATIVE_STEPS: &[NativeEntry] = &[
    NativeEntry {
        step: SWEEP_STEP,
        group: SWEEP_GROUP,
        family: None,
        hub_only: false,
        construct: sweep_step,
    },
    NativeEntry {
        step: ROTATION_STEP,
        group: agent_monitor::GROUP,
        family: Some("runtime"),
        hub_only: false,
        construct: runtime_rotation::step,
    },
    NativeEntry {
        step: CLAIM_SWEEP_STEP,
        group: CLAIM_SWEEP_GROUP,
        family: Some("tasks"),
        hub_only: true,
        construct: claim_sweep::step,
    },
];
