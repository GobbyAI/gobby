//! Test-owned interfaces for step-state observations and isolated locking.

use gobby_core::postgres::connect_readwrite_without_grant;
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
                    "UPDATE agent_step_instances SET step_action_count = step_action_count + 1 WHERE session_id = $1::text::uuid",
                    &[&id],
                )
                .await
                .map_err(|error| error.to_string())?;
            Ok(())
        })
    }
}

/// Seed an ordinary step instance using the same migrated-schema fixture surface as session tests.
/// The caller supplies only the disposable database URL returned by the guarded harness.
pub fn seed_step_fixture(url: &str, session_id: Uuid) {
    let mut client = connect_readwrite_without_grant(url).expect("connect to isolated fixture DB");
    let user = Uuid::from_u128(43).to_string();
    let machine = Uuid::from_u128(44).to_string();
    let project = Uuid::from_u128(45).to_string();
    let instance = Uuid::from_u128(46).to_string();
    let session_id = session_id.to_string();
    client
        .execute(
            "INSERT INTO users (id, email, name, password_hash) VALUES ($1::text::uuid, 'step-fixture@example.test', 'Synthetic', 'synthetic')",
            &[&user],
        )
        .expect("seed synthetic user");
    client
        .execute(
            "INSERT INTO machines (id, hostname, owner_user_id) VALUES ($1::text::uuid, 'step-fixture', $2::text::uuid)",
            &[&machine, &user],
        )
        .expect("seed synthetic machine");
    client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1::text::uuid, 'step-fixture')",
            &[&project],
        )
        .expect("seed synthetic project");
    client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num) VALUES ($1::text::uuid, 'step-fixture', $2::text::uuid, 'codex', $3::text::uuid, 1)",
            &[&session_id, &machine, &project],
        )
        .expect("seed synthetic session");
    client
        .execute(
            "INSERT INTO agent_step_instances (id, session_id, agent_name, snapshot_json) VALUES ($1::text::uuid, $2::text::uuid, 'synthetic-fixture', '{}'::jsonb)",
            &[&instance, &session_id],
        )
        .expect("seed ordinary step instance");
}
