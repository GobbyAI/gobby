use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use gobby_core::bootstrap::RunMode;
use gobby_core::recovery_step::RecoverySlot;

use super::{Registry, agent_monitor};
use crate::lifecycle::recovery::RECOVERY_ORDER;
use crate::lifecycle::worker_handshake::{RUNNER_DEFAULT, RunnerMode};

const REQUIRED: [RecoverySlot; 5] = [
    RecoverySlot::AgentLifecycleMonitor,
    RecoverySlot::DeadHandoffResume,
    RecoverySlot::WakeReplayOpen,
    RecoverySlot::CompletionSubscriberRecovery,
    RecoverySlot::PipelineRecovery,
];

fn monitor_admittable(
    registry: &Registry,
    succeeded: &BTreeSet<RecoverySlot>,
    mode: RunMode,
) -> bool {
    let node = mode == RunMode::Node;
    registry
        .groups()
        .iter()
        .any(|group| group.group == agent_monitor::GROUP)
        && RECOVERY_ORDER
            .iter()
            .filter(|entry| REQUIRED.contains(&entry.slot))
            .filter(|entry| !(entry.hub_only && node || entry.node_only && !node))
            .all(|entry| succeeded.contains(&entry.slot))
}

struct MonitorContext {
    runner_mode: RunnerMode,
    registry: Option<Weak<Registry>>,
}

impl Default for MonitorContext {
    fn default() -> Self {
        Self {
            runner_mode: RUNNER_DEFAULT,
            registry: None,
        }
    }
}

/// The live lease owns the registry. Recovery reads it while deciding the ready verdict.
#[derive(Default)]
pub(crate) struct MonitorReadiness(Mutex<MonitorContext>);

impl MonitorReadiness {
    pub(crate) fn set_runner_mode(&self, runner_mode: RunnerMode) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .runner_mode = runner_mode;
    }

    pub(crate) fn set_registry(&self, registry: &Arc<Registry>) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .registry = Some(Arc::downgrade(registry));
    }

    /// Python runner mode is exempt from the periodic monitor admission check.
    pub(crate) fn failed_steps(
        &self,
        failed: &[RecoverySlot],
        succeeded: BTreeSet<RecoverySlot>,
        mode: RunMode,
    ) -> Vec<&'static str> {
        let mut failed: Vec<_> = failed.iter().map(|slot| slot.name()).collect();
        let context = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // A Rust-mode lease without a recorded registry is not admittable.
        if context.runner_mode == RunnerMode::Rust
            && !context
                .registry
                .as_ref()
                .and_then(Weak::upgrade)
                .is_some_and(|registry| monitor_admittable(&registry, &succeeded, mode))
        {
            failed.push("periodic_monitor_not_admittable");
        }
        failed
    }
}
