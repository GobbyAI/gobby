use gobby_agents::activation::ActivationOutcome;
use serde_json::Map;

use super::answer;
use crate::hook_activation_reconcile::SessionStartActivation;

/// An applied activation settles the body, which then rereads the session.
#[test]
fn applied_outcome_reads_as_applied() {
    let outcome = ActivationOutcome::Applied {
        variables: Map::new(),
        cleared_panes: Vec::new(),
    };
    assert_eq!(answer(Some(outcome)), SessionStartActivation::Applied);
}

/// A held activation is retryable: the body writes no identity fallback and no markers.
#[test]
fn held_outcome_reads_as_held() {
    let outcome = ActivationOutcome::Held {
        status: "definition_unavailable",
        current: None,
    };
    assert_eq!(answer(Some(outcome)), SessionStartActivation::Held);
}

/// No outcome means durable state names no identity (the configured default is "none"), so
/// the body may write the default fallback.
#[test]
fn no_outcome_reads_as_unbound() {
    assert_eq!(answer(None), SessionStartActivation::Unbound);
}
