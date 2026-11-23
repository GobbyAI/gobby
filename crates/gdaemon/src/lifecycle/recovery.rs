//! The compiled recovery order: one entry per slot of the order, in order.
//!
//! The table is platform-neutral. `tests/contracts/recovery_order.json` is its contract copy,
//! and the suite's `recovery_order` module pins the two to each other and to the runner
//! lifecycle census.

use gobby_core::recovery_step::RecoverySlot;

/// Who owns a slot's step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotOwner {
    /// R3 serves the slot.
    R3,
    /// A later chunk serves the slot; the string names it (`"R4"` or `"R5"`).
    Reserved(&'static str),
}

/// One entry of the recovery order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotSpec {
    /// The slot; its declaration order is its position.
    pub slot: RecoverySlot,
    /// The worker op that runs the slot, once its checkpoint fills it.
    pub python_op: Option<&'static str>,
    /// Who owns the slot's step.
    pub owner: SlotOwner,
    /// The census entries the slot takes: `"phase:<id>"`, `"task:<id>"` or `"service:<id>"`.
    pub census: &'static [&'static str],
    /// Skipped when the bootstrap mode is Node.
    pub hub_only: bool,
    /// Skipped unless the bootstrap mode is Node.
    pub node_only: bool,
}

/// The recovery order.
pub static RECOVERY_ORDER: &[SlotSpec] = &[];
