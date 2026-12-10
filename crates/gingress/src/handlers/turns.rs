//! Pure projection of resolved observation evidence into the AG-3 owner model.

use gobby_agents::turn::TurnEvidence;
use gobby_workflows::event::HookEvent;

/// The observation could not be represented in the owner model.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TurnEvidenceProjectionError;

/// Produce evidence without routing events or invoking the reducer.
pub fn project_turn_evidence(_: &HookEvent) -> Result<TurnEvidence, TurnEvidenceProjectionError> {
    Err(TurnEvidenceProjectionError)
}

#[cfg(test)]
mod tests;
