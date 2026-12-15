use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_workflows::engine::observers::{HubObserverReads, ObserverRead};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{fixture_pool, fixture_runtime, migrated_database, seed_step_fixture};

const SESSION: Uuid = Uuid::from_u128(260);

async fn seed(pool: &Pool) {
    let client = pool.get().await.expect("fixture client");
    client
        .execute(
            "INSERT INTO session_variable_defaults
                 (id, project_id, name, enabled, default_value, source)
             VALUES
                 ('00000000-0000-0000-0000-000000000261', NULL,
                  'fixture_precedence', TRUE, '1', 'installed'),
                 ('00000000-0000-0000-0000-000000000262',
                  (SELECT project_id FROM sessions WHERE id = $1),
                  'fixture_precedence', TRUE, '2', 'project'),
                 ('00000000-0000-0000-0000-000000000263', NULL,
                  'fixture_override', TRUE, '3', 'installed')",
            &[&SESSION],
        )
        .await
        .expect("seed global and project defaults");
    client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[
                &SESSION,
                &json!({"fixture_override": null, "fixture_unrelated": true}),
            ],
        )
        .await
        .expect("seed stored variables");
}

async fn stored(pool: &Pool) -> Value {
    pool.get()
        .await
        .expect("fixture client")
        .query_one(
            "SELECT variables FROM session_variables WHERE session_id = $1",
            &[&SESSION],
        )
        .await
        .expect("read stored variables")
        .get(0)
}

fn object(value: Value) -> Map<String, Value> {
    serde_json::from_value(value).expect("fixture object")
}

#[test]
fn isolated_observer_variables_layer_only_requested_keys() {
    let Some(db) = migrated_database() else {
        return;
    };
    seed_step_fixture(db.url(), SESSION);
    let pool = Arc::new(fixture_pool(db.url()));
    let reads = HubObserverReads::new(pool.clone());
    fixture_runtime().block_on(async {
        seed(&pool).await;
        assert_eq!(
            reads
                .variable_subset(
                    SESSION,
                    &["fixture_precedence", "fixture_override", "fixture_absent"],
                )
                .await,
            ObserverRead::Available(object(json!({
                "fixture_precedence": 2,
                "fixture_override": null,
            })))
        );
    });
}

#[test]
fn isolated_observer_variables_mutate_stored_keys_only_when_changed() {
    let Some(db) = migrated_database() else {
        return;
    };
    seed_step_fixture(db.url(), SESSION);
    let pool = Arc::new(fixture_pool(db.url()));
    let reads = HubObserverReads::new(pool.clone());
    fixture_runtime().block_on(async {
        seed(&pool).await;
        let keys = ["fixture_precedence", "fixture_override"];
        let mut before = Map::new();
        let unchanged = reads
            .mutate_variables(
                SESSION,
                &keys,
                Box::new(|variables| {
                    before = variables.clone();
                    variables.clear();
                    false
                }),
            )
            .await;
        assert_eq!(
            (unchanged, before, stored(&pool).await),
            (
                ObserverRead::Available(()),
                object(json!({"fixture_override": null})),
                json!({"fixture_override": null, "fixture_unrelated": true}),
            )
        );

        let updated = reads
            .mutate_variables(
                SESSION,
                &keys,
                Box::new(|variables| {
                    variables.remove("fixture_override");
                    variables.insert("fixture_precedence".into(), json!(4));
                    true
                }),
            )
            .await;
        assert_eq!(
            (updated, stored(&pool).await),
            (
                ObserverRead::Available(()),
                json!({"fixture_precedence": 4, "fixture_unrelated": true}),
            )
        );
    });
}

#[test]
fn isolated_observer_variables_refuse_undeclared_changes_atomically() {
    let Some(db) = migrated_database() else {
        return;
    };
    seed_step_fixture(db.url(), SESSION);
    let pool = Arc::new(fixture_pool(db.url()));
    let reads = HubObserverReads::new(pool.clone());
    fixture_runtime().block_on(async {
        seed(&pool).await;
        let mut attempted = false;
        let refusal = reads
            .mutate_variables(
                SESSION,
                &["fixture_override"],
                Box::new(|variables| {
                    attempted = true;
                    variables.insert("fixture_override".into(), json!(4));
                    variables.insert("fixture_undeclared".into(), json!(5));
                    true
                }),
            )
            .await;
        assert_eq!(
            (attempted, refusal, stored(&pool).await),
            (
                true,
                ObserverRead::Unavailable,
                json!({"fixture_override": null, "fixture_unrelated": true}),
            )
        );
    });
}
