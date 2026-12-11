//! The native steps bound before admission at each lease's start.

use std::io;
use std::sync::Arc;

pub use gobby_core::periodic::NativeContext;

use crate::periodic::agent_monitor;
use crate::periodic::registry::{CapturedCadence, GroupSpec, NativeStep, ReadyReceipt};
use crate::periodic::runtime_rotation::{self, ROTATION_STEP};
use crate::periodic::sweep::{SWEEP_GROUP, SWEEP_STEP, SweepLauncher, SweepStep};

/// Builds a native step from the lease's context.
pub type Construct = fn(&NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>>;

/// Determines whether the owner's named cut is active in the trusted startup context.
pub type CutPredicate = fn(&str, &NativeContext<'_>) -> bool;

/// The stable cut identity and its owner's activation predicate.
pub struct StepCut {
    pub id: &'static str,
    pub active: CutPredicate,
}

/// The steps staged together before a native binding is published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CohortPolicy {
    /// The explicit complete set of ordered (group, step) keys.
    Members(&'static [(&'static str, &'static str)]),
    /// Every step in the existing worker row.
    AtomicRow,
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
    /// `None` leaves this step an independent binding.
    pub cohort: Option<CohortPolicy>,
    /// The owner's explicit cut, independent of its family backend selection.
    pub cut: Option<StepCut>,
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
            cohort: None,
            cut: None,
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
            cohort: None,
            cut: None,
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

    /// Stage the explicitly named members together.
    pub const fn cohort(self, members: &'static [(&'static str, &'static str)]) -> Self {
        Self {
            cohort: Some(CohortPolicy::Members(members)),
            ..self
        }
    }

    /// Stage the entire existing worker row together.
    pub const fn atomic_row(self) -> Self {
        Self {
            cohort: Some(CohortPolicy::AtomicRow),
            ..self
        }
    }

    /// Declares the stable cut and its owner's activation predicate.
    pub const fn cut(self, id: &'static str, active: CutPredicate) -> Self {
        Self {
            cut: Some(StepCut { id, active }),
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
    )
    .cut(runtime_rotation::ROTATION_CUT, runtime_rotation::cut_active),
];
