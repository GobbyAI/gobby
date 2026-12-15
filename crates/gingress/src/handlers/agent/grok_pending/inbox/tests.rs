use std::time::Duration;

use super::{
    PendingInboxDecision, ScopedPendingInboxDecision, classify_pending_delivery,
    decide_pending_inbox_for_session_in_scope, requeue_current,
};
use crate::handlers::agent::grok_pending::state::{BRIEFING_VARIABLE, DELIVERY_VARIABLE};
use gobby_core::{
    postgres::connect_readwrite_without_grant,
    postgres_pool::{Pool, PoolSettings},
    schema::{SchemaRunner, schema_identity},
};
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_test_support::{
    database::start_migrated_run_database,
    hub_guard::{GuardMode, check_test_hub, database_url_for_tests},
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

const ENVELOPE: &str = "selected";

fn component(id: &str, text: &str) -> Value {
    json!({"id": id, "text": text, "message_ids": []})
}

fn delivery(envelope: &str, components: Vec<Value>) -> Value {
    json!({"envelope_id": envelope, "components": components})
}

fn variables() -> Map<String, Value> {
    Map::from_iter([
        (
            DELIVERY_VARIABLE.to_owned(),
            delivery(ENVELOPE, vec![component("claimed", "first")]),
        ),
        (
            BRIEFING_VARIABLE.to_owned(),
            json!([component("queued", "later")]),
        ),
        ("unrelated".to_owned(), json!({"keep": true})),
    ])
}

#[test]
fn grok_pending_inbox_scope_change_preserves_the_expired_carrier() -> anyhow::Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|key| std::env::var(key).ok(), None)?;
    anyhow::ensure!(
        guard.mode == GuardMode::TestHub,
        "use the isolated test hub"
    );
    let identity = schema_identity();
    let database = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let session_id = Uuid::new_v4();
    let user_id = Uuid::new_v4();
    let scope = HookMutationScope {
        machine_id: Uuid::new_v4(),
        project_id: Uuid::new_v4(),
    };
    let other_machine = Uuid::new_v4();
    let other_project = Uuid::new_v4();
    let payload = Value::Object(variables()).to_string();
    let mut seed = connect_readwrite_without_grant(database.url())?;
    seed.execute(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1, 'grok-inbox@example.invalid', 'Fixture', 'unused')",
        &[&user_id],
    )?;
    seed.execute(
        "INSERT INTO machines (id, owner_user_id) VALUES ($1, $3), ($2, $3)",
        &[&scope.machine_id, &other_machine, &user_id],
    )?;
    seed.execute(
        "INSERT INTO projects (id, name) VALUES ($1, 'inbox-origin'), ($2, 'inbox-destination')",
        &[&scope.project_id, &other_project],
    )?;
    seed.execute(
        "INSERT INTO sessions (id, external_id, machine_id, project_id, source, status, seq_num)
         VALUES ($1, 'grok-inbox-fixture', $2, $3, 'grok', 'active', 1)",
        &[&session_id, &scope.machine_id, &scope.project_id],
    )?;
    seed.execute(
        "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2::text::jsonb)",
        &[&session_id, &payload],
    )?;
    drop(seed);

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 2,
                    application_name: "gobby-gdaemon-grok-inbox-scope-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?;
            let before = stored_payload(&pool, session_id).await?;
            let missing =
                decide_pending_inbox_for_session_in_scope(&pool, session_id, scope, "absent", 3600.0)
                    .await?;
            assert_eq!(missing, ScopedPendingInboxDecision::MissingCarrier);
            let young =
                decide_pending_inbox_for_session_in_scope(&pool, session_id, scope, ENVELOPE, 3599.999)
                    .await?;
            assert_eq!(
                young,
                ScopedPendingInboxDecision::Decision(PendingInboxDecision::Retain)
            );
            assert_eq!(stored_payload(&pool, session_id).await?, before);
            let expired =
                decide_pending_inbox_for_session_in_scope(&pool, session_id, scope, ENVELOPE, 3600.0)
                    .await?;
            assert_eq!(
                expired,
                ScopedPendingInboxDecision::Decision(PendingInboxDecision::Requeued)
            );
            assert_eq!(
                serde_json::from_str::<Value>(&stored_payload(&pool, session_id).await?)?,
                json!({
                    (BRIEFING_VARIABLE): [component("claimed", "first"), component("queued", "later")],
                    "unrelated": {"keep": true}
                }),
            );

            for (field, machine, project) in [
                ("machine", other_machine, scope.project_id),
                ("project", scope.machine_id, other_project),
            ] {
                pool.transaction(None, async |tx| {
                    tx.execute(
                        "UPDATE sessions SET machine_id = $2, project_id = $3 WHERE id = $1",
                        &[&session_id, &machine, &project],
                    )
                    .await?;
                    tx.execute(
                        "UPDATE session_variables SET variables = $2::text::jsonb WHERE session_id = $1",
                        &[&session_id, &before],
                    )
                    .await?;
                    Ok::<_, gobby_core::postgres_pool::TransactionError>(())
                })
                .await?;
                let result = decide_pending_inbox_for_session_in_scope(
                    &pool, session_id, scope, ENVELOPE, 3600.0,
                )
                .await?;
                let after = stored_payload(&pool, session_id).await?;
                assert_eq!(
                    (result, after.as_str()),
                    (ScopedPendingInboxDecision::ScopeChanged, before.as_str()),
                    "{field} changed before replay"
                );
            }
            Ok(())
        })
}

