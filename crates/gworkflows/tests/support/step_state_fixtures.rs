//! Test-owned interfaces for step-state observations and isolated locking.

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathFacts {
    VerifiedInside,
    Outside,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateField {
    Ordinary,
    ImmutableMetadata,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateRefusal {
    MissingBinding,
    ImmutableField,
}

#[derive(Debug, Clone, Copy)]
pub struct CompletionInput {
    pub current_scope: bool,
    pub already_observed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompletionOutcome {
    pub observations_added: usize,
    pub dispatches: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Completeness {
    Unknown,
    Complete,
    Incomplete { opaque_reference: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletenessDiagnostic {
    InvalidMetadata,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletenessOutcome {
    pub state: Completeness,
    pub diagnostic: Option<CompletenessDiagnostic>,
}

pub trait StepStateSubject {
    fn path_eligible(&self, facts: PathFacts) -> bool;
    fn update(&self, bound: bool, field: StateField) -> Result<(), UpdateRefusal>;
    fn complete(&self, input: CompletionInput) -> CompletionOutcome;
    fn completeness(&self, data: &Map<String, Value>) -> CompletenessOutcome;
    fn lock_contract(&self, session_id: Uuid) -> Option<(i32, Vec<String>)>;
    fn write_fixture<'a>(
        &'a self,
        pool: &'a Pool,
        session_id: Uuid,
    ) -> BoxFut<'a, Result<(), String>>;
}

pub fn subject() -> impl StepStateSubject {
    UncheckedStepState
}

/// The behavior-free baseline neither validates the observation nor takes a mutation lock.
struct UncheckedStepState;

impl StepStateSubject for UncheckedStepState {
    fn path_eligible(&self, _facts: PathFacts) -> bool {
        true
    }

    fn update(&self, _bound: bool, _field: StateField) -> Result<(), UpdateRefusal> {
        Ok(())
    }

    fn complete(&self, _input: CompletionInput) -> CompletionOutcome {
        CompletionOutcome {
            observations_added: 1,
            dispatches: 0,
        }
    }

    fn completeness(&self, _data: &Map<String, Value>) -> CompletenessOutcome {
        CompletenessOutcome {
            state: Completeness::Unknown,
            diagnostic: None,
        }
    }

    fn lock_contract(&self, _session_id: Uuid) -> Option<(i32, Vec<String>)> {
        None
    }

    fn write_fixture<'a>(
        &'a self,
        pool: &'a Pool,
        session_id: Uuid,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let id = session_id.to_string();
            pool.get()
                .await
                .map_err(|error| error.to_string())?
                .execute(
                    "UPDATE step_lock_fixture SET observations = observations + 1 WHERE session_id = $1",
                    &[&id],
                )
                .await
                .map_err(|error| error.to_string())?;
            Ok(())
        })
    }
}
