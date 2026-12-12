//! Agent-step instance state: the storage protocol's mutation lock and update refusals.

use gobby_core::postgres_pool::LockTarget;
use uuid::Uuid;

/// Python's `AgentStepInstanceMutation` lock target (`src/gobby/storage/hub/protocol.py:276-281`):
/// one session's agent-step instance. Both daemons contend on the same key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentStepInstanceMutation {
    pub session_id: Uuid,
}

/// Python's `AgentStepInstanceMutation.PRIORITY`.
pub const AGENT_STEP_INSTANCE_PRIORITY: i32 = 875;

impl LockTarget for AgentStepInstanceMutation {
    fn priority(&self) -> i32 {
        AGENT_STEP_INSTANCE_PRIORITY
    }

    /// The key Python's `advisory_lock_keys` gives this target
    /// (`src/gobby/storage/hub/postgres_pool.py:922`).
    fn keys(&self) -> Vec<String> {
        vec![format!("agent_step_instance:{}", self.session_id)]
    }
}

/// Whether the session has a bound agent-step instance to update.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepBinding {
    Bound,
    Missing,
}

/// The kind of step state an update names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepField {
    /// Ordinary step state the step's own tools may write.
    Ordinary,
    /// Reserved metadata no tool call may write.
    Reserved,
}

/// Why a step-state update was refused. Nothing is written on refusal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepUpdateRefusal {
    /// No agent-step instance is bound, so there is nothing to update.
    MissingBinding,
    /// The update names reserved metadata.
    ReservedField,
}

/// Admit or refuse one step-state update. A missing binding refuses before the field is read.
pub fn check_step_update(binding: StepBinding, field: StepField) -> Result<(), StepUpdateRefusal> {
    match (binding, field) {
        (StepBinding::Missing, _) => Err(StepUpdateRefusal::MissingBinding),
        (StepBinding::Bound, StepField::Reserved) => Err(StepUpdateRefusal::ReservedField),
        (StepBinding::Bound, StepField::Ordinary) => Ok(()),
    }
}
