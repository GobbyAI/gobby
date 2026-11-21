use std::sync::{Mutex, PoisonError};

use super::{StepOutcome, record};
use crate::family::StartupRecorder;

/// Keeps every `(family, step, outcome)` it is handed, in arrival order.
#[derive(Default)]
struct Recording(Mutex<Vec<(String, String, String)>>);

impl StartupRecorder for Recording {
    fn record_step(&self, family: &str, step: &str, outcome: &str) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).push((
            family.to_owned(),
            step.to_owned(),
            outcome.to_owned(),
        ));
    }
}

#[test]
fn record_forwards_the_outcome_text() {
    let recorder = Recording::default();
    record(&recorder, "family-a", "step one", StepOutcome::Completed);
    record(&recorder, "family-b", "step two", StepOutcome::Scheduled);
    record(&recorder, "family-a", "step three", StepOutcome::Failed);

    let recorded = recorder
        .0
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    let expected = [
        ("family-a", "step one", "completed"),
        ("family-b", "step two", "scheduled"),
        ("family-a", "step three", "failed"),
    ]
    .map(|(family, step, outcome)| (family.to_owned(), step.to_owned(), outcome.to_owned()));
    assert_eq!(
        recorded, expected,
        "each call reaches the recorder once, unchanged, with its outcome's text"
    );
}
