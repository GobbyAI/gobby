#[path = "support/step_state_fixtures.rs"]
pub mod step_state_fixtures;
mod support;

use std::time::Duration;

use serde_json::{Map, Value};
use step_state_fixtures::{
    Completeness, CompletenessDiagnostic, CompletenessOutcome, CompletionInput, CompletionOutcome,
    PathFacts, StateField, StepStateSubject, UpdateRefusal, subject,
};
use support::{fixture_pool, fixture_runtime, migrated_database};
use uuid::Uuid;

#[test]
fn unavailable_or_outside_path_facts_are_ineligible() {
    let engine = subject();
    assert!(!engine.path_eligible(PathFacts::Unavailable));
    assert!(!engine.path_eligible(PathFacts::Outside));
    assert!(engine.path_eligible(PathFacts::VerifiedInside));
}

#[test]
fn missing_binding_and_immutable_metadata_refuse_updates() {
    let engine = subject();
    assert_eq!(
        engine.update(false, StateField::Ordinary),
        Err(UpdateRefusal::MissingBinding)
    );
    assert_eq!(
        engine.update(true, StateField::ImmutableMetadata),
        Err(UpdateRefusal::ImmutableField)
    );
    assert_eq!(engine.update(true, StateField::Ordinary), Ok(()));
}

#[test]
fn passive_completion_is_scoped_and_consumed_once() {
    let engine = subject();
    let untouched = CompletionOutcome {
        observations_added: 0,
        dispatches: 0,
    };
    assert_eq!(
        engine.complete(CompletionInput {
            current_scope: false,
            already_observed: false,
        }),
        untouched
    );
    let first = engine.complete(CompletionInput {
        current_scope: true,
        already_observed: false,
    });
    assert_eq!(
        first,
        CompletionOutcome {
            observations_added: 1,
            dispatches: 0,
        }
    );
    assert_eq!(
        engine.complete(CompletionInput {
            current_scope: true,
            already_observed: first.observations_added == 1,
        }),
        untouched
    );
}

fn metadata(state: Value, reference: Option<Value>) -> Map<String, Value> {
    let mut data = Map::from_iter([("tool_output_completeness".to_owned(), state)]);
    if let Some(reference) = reference {
        data.insert("tool_output_reference".to_owned(), reference);
    }
    data
}

#[test]
fn absent_completeness_preserves_unknown() {
    assert_eq!(
        subject().completeness(&Map::new()),
        CompletenessOutcome {
            state: Completeness::Unknown,
            diagnostic: None,
        }
    );
}

#[test]
fn complete_and_incomplete_observations_are_distinct() {
    let engine = subject();
    assert_eq!(
        engine.completeness(&metadata(Value::from("complete"), None)),
        CompletenessOutcome {
            state: Completeness::Complete,
            diagnostic: None,
        }
    );
    assert_eq!(
        engine.completeness(&metadata(
            Value::from("incomplete"),
            Some(Value::from("observation-reference")),
        )),
        CompletenessOutcome {
            state: Completeness::Incomplete {
                opaque_reference: "observation-reference".to_owned(),
            },
            diagnostic: None,
        }
    );
}

#[test]
fn malformed_completeness_is_unknown_with_diagnostic() {
    assert_eq!(
        subject().completeness(&metadata(Value::from(17), None)),
        CompletenessOutcome {
            state: Completeness::Unknown,
            diagnostic: Some(CompletenessDiagnostic::InvalidMetadata),
        }
    );
}

#[test]
fn step_lock_contract_matches_storage_protocol() {
    let session_id = Uuid::from_u128(42);
    assert_eq!(
        subject().lock_contract(session_id),
        Some((875, vec![format!("agent_step_instance:{session_id}")]))
    );
}

#[test]
fn existing_storage_lock_serializes_fixture_update() {
    let Some(db) = migrated_database() else {
        return;
    };
    let pool = fixture_pool(db.url());
    let session_id = Uuid::from_u128(42);
    let id = session_id.to_string();
    let key = format!("agent_step_instance:{session_id}");
    let engine = subject();
    fixture_runtime().block_on(async {
        let holder = pool.get().await.expect("fixture lock holder");
        holder
            .execute(
                "CREATE TABLE step_lock_fixture (session_id text PRIMARY KEY, observations bigint NOT NULL)",
                &[],
            )
            .await
            .expect("create ordinary fixture table in isolated database");
        holder
            .execute(
                "INSERT INTO step_lock_fixture VALUES ($1, 0)",
                &[&id],
            )
            .await
            .expect("seed fixture row");
        holder
            .execute("SELECT pg_advisory_lock(hashtext($1))", &[&key])
            .await
            .expect("hold storage-protocol key");
        let write = engine.write_fixture(&pool, session_id);
        tokio::pin!(write);
        let wait_for_lock = async {
            let mut interval = tokio::time::interval(Duration::from_millis(20));
            loop {
                interval.tick().await;
                let waiting: i64 = holder
                    .query_one(
                        "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory' \
                         AND NOT granted AND objsubid = 1 \
                         AND ((classid::bigint << 32) | objid::bigint) = hashtext($1)::bigint \
                         AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
                        &[&key],
                    )
                    .await
                    .expect("observe only the fixture's lock key")
                    .get(0);
                if waiting > 0 {
                    return waiting;
                }
            }
        };
        let observation = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                completed = &mut write => (None, Some(completed)),
                waiting = wait_for_lock => (Some(waiting), None),
            }
        })
        .await;
        let before_release: i64 = holder
            .query_one(
                "SELECT observations FROM step_lock_fixture WHERE session_id = $1",
                &[&id],
            )
            .await
            .expect("read fixture before release")
            .get(0);
        holder
            .execute("SELECT pg_advisory_unlock(hashtext($1))", &[&key])
            .await
            .expect("release fixture lock");
        let (waiting, completed) = observation.expect("write either waits or completes within ten seconds");
        if let Some(completed) = completed {
            completed.expect("fixture write completes");
        } else {
            tokio::time::timeout(Duration::from_secs(10), &mut write)
                .await
                .expect("write completes after lock release")
                .expect("commit fixture update");
        }
        let after_release: i64 = holder
            .query_one(
                "SELECT observations FROM step_lock_fixture WHERE session_id = $1",
                &[&id],
            )
            .await
            .expect("read fixture after release")
            .get(0);
        assert_eq!(waiting, Some(1), "writer must wait on the exact key");
        assert_eq!(before_release, 0, "no update while holder owns the lock");
        assert_eq!(after_release, 1, "exactly one update after release");
    });
}
