//! Dormant idle-scan arbitration. The scheduler does not call this owner yet.

use gobby_agents::runs::RunStatus;
use gobby_agents::watchdog_recovery::provider::{
    ProviderAction, ProviderObservation, ProviderRecovery, Seat, SpawnedCapacityRetry,
    verified_terminal_action,
};
use gobby_agents::watchdog_recovery::{
    Action, Applied, CompletedTurnRecovery, Observation, allows_composer,
};
use gobby_sessions::step_instances::StoredStepPolicy;
use uuid::Uuid;

#[derive(Clone, Copy)]
pub enum Pane {
    Unknown,
    Idle,
    Active,
    ContextFull,
}

#[derive(Clone, Copy)]
pub enum IdleRetry {
    Due,
    Exhausted,
}

#[derive(Clone, Copy)]
pub struct WorkBinding<'a> {
    pub run_task_id: Option<Uuid>,
    pub claimed_tasks: &'a [Uuid],
    pub step: Option<&'a StoredStepPolicy>,
}

pub struct ObservationSet<'a> {
    pub enabled: bool,
    pub coordination_wait: bool,
    pub pane: Pane,
    pub interactive_idle_ttl_expired: bool,
    pub recent: bool,
    pub live_transcript: bool,
    pub queued_prompt: bool,
    pub idle_retry: IdleRetry,
    pub completed: Option<Observation<'a>>,
    /// None means a lookup failed. An empty binding is a successful lookup.
    pub work_binding: Option<WorkBinding<'a>>,
    pub provider: ProviderObservation<'a>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Effect {
    CompletedTurn(Action),
    Provider(ProviderAction),
    ContextFull,
    IdleReprompt,
    IdleComplete,
    IdleExhausted,
}

#[derive(Default)]
pub struct Watchdog {
    completed: CompletedTurnRecovery,
    provider: ProviderRecovery,
}

impl Watchdog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Dispatch at most one idle recovery path. The caller owns current effect eligibility.
    pub async fn check(
        &mut self,
        observation: ObservationSet<'_>,
        apply: impl AsyncFnMut(Effect) -> Applied,
    ) -> Option<Effect> {
        self.check_with_submit(observation, None, async |_| false, apply)
            .await
    }

    /// Let the local spawned writer admit a capacity retry after it is selected.
    pub async fn check_with_submit(
        &mut self,
        mut observation: ObservationSet<'_>,
        spawned: Option<&SpawnedCapacityRetry<'_>>,
        mut still_eligible: impl AsyncFnMut(Effect) -> bool,
        mut apply: impl AsyncFnMut(Effect) -> Applied,
    ) -> Option<Effect> {
        if !observation.enabled
            || matches!(observation.provider.seat, Seat::Spawned { status } if status != RunStatus::Running)
        {
            *self = Self::default();
            return None;
        }
        let binding = observation.work_binding.and_then(binding_policy);
        observation.provider.work_finished &= binding.is_some();
        observation.provider.snapshot = observation.provider.snapshot.filter(|snapshot| {
            snapshot.verified_for(observation.provider.source, observation.provider.transcript)
        });
        let terminal = verified_terminal_action(&observation.provider);
        let quota = observation.provider.source == "codex"
            && observation
                .provider
                .snapshot
                .and_then(|snapshot| snapshot.current_provider_error())
                .is_some_and(|error| error.reason() == "usage_limit_exceeded");
        if quota && let Some(action) = terminal {
            return dispatch(&mut apply, Effect::Provider(action)).await;
        }
        if observation.coordination_wait {
            *self = Self::default();
            return None;
        }
        if observation.provider.parked || observation.provider.focused {
            return None;
        }
        if let Some(action) = terminal {
            return dispatch(&mut apply, Effect::Provider(action)).await;
        }
        if observation.recent && observation.provider.source != "codex" {
            return None;
        }
        match observation.pane {
            Pane::Unknown => return None,
            Pane::ContextFull => return dispatch(&mut apply, Effect::ContextFull).await,
            Pane::Active | Pane::Idle => {}
        }
        if observation.provider.live_turn {
            return None;
        }
        let capacity = observation.provider.pane_capacity
            && observation.provider.source == "codex"
            && observation
                .provider
                .snapshot
                .is_some_and(|snapshot| snapshot.conclusive_capacity());
        if capacity {
            return self
                .provider
                .recover_with_submit(
                    observation.provider,
                    spawned,
                    async |action| still_eligible(Effect::Provider(action)).await,
                    async |action| apply(Effect::Provider(action)).await,
                )
                .await
                .map(Effect::Provider);
        }
        if matches!(observation.pane, Pane::Active)
            && (observation.recent
                || !observation.provider.stale
                || matches!(observation.idle_retry, IdleRetry::Exhausted))
        {
            return None;
        }
        if matches!(observation.provider.seat, Seat::Interactive)
            && !observation.interactive_idle_ttl_expired
        {
            *self = Self::default();
            return None;
        }
        if observation.live_transcript || observation.recent {
            return None;
        }
        if matches!(observation.idle_retry, IdleRetry::Exhausted) {
            if observation.queued_prompt || !can_reprompt(&observation.provider) {
                return None;
            }
            let effect = if observation.provider.work_finished {
                Effect::IdleComplete
            } else {
                Effect::IdleExhausted
            };
            return dispatch(&mut apply, effect).await;
        }
        if let Some(completed) = observation.completed {
            let fingerprint = binding.as_ref().map(|policy| policy.2.as_str());
            let completed = Observation {
                workflow_fingerprint: fingerprint,
                work_finished: completed.work_finished && binding.is_some(),
                task_or_workflow_bound: binding.as_ref().is_none_or(|policy| policy.0),
                requires_gobby_mcp: binding.as_ref().is_some_and(|policy| policy.1),
                ..completed
            };
            return self
                .completed
                .recover(completed, async |action| {
                    apply(Effect::CompletedTurn(action)).await
                })
                .await
                .map(Effect::CompletedTurn);
        }
        if !can_reprompt(&observation.provider) {
            return None;
        }
        let mut selected = false;
        let effect = self
            .provider
            .recover(observation.provider, async |action| {
                selected = true;
                apply(Effect::Provider(action)).await
            })
            .await;
        if selected {
            return effect.map(Effect::Provider);
        }
        dispatch(&mut apply, Effect::IdleReprompt).await
    }
}

fn can_reprompt(provider: &ProviderObservation<'_>) -> bool {
    provider
        .composer
        .is_some_and(|composer| allows_composer(composer, false))
}

fn binding_policy(binding: WorkBinding<'_>) -> Option<(bool, bool, String)> {
    let bound = binding.run_task_id.is_some()
        || !binding.claimed_tasks.is_empty()
        || binding.step.is_some();
    let (requires_mcp, fingerprint) = match binding.step {
        None => (binding.run_task_id.is_none(), String::new()),
        Some(step) => (
            step.watchdog_requires_gobby_mcp()?,
            format!(
                "{}:{:?}:{:?}",
                step.id, step.current_step, step.step_entered_at
            ),
        ),
    };
    Some((bound, requires_mcp, fingerprint))
}

async fn dispatch(
    apply: &mut impl AsyncFnMut(Effect) -> Applied,
    effect: Effect,
) -> Option<Effect> {
    (apply(effect).await == Applied::Acknowledged).then_some(effect)
}

#[cfg(test)]
mod tests;
