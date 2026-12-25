//! The compiled recovery order: one entry per slot of the order, in order.
//!
//! The table is platform-neutral. `tests/contracts/recovery_order.json` is its contract copy,
//! and the suite's `recovery_order` module pins the two to each other and to the runner
//! lifecycle census.

use gobby_core::recovery_step::RecoverySlot;

pub mod carry;
pub mod cron;
#[cfg(all(test, unix))]
mod cron_tests;
#[cfg(all(test, unix))]
mod dream_tests;
pub mod driver;
#[cfg(all(test, unix))]
mod spawn_tests;
#[cfg(all(test, unix))]
mod tests;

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

/// An R3 slot with no mode skip.
const fn r3(
    slot: RecoverySlot,
    python_op: Option<&'static str>,
    census: &'static [&'static str],
) -> SlotSpec {
    SlotSpec {
        slot,
        python_op,
        owner: SlotOwner::R3,
        census,
        hub_only: false,
        node_only: false,
    }
}

/// A slot a later chunk serves; it has no Python op.
const fn reserved(
    slot: RecoverySlot,
    owner: &'static str,
    census: &'static [&'static str],
    hub_only: bool,
    node_only: bool,
) -> SlotSpec {
    SlotSpec {
        slot,
        python_op: None,
        owner: SlotOwner::Reserved(owner),
        census,
        hub_only,
        node_only,
    }
}

/// The recovery order: the pre-spawn slot, the construction steps, the worktree delete task,
/// then the restart recovery chain in its runner order. The order itself takes the census's
/// `task:restart-recovery`.
pub static RECOVERY_ORDER: &[SlotSpec] = &[
    r3(RecoverySlot::PendingInteractionExpire, None, &[]),
    r3(
        RecoverySlot::FeedbackOrphanMark,
        Some("recovery.feedback_orphan_mark"),
        &[],
    ),
    r3(
        RecoverySlot::MemoryDreamReconcile,
        Some("recovery.memory_dream_reconcile"),
        &[],
    ),
    r3(
        RecoverySlot::WorktreeDeleteRecovery,
        Some("recovery.worktree_delete_recovery"),
        &["task:worktree-delete-recovery"],
    ),
    SlotSpec {
        slot: RecoverySlot::CommunicationsStart,
        python_op: Some("services.communications_start"),
        owner: SlotOwner::Reserved("R5"),
        census: &["phase:communications_start"],
        hub_only: true,
        node_only: false,
    },
    r3(
        RecoverySlot::HookInboxDrain,
        Some("recovery.hook_inbox_drain"),
        &["phase:hook_replay_barrier"],
    ),
    r3(
        RecoverySlot::HookBarrierClassification,
        Some("recovery.hook_barrier_classification"),
        &["phase:hook_replay_barrier"],
    ),
    r3(
        RecoverySlot::RestartSessionReconciliation,
        Some("recovery.restart_session_reconciliation"),
        &["phase:restart_session_reconciliation"],
    ),
    r3(
        RecoverySlot::DeadHandoffResume,
        Some("recovery.dead_handoff_resume"),
        &[],
    ),
    r3(
        RecoverySlot::WakeReplayOpen,
        Some("recovery.wake_replay_open"),
        &["phase:wake_replay_open", "service:wake_replay_coordinator"],
    ),
    r3(
        RecoverySlot::AgentRunReconciliation,
        Some("recovery.agent_run_reconciliation"),
        &["phase:agent_run_reconciliation"],
    ),
    r3(
        RecoverySlot::SandboxReaping,
        Some("recovery.sandbox_reaping"),
        &["phase:sandbox_reaping", "task:sandbox-run-root-sweep"],
    ),
    r3(
        RecoverySlot::CompletionSubscriberRecovery,
        Some("recovery.completion_subscriber_recovery"),
        &["phase:completion_subscriber_recovery"],
    ),
    reserved(
        RecoverySlot::CoreServices,
        "R4",
        &["phase:core_services"],
        true,
        false,
    ),
    reserved(
        RecoverySlot::NodeMachineLocalLifecycle,
        "R4",
        &["phase:node_machine_local_lifecycle"],
        false,
        true,
    ),
    r3(
        RecoverySlot::AgentLifecycleMonitor,
        Some("recovery.agent_lifecycle_monitor"),
        &[
            "phase:agent_lifecycle_monitor",
            "service:agent_lifecycle_monitor",
        ],
    ),
    // No Python op of the table: the driver sends the cron startup reconcile here by slot
    // name, only past a complete barrier and a succeeded agent run reconciliation.
    reserved(
        RecoverySlot::CronScheduler,
        "R4",
        &["phase:cron_scheduler"],
        true,
        false,
    ),
    SlotSpec {
        slot: RecoverySlot::PipelineRecovery,
        python_op: Some("recovery.pipeline_recovery"),
        owner: SlotOwner::R3,
        census: &["phase:pipeline_recovery"],
        hub_only: true,
        node_only: false,
    },
    reserved(
        RecoverySlot::SystemAutomationStart,
        "R4",
        &["phase:system_automation_start"],
        true,
        false,
    ),
    // No Python op: the native memory family registers the step, and it runs before
    // readiness so memory admission can wait for it.
    reserved(
        RecoverySlot::MemoryProjectionRepair,
        "R2",
        &["task:memory-projection-scope-repair"],
        false,
        false,
    ),
    r3(
        RecoverySlot::RecoveryReady,
        Some("recovery.restart_recovery_ready"),
        &[],
    ),
];
