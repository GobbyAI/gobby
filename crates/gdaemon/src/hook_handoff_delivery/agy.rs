//! Attempt-bound observation for the dormant native AGY delivery path.

use gobby_core::route_family::BoxFut;

use super::boundary::BoundaryBinding;

/// A trusted observation made after the armed bare command.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Boundary,
    EmptyConversation,
    Cancelled,
    MissingBoundary,
}

pub struct Observation {
    pub binding: BoundaryBinding,
    pub attempt_id: String,
    pub outcome: Outcome,
}

/// No AGY build has qualified yet. The D75 owner can create this observer once
/// a recording establishes the source and binding for an exact CLI version.
/// Bind before submit, using provider-written evidence if it is attributable.
pub struct Observer {
    observation: BoxFut<'static, Observation>,
}

impl Observer {
    #[cfg(test)]
    pub fn fixture(observation: BoxFut<'static, Observation>) -> Self {
        Self { observation }
    }

    pub(super) async fn observe(self, expected: &BoundaryBinding, attempt: &str) -> Outcome {
        let observation = self.observation.await;
        let actual = observation.binding;
        if observation.attempt_id == attempt
            && actual.session_id == expected.session_id
            && actual.machine_id == expected.machine_id
            && actual.project_id == expected.project_id
            && actual.source == "agy"
            && actual.external_id == expected.external_id
            && actual.process == expected.process
        {
            observation.outcome
        } else {
            Outcome::MissingBoundary
        }
    }
}

pub(super) fn is_bound(binding: &BoundaryBinding) -> bool {
    !binding.external_id.is_empty()
        && binding.process.as_ref().is_some_and(|process| {
            !process.terminal_id.is_nil()
                && process.pid > 0
                && process.started_at.is_finite()
                && process.started_at > 0.0
        })
}
