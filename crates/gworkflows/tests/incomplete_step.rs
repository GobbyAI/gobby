//! The step workflow an ending session leaves unfinished
//! (`src/gobby/workflows/step_context.py:120-178`).

#[path = "support/step_state_fixtures.rs"]
pub mod step_state_fixtures;
mod support;

use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::engine::incomplete_step::{IncompleteStepWorkflow, incomplete_step};
use gobby_workflows::engine::tool_class::ToolClassPolicy;
use serde_json::{Map, Value, json};
use step_state_fixtures::seed_step_fixture;
use support::{fixture_pool, fixture_runtime, migrated_database};
use uuid::Uuid;

const SESSION: Uuid = Uuid::from_u128(42);
/// The agent name `seed_step_fixture` stores.
const AGENT: &str = "synthetic-fixture";

type Read = Result<Option<IncompleteStepWorkflow>, DriverError>;

fn with_seat(test: impl AsyncFnOnce(Pool)) {
    let db = migrated_database().expect("DATABASE_URL names the isolated test hub");
    seed_step_fixture(db.url(), SESSION);
    let pool = fixture_pool(db.url());
    fixture_runtime().block_on(test(pool));
}

async fn store(pool: &Pool, enabled: bool, variables: Value, snapshot: Value) {
    pool.get()
        .await
        .expect("fixture client")
        .execute(
            "UPDATE agent_step_instances SET enabled = $1, current_step = 'polish',
                 variables = $2::text::jsonb, snapshot_json = $3::text::jsonb
             WHERE session_id = $4::text::uuid",
            &[
                &enabled,
                &variables.to_string(),
                &snapshot.to_string(),
                &SESSION.to_string(),
            ],
        )
        .await
        .expect("store the step instance");
}

async fn read(pool: &Pool, session: Value) -> Read {
    let Value::Object(session) = session else {
        panic!("session variables are an object");
    };
    let read: Result<Read, TransactionError> = pool
        .transaction(None, async |txn| {
            Ok(incomplete_step(txn, SESSION, &session, &ToolClassPolicy::default()).await)
        })
        .await;
    read.expect("the read's transaction commits")
}

fn exits_when(condition: &str) -> Value {
    json!({"steps": [{"name": "polish"}], "exit_condition": condition})
}

fn incomplete(condition: Option<&str>) -> IncompleteStepWorkflow {
    IncompleteStepWorkflow {
        workflow_name: AGENT.to_owned(),
        current_step: Some("polish".to_owned()),
        exit_condition: condition.map(str::to_owned),
        eval_error: None,
    }
}

#[test]
fn an_unmet_exit_is_incomplete_and_a_met_one_is_not() {
    with_seat(async |pool| {
        let condition = "current_step == 'polish' and vars.done and variables.hue == 'blue'";
        store(&pool, true, json!({"done": false}), exits_when(condition)).await;
        assert_eq!(
            read(&pool, json!({"done": true, "hue": "blue"})).await,
            Ok(Some(incomplete(Some(condition)))),
            "the instance's variables win over the session's"
        );
        store(&pool, true, json!({"done": true}), exits_when(condition)).await;
        assert_eq!(read(&pool, json!({"hue": "blue"})).await, Ok(None));
    });
}

#[test]
fn a_workflow_without_an_exit_ends_only_when_marked_complete() {
    with_seat(async |pool| {
        let endless = json!({"steps": [{"name": "polish"}]});
        store(&pool, true, json!({}), endless.clone()).await;
        assert_eq!(
            read(&pool, json!({"step_workflow_complete": "yes"})).await,
            Ok(Some(incomplete(None))),
            "only true marks it"
        );
        assert_eq!(
            read(&pool, json!({"step_workflow_complete": true})).await,
            Ok(None)
        );
        store(&pool, false, json!({}), endless).await;
        assert_eq!(read(&pool, Value::Object(Map::new())).await, Ok(None));
    });
}

/// The run is failed with the reason, so an exit that cannot be judged is never a completion.
#[test]
fn an_exit_that_cannot_be_evaluated_is_incomplete_with_its_error() {
    with_seat(async |pool| {
        for condition in ["missing_name == 1", "vars.count < 'two'", "current_step =="] {
            store(&pool, true, json!({"count": 1}), exits_when(condition)).await;
            let found = read(&pool, json!({}))
                .await
                .expect(condition)
                .expect(condition);
            assert!(
                found
                    .eval_error
                    .as_ref()
                    .is_some_and(|error| !error.is_empty()),
                "{condition}"
            );
            assert_eq!(
                IncompleteStepWorkflow {
                    eval_error: None,
                    ..found
                },
                incomplete(Some(condition))
            );
        }
    });
}

#[test]
fn a_snapshot_that_does_not_validate_is_an_error() {
    with_seat(async |pool| {
        store(&pool, true, json!({}), json!({"steps": 7})).await;
        assert_eq!(
            read(&pool, json!({})).await,
            Err(DriverError::InputUnavailable)
        );
    });
}
