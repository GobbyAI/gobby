//! Family ownership declarations for the worker lifecycle.

use std::collections::{HashMap, HashSet};
use std::fmt;

use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::ActivationEntry;
use gobby_core::recovery_step::RecoverySlot;

use super::recovery::RECOVERY_ORDER;
use super::service_inventory::{
    LIFESPAN_START_ORDER, LifespanEntry, SERVICE_START_ORDER, StartEntry,
};
use crate::periodic::{SegmentSpec, natives::NATIVE_STEPS, steps};

/// A unit of worker work that a native family can replace.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum OwnerKey {
    Start(StartEntry),
    Lifespan(LifespanEntry),
    Recovery(RecoverySlot),
    PeriodicStep(&'static str),
    CronHandler(&'static str),
}

/// Evidence produced during a single worker attempt.
#[expect(
    dead_code,
    reason = "the tests-first carrier is inert until admission uses it"
)]
pub(crate) struct OwnerProof {
    pub(crate) generation: u64,
    pub(crate) keys: HashSet<OwnerKey>,
}

/// One cut's atomic claim on the keys it replaces.
pub struct OwnerRow {
    pub keys: &'static [OwnerKey],
    pub family: &'static str,
    pub cut: fn(&FamilyContext) -> bool,
}

/// Production claims are contributed by the cuts that transfer ownership.
pub const OWNER_TABLE: &[OwnerRow] = &[];

/// Failure to resolve the ownership declarations.
#[derive(Debug)]
pub struct OwnerTableError(pub(super) &'static str);

impl fmt::Display for OwnerTableError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "invalid lifecycle owner table: {}", self.0)
    }
}

impl std::error::Error for OwnerTableError {}

#[derive(Clone, Copy)]
pub enum OwnerSelection {
    Legacy,
    Python,
    Native(&'static str),
}

/// The immutable ownership decision for one daemon process.
#[derive(Default)]
pub struct OwnerSnapshot {
    owners: HashMap<OwnerKey, OwnerSelection>,
}

impl OwnerSnapshot {
    pub fn resolve<S>(
        rows: &[OwnerRow],
        activation: &[ActivationEntry<S>],
        ctx: &FamilyContext,
    ) -> Result<Self, OwnerTableError> {
        let mut snapshot = Self::default();
        for row in rows {
            validate_cohorts(row.keys)?;
            for &key in row.keys {
                validate_key(key)?;
                if snapshot
                    .owners
                    .insert(key, OwnerSelection::Python)
                    .is_some()
                {
                    return Err(OwnerTableError("duplicate key"));
                }
            }
        }
        for row in rows {
            let cut = (row.cut)(ctx);
            if cut
                && activation.iter().any(|entry| {
                    entry.family.name() == row.family && entry.backend == RouteBackend::Native
                })
            {
                for &key in row.keys {
                    snapshot
                        .owners
                        .insert(key, OwnerSelection::Native(row.family));
                }
            }
        }
        Ok(snapshot)
    }

    pub fn selection(&self, key: OwnerKey) -> OwnerSelection {
        self.owners
            .get(&key)
            .copied()
            .unwrap_or(OwnerSelection::Legacy)
    }

    pub fn native_owns(&self, key: OwnerKey) -> bool {
        matches!(self.selection(key), OwnerSelection::Native(_))
    }

    pub(super) fn native_cron_handlers(&self) -> Vec<&'static str> {
        let mut handlers: Vec<_> = self
            .owners
            .iter()
            .filter_map(|(key, owner)| match (key, owner) {
                (OwnerKey::CronHandler(handler), OwnerSelection::Native(_)) => Some(*handler),
                _ => None,
            })
            .collect();
        handlers.sort_unstable();
        handlers
    }
}

fn validate_key(key: OwnerKey) -> Result<(), OwnerTableError> {
    let known = match key {
        OwnerKey::Start(
            StartEntry::OwnerLoopBindings
            | StartEntry::CoordinationWaits
            | StartEntry::HttpServe
            | StartEntry::StartupReady,
        ) => return Err(OwnerTableError("mandatory worker entry")),
        OwnerKey::Start(start) => SERVICE_START_ORDER.contains(&start),
        OwnerKey::Lifespan(start) => LIFESPAN_START_ORDER.contains(&start),
        OwnerKey::Recovery(slot) if slot.worker_owned() => {
            return Err(OwnerTableError("mandatory worker entry"));
        }
        OwnerKey::Recovery(slot) => RECOVERY_ORDER.iter().any(|entry| entry.slot == slot),
        OwnerKey::PeriodicStep(id) => {
            NATIVE_STEPS.iter().any(|entry| entry.step == id)
                || steps::groups()
                    .iter()
                    .flat_map(|group| &group.segments)
                    .any(|segment| match segment {
                        SegmentSpec::Python { steps } => steps.iter().any(|step| step == id),
                        SegmentSpec::Native { step, .. } => step == id,
                    })
        }
        OwnerKey::CronHandler(id) => !id.is_empty(),
    };
    if known {
        Ok(())
    } else {
        Err(OwnerTableError("unknown key"))
    }
}

fn validate_cohorts(keys: &[OwnerKey]) -> Result<(), OwnerTableError> {
    const PENDING_INTERACTION: &[OwnerKey] = &[
        OwnerKey::Lifespan(LifespanEntry::PendingInteractionExpire),
        OwnerKey::Recovery(RecoverySlot::PendingInteractionExpire),
    ];
    const CRON_SCHEDULER: &[OwnerKey] = &[
        OwnerKey::PeriodicStep("check-due-jobs"),
        OwnerKey::PeriodicStep("run-history-cleanup"),
        OwnerKey::Recovery(RecoverySlot::CronScheduler),
    ];
    for cohort in [PENDING_INTERACTION, CRON_SCHEDULER] {
        if cohort.iter().any(|key| keys.contains(key))
            && !cohort.iter().all(|key| keys.contains(key))
        {
            return Err(OwnerTableError("incomplete cohort"));
        }
    }
    if keys.contains(&OwnerKey::Start(StartEntry::CodeIndexBm25))
        && !keys.contains(&OwnerKey::Start(StartEntry::CodeIndexTasks))
    {
        return Err(OwnerTableError("split readiness chain"));
    }
    Ok(())
}
