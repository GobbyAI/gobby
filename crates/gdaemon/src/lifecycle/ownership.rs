//! Family ownership declarations for the worker lifecycle.

use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::ActivationEntry;
use gobby_core::recovery_step::RecoverySlot;

use super::services::{LifespanEntry, StartEntry};

/// A unit of worker work that a native family can replace.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum OwnerKey {
    Start(StartEntry),
    Lifespan(LifespanEntry),
    Recovery(RecoverySlot),
    PeriodicStep(&'static str),
    CronHandler(&'static str),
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
pub struct OwnerTableError;

/// The immutable ownership decision for one daemon process.
pub struct OwnerSnapshot;

impl OwnerSnapshot {
    pub fn resolve<S>(
        _rows: &[OwnerRow],
        _activation: &[ActivationEntry<S>],
        _ctx: &FamilyContext,
    ) -> Result<Self, OwnerTableError> {
        Ok(Self)
    }
}