async fn stored_payload(pool: &Pool, session_id: Uuid) -> anyhow::Result<String> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT variables::text FROM session_variables WHERE session_id = $1",
            &[&session_id],
        )
        .await?
        .try_get(0)?)
}

#[test]
fn grok_pending_inbox_young_match_is_retained() {
    let state = variables();
    let original = state.clone();
    for age in [0.0, 3599.999] {
        assert_eq!(
            classify_pending_delivery(state.get(DELIVERY_VARIABLE), ENVELOPE, age).unwrap(),
            Some(PendingInboxDecision::Retain)
        );
    }
    assert_eq!(state, original);
}

#[test]
fn grok_pending_inbox_boundary_and_older_select_requeue() {
    let state = variables();
    for age in [3600.0, 3601.0] {
        assert_eq!(
            classify_pending_delivery(state.get(DELIVERY_VARIABLE), ENVELOPE, age).unwrap(),
            Some(PendingInboxDecision::Requeued)
        );
        assert_eq!(
            classify_pending_delivery(state.get(DELIVERY_VARIABLE), "different", age).unwrap(),
            None
        );
        assert_eq!(
            classify_pending_delivery(None, ENVELOPE, age).unwrap(),
            None
        );
    }
}

#[test]
fn grok_pending_inbox_expired_requeues_losslessly_in_source_order() {
    let mut state = variables();
    let claimed = component("claimed", "first");
    let page = component("page:6:origin:1:2", "piece");
    let queued = component("queued", "later");
    let origin = component("origin", "whole");
    state.insert(
        DELIVERY_VARIABLE.to_owned(),
        delivery(ENVELOPE, vec![claimed.clone(), page.clone()]),
    );
    state.insert(
        BRIEFING_VARIABLE.to_owned(),
        json!([component("claimed", "discard"), queued, origin, queued]),
    );
    let (result, changed) = requeue_current(&mut state, ENVELOPE);
    assert_eq!(result.unwrap(), Some(PendingInboxDecision::Requeued));
    assert!(changed);
    assert_eq!(
        state[BRIEFING_VARIABLE],
        json!([claimed, page, queued, origin, queued])
    );
    assert!(!state.contains_key(DELIVERY_VARIABLE));
    assert_eq!(state["unrelated"], json!({"keep": true}));
}

#[test]
fn grok_pending_inbox_stale_read_does_not_write_replaced_delivery() {
    let snapshot = variables();
    assert_eq!(
        classify_pending_delivery(snapshot.get(DELIVERY_VARIABLE), ENVELOPE, 3600.0).unwrap(),
        Some(PendingInboxDecision::Requeued)
    );
    for current in [
        None,
        Some(delivery("replacement", vec![component("new", "new")])),
    ] {
        let mut state = snapshot.clone();
        if let Some(current) = current {
            state.insert(DELIVERY_VARIABLE.to_owned(), current);
        } else {
            state.remove(DELIVERY_VARIABLE);
        }
        let original = state.clone();
        let (result, changed) = requeue_current(&mut state, ENVELOPE);
        assert_eq!(result.unwrap(), None);
        assert!(!changed);
        assert_eq!(state, original);
    }
}

#[test]
fn grok_pending_inbox_preserves_component_metadata_and_scoped_state() {
    let legacy = json!({"id": "legacy", "text": "legacy"});
    let structured = json!({
        "id": "structured", "text": "part", "message_ids": ["message"],
        "parts": [["context", "part"]], "staged_effects": {"flag": true}
    });
    let mut state = variables();
    state.insert(
        DELIVERY_VARIABLE.to_owned(),
        delivery(ENVELOPE, vec![legacy, structured.clone()]),
    );
    state.insert(
        "grok_pending_turn_context".to_owned(),
        json!([{"keep": true}]),
    );
    state.remove(BRIEFING_VARIABLE);
    let (result, changed) = requeue_current(&mut state, ENVELOPE);
    assert_eq!(result.unwrap(), Some(PendingInboxDecision::Requeued));
    assert!(changed);
    assert_eq!(
        state[BRIEFING_VARIABLE],
        json!([component("legacy", "legacy"), structured])
    );
    assert_eq!(state["grok_pending_turn_context"], json!([{"keep": true}]));
    assert!(!state.contains_key(DELIVERY_VARIABLE));
}

#[test]
fn grok_pending_inbox_absent_or_mismatched_delivery_leaves_state_unchanged() {
    let mut absent = variables();
    absent.remove(DELIVERY_VARIABLE);
    for mut state in [absent, variables()] {
        let original = state.clone();
        let (result, changed) = requeue_current(&mut state, "different");
        assert_eq!(result.unwrap(), None);
        assert!(!changed);
        assert_eq!(state, original);
    }
}
