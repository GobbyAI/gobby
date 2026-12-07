//! The native steps bound before admission at each lease's start.

use std::io;
use std::path::Path;
use std::sync::Arc;

use gobby_core::write_fence::WriteFence;

use crate::periodic::agent_monitor;
use crate::periodic::registry::{CapturedCadence, GroupSpec, NativeStep, ReadyReceipt};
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
}

/// Builds a native step from the lease's context.
pub type Construct = fn(&NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>>;

/// One native step: the loop-list step it runs, its group, the family whose activity gates
/// its binding (`None`: no family gate), and whether it binds only on a hub.
pub struct NativeEntry {
    pub step: &'static str,
    pub group: &'static str,
    pub family: Option<&'static str>,
    /// Binds only when the lease is a hub; on a node the step stays unbound, so the worker
    /// keeps it and applies its own hub-only rule.
    pub hub_only: bool,
    /// The group a native owner declares, for a generation-native entry. `None` for an entry
    /// that overlays a step of the existing inventory.
    pub spec: Option<fn() -> GroupSpec>,
    /// Builds the step from the lease's context.
    pub construct: Construct,
    /// Resolves the group's interval and failure retry from each attempt's captured epoch.
    /// `None` keeps the group's fixed or worker-selected cadence.
    pub cadence: Option<CapturedCadence>,
    /// Whether the owner has a ready receipt for the admitted generation. `None` starts the
    /// group for every admitted generation whose slots succeeded.
    pub ready: Option<ReadyReceipt>,
}

impl NativeEntry {
    /// Overlays `step` of the existing row `group`: the row keeps its worker-selected first
    /// due, and the step keeps its ordinal and error rule.
    pub const fn existing(
        group: &'static str,
        step: &'static str,
        family: Option<&'static str>,
        hub_only: bool,
        construct: Construct,
    ) -> Self {
        Self {
            step,
            group,
            family,
            hub_only,
            spec: None,
            construct,
            cadence: None,
            ready: None,
        }
    }

    /// Registers `step` of a group the native owner declares through `spec`.
    pub const fn generation(
        group: &'static str,
        step: &'static str,
        family: Option<&'static str>,
        hub_only: bool,
        spec: fn() -> GroupSpec,
        construct: Construct,
    ) -> Self {
        Self {
            step,
            group,
            family,
            hub_only,
            spec: Some(spec),
            construct,
            cadence: None,
            ready: None,
        }
    }

    /// Times the group from each attempt's captured epoch through `resolve`.
    pub const fn cadence(self, resolve: CapturedCadence) -> Self {
        Self {
            cadence: Some(resolve),
            ..self
        }
    }

    /// Requires the owner's ready receipt for the admitted generation.
    pub const fn ready(self, predicate: ReadyReceipt) -> Self {
        Self {
            ready: Some(predicate),
            ..self
        }
    }
}

fn sweep_step(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    Ok(Arc::new(SweepStep::new(SweepLauncher::production(
        context.database_url,
        context.fence.cloned(),
    )?)))
}

/// Every native step, in the order they bind.
pub static NATIVE_STEPS: &[NativeEntry] = &[
    NativeEntry::existing(SWEEP_GROUP, SWEEP_STEP, None, false, sweep_step),
    NativeEntry::existing(
        agent_monitor::GROUP,
        ROTATION_STEP,
        Some("runtime"),
        false,
        runtime_rotation::step,
    ),
];
