use gobby_agents::watchdog_recovery::provider::{ProviderAction, ProviderObservation};
use gobby_agents::watchdog_recovery::{Action, Applied, Observation};
use gobby_sessions::step_instances::StoredStepPolicy;
use uuid::Uuid;

#[derive(Clone, Copy)]
enum Pane {
    Unknown,
    Idle,
    ContextFull,
}

#[derive(Clone, Copy)]
enum IdleRetry {
    Due,
    Exhausted,
}

#[derive(Clone, Copy)]
struct WorkBinding<'a> {
    run_task_id: Option<Uuid>,
    claimed_tasks: &'a [Uuid],
    step: Option<&'a StoredStepPolicy>,
}

struct ObservationSet<'a> {
    enabled: bool,
    coordination_wait: bool,
    pane: Pane,
    interactive_idle_ttl_expired: bool,
    recent: bool,
    live_transcript: bool,
    queued_prompt: bool,
    idle_retry: IdleRetry,
    completed: Option<Observation<'a>>,
    work_binding: Option<WorkBinding<'a>>,
    provider: ProviderObservation<'a>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Effect {
    CompletedTurn(Action),
    Provider(ProviderAction),
    ContextFull,
    IdleReprompt,
    IdleExhausted,
}

struct Watchdog;

impl Watchdog {
    fn new() -> Self {
        Self
    }

    // Tests-first entry point. The live worker slot remains the sole scheduler owner.
    async fn check(
        &mut self,
        observation: ObservationSet<'_>,
        _apply: impl AsyncFnMut(Effect) -> Applied,
    ) -> Option<Effect> {
        let ObservationSet {
            enabled: _,
            coordination_wait: _,
            pane: _,
            interactive_idle_ttl_expired: _,
            recent: _,
            live_transcript: _,
            queued_prompt: _,
            idle_retry: _,
            completed: _,
            work_binding,
            provider: _,
        } = observation;
        if let Some(binding) = work_binding {
            let _ = (binding.run_task_id, binding.claimed_tasks, binding.step);
        }
        None
    }
}

mod tests;
