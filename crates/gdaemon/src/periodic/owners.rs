//! Operator-facing periodic status from the current lease's compiled registry.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, Weak};

use gobby_core::bootstrap::RunMode;
use gobby_core::recovery_step::RecoverySlot;
use serde::Serialize;
use tokio::sync::watch;

use super::registry::{GroupSpec, Registry, SegmentSpec};
use crate::lease::LeaseState;
use crate::lifecycle::recovery::{SlotSpec, driver::has_no_work};

#[derive(Default)]
pub(crate) struct PeriodicHealth(Mutex<Weak<Registry>>);

impl PeriodicHealth {
    pub(crate) fn install(self: &Arc<Self>, registry: &Arc<Registry>) -> PublishedReport {
        let registry = Arc::downgrade(registry);
        *self.0.lock().unwrap_or_else(|err| err.into_inner()) = registry.clone();
        PublishedReport {
            health: Arc::clone(self),
            registry,
        }
    }

    pub(crate) fn snapshot(&self) -> Report {
        let current = self.0.lock().unwrap_or_else(|err| err.into_inner());
        current
            .upgrade()
            .map_or_else(Report::default, |registry| registry.periodic_health())
    }
}

pub(crate) struct PublishedReport {
    health: Arc<PeriodicHealth>,
    registry: Weak<Registry>,
}

impl Drop for PublishedReport {
    fn drop(&mut self) {
        let mut current = self.health.0.lock().unwrap_or_else(|err| err.into_inner());
        if current.ptr_eq(&self.registry) {
            *current = Weak::new();
        }
    }
}

pub(crate) struct ReportInputs {
    pub(crate) hub: bool,
    pub(crate) no_worker: bool,
    pub(crate) missing_slots: Vec<RecoverySlot>,
    pub(crate) lease: Option<watch::Receiver<LeaseState>>,
}

impl ReportInputs {
    pub(super) fn active(&self) -> bool {
        self.lease
            .as_ref()
            .is_none_or(|lease| matches!(*lease.borrow(), LeaseState::Active))
    }
}

#[derive(Default, Serialize)]
pub(crate) struct Report {
    pub(crate) withheld: BTreeMap<String, String>,
    pub(crate) missing_owners: BTreeSet<String>,
    #[serde(skip)]
    pub(crate) degraded: bool,
}

pub(crate) fn missing_recovery_slots(
    order: &[SlotSpec],
    mode: RunMode,
    mut registered: impl FnMut(RecoverySlot) -> bool,
) -> Vec<RecoverySlot> {
    let node = mode == RunMode::Node;
    order
        .iter()
        .filter(|entry| !(entry.hub_only && node || entry.node_only && !node))
        .map(|entry| entry.slot)
        .filter(|&slot| {
            slot != RecoverySlot::RecoveryReady && !has_no_work(slot) && !registered(slot)
        })
        .collect()
}

/// Enumerate the selected platform's registered bindings and applicable compiled groups.
pub(super) fn missing_owners<'a>(
    groups: impl Iterator<Item = &'a GroupSpec>,
    missing_slots: &[RecoverySlot],
    mut bound: impl FnMut(&str) -> bool,
) -> BTreeSet<String> {
    groups
        .flat_map(|group| {
            group
                .segments
                .iter()
                .flat_map(segment_steps)
                .map(move |step| (group, step))
        })
        .filter(|&(_, step)| !bound(step))
        .map(|(group, step)| format!("{}/{step}", group.group))
        .chain(missing_slots.iter().map(|slot| slot.name().to_owned()))
        .collect()
}

fn segment_steps(segment: &SegmentSpec) -> impl Iterator<Item = &str> {
    let steps = match segment {
        SegmentSpec::Python { steps } => steps.as_slice(),
        SegmentSpec::Native { step, .. } => std::slice::from_ref(step),
    };
    steps.iter().map(String::as_str)
}

pub(super) enum Reason<'a> {
    Fixed(&'static str),
    Slot(RecoverySlot),
    MissingOwner(&'a str),
}

impl<'a> Reason<'a> {
    pub(super) fn from_status(group: &'a GroupSpec, status: &str) -> Self {
        Self::Fixed(match status {
            "withheld:not_built" => "withheld:not_built",
            "withheld:not_ready" => "withheld:not_ready",
            "withheld:config_unavailable" => "withheld:config_unavailable",
            "withheld:owner_binding_unproven" => "withheld:owner_binding_unproven",
            "withheld:owner_skip_unproven" => "withheld:owner_skip_unproven",
            "withheld:previous_owner_unsettled" => "withheld:previous_owner_unsettled",
            _ => {
                if let Some(name) = status.strip_prefix("withheld:no_native_owner:")
                    && let Some(step) = group
                        .segments
                        .iter()
                        .flat_map(segment_steps)
                        .find(|&step| step == name)
                {
                    return Self::MissingOwner(step);
                }
                if let Some(slot) = group
                    .slots
                    .iter()
                    .chain(group.node_slots.iter().flatten())
                    .find(|slot| status == format!("withheld:{slot:?}"))
                {
                    return Self::Slot(*slot);
                }
                "withheld:unknown_reason"
            }
        })
    }

    pub(super) fn is_fault(&self) -> bool {
        matches!(self, Self::Slot(_) | Self::MissingOwner(_))
    }

    pub(super) fn public_name(&self) -> String {
        match self {
            Self::Fixed(reason) => (*reason).to_owned(),
            Self::Slot(slot) => format!("withheld:{slot:?}"),
            Self::MissingOwner(step) => format!("withheld:no_native_owner:{step}"),
        }
    }
}
