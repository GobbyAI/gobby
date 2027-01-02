//! The variable defaults a rule pass reads (state_manager.py:147-159): under the stored values,
//! enabled ones only, and also for a session whose activation never stored any.

use std::sync::Arc;

use gobby_workflows::engine::{
    driver::RuleDriver,
    native_driver::{DriverStore, HubDriverStore},
    tool_class::ToolClassPolicy,
};
use gobby_workflows::event::{HookDecision, HookEventType, SessionSource};
use serde_json::{Value, json};
use uuid::Uuid;

use super::driver_cases::{Admission, Probe, event, input, subject_with_store};
use super::{
    before_tool_pass, block_rule, fixture_pool, fixture_runtime, migrated_database,
    seed_step_fixture,
};

const SESSION: Uuid = Uuid::from_u128(270);
const STRICT: &str = "fixture_strict";
const MARKER: &str = "_variable_defaults_loaded";

/// RED: a pass reads the stored row alone, so a session with nothing stored skips the rule.
#[test]
fn isolated_a_rule_pass_reads_the_defaults_under_the_stored_values() {
    let Some(db) = migrated_database() else {
        return;
    };
    seed_step_fixture(db.url(), SESSION);
    let pool = fixture_pool(db.url());
    let driver = subject_with_store(
        vec![block_rule(
            1,
            "fixture-needs-default",
            Some("variables.get('fixture_strict')"),
            None,
            "Fixture decline",
        )],
        Arc::new(Probe::default()),
        Arc::new(before_tool_pass()),
        HubDriverStore::new(&pool),
    );
    fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        client
            .batch_execute("RESET ROLE")
            .await
            .expect("seed as the database owner");
        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        let other = json!({"fixture_other": 1});
        let off = json!({STRICT: false});
        let no_object = json!([]);
        for (case, enabled, stored, decision) in [
            ("nothing stored", true, None, HookDecision::Block),
            (
                "another key stored",
                true,
                Some(&other),
                HookDecision::Block,
            ),
            (
                "stored variables are no object",
                true,
                Some(&no_object),
                HookDecision::Block,
            ),
            ("a stored value wins", true, Some(&off), HookDecision::Allow),
            ("a disabled default", false, None, HookDecision::Allow),
        ] {
            client
                .batch_execute(
                    "DELETE FROM session_variables; DELETE FROM session_variable_defaults",
                )
                .await
                .expect("clear the variables");
            client
                .execute(
                    "INSERT INTO session_variable_defaults
                         (id, name, enabled, default_value, source)
                     VALUES (gen_random_uuid(), $1, $2, 'true', 'installed')",
                    &[&STRICT, &enabled],
                )
                .await
                .expect("seed the default");
            if let Some(stored) = stored {
                client
                    .execute(
                        "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                        &[&SESSION, stored],
                    )
                    .await
                    .expect("seed the stored variables");
            }
            // No activation repair runs before a permission request.
            for kind in [HookEventType::BeforeTool, HookEventType::PermissionRequest] {
                let mut hook = event(SessionSource::Codex);
                hook.event_type = kind;
                hook.data.insert("tool_name".into(), json!("fixture_tool"));
                let mut admission = Admission(0);
                let outcome = driver
                    .evaluate(input(&mut hook, Some(SESSION), &classes, &mut admission))
                    .await
                    .expect("the pass completes");
                assert_eq!(outcome.response.decision, decision, "{case}, {kind:?}");
            }
            let after: Option<Value> = client
                .query_opt(
                    "SELECT variables FROM session_variables WHERE session_id = $1",
                    &[&SESSION],
                )
                .await
                .expect("read the stored variables")
                .map(|row| row.get(0));
            // hooks.py:454-477 stores the marker alone: every default is under the variables already.
            let mut expected = stored
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            expected.insert(MARKER.into(), json!(true));
            assert_eq!(after, Some(Value::Object(expected)), "{case}");
        }
    });
}

/// RED: hooks.py:454 tests the key alone, and the marker it adds is there for the same pass.
#[test]
fn isolated_the_defaults_marker_is_stored_once_and_the_same_pass_reads_it() {
    let Some(db) = migrated_database() else {
        return;
    };
    seed_step_fixture(db.url(), SESSION);
    let pool = fixture_pool(db.url());
    let driver = subject_with_store(
        vec![block_rule(
            1,
            "fixture-reads-marker",
            Some("variables.get('_variable_defaults_loaded')"),
            None,
            "Fixture decline",
        )],
        Arc::new(Probe::default()),
        Arc::new(before_tool_pass()),
        HubDriverStore::new(&pool),
    );
    fixture_runtime().block_on(async {
        let client = pool.get().await.expect("fixture client");
        client
            .batch_execute("RESET ROLE")
            .await
            .expect("seed as the database owner");
        let classes = ToolClassPolicy::new(std::iter::empty::<&str>());
        for (stored, after, decision) in [
            (json!({}), json!({MARKER: true}), HookDecision::Block),
            (
                json!({MARKER: null}),
                json!({MARKER: null}),
                HookDecision::Allow,
            ),
            (
                json!({MARKER: false}),
                json!({MARKER: false}),
                HookDecision::Allow,
            ),
        ] {
            client
                .execute("DELETE FROM session_variables", &[])
                .await
                .expect("clear the variables");
            client
                .execute(
                    "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
                    &[&SESSION, &stored],
                )
                .await
                .expect("seed the stored variables");
            let mut hook = event(SessionSource::Codex);
            hook.event_type = HookEventType::BeforeTool;
            hook.data.insert("tool_name".into(), json!("fixture_tool"));
            let mut admission = Admission(0);
            let outcome = driver
                .evaluate(input(&mut hook, Some(SESSION), &classes, &mut admission))
                .await
                .expect("the pass completes");
            assert_eq!(outcome.response.decision, decision, "{stored}");
            let row = client
                .query_one(
                    "SELECT variables FROM session_variables WHERE session_id = $1",
                    &[&SESSION],
                )
                .await
                .expect("read the stored variables");
            assert_eq!(row.get::<_, Value>(0), after, "{stored}");
        }
    });
}

/// Defaults that cannot be read are an error, never an empty map.
#[test]
fn isolated_unreadable_defaults_fail_the_load() {
    let Some(db) = migrated_database() else {
        return;
    };
    seed_step_fixture(db.url(), SESSION);
    let pool = fixture_pool(db.url());
    let store = HubDriverStore::new(&pool);
    fixture_runtime().block_on(async {
        store
            .load(SESSION)
            .await
            .expect("guard: the load works before the defaults are gone");
        pool.get()
            .await
            .expect("fixture client")
            .batch_execute(
                "RESET ROLE; ALTER TABLE session_variable_defaults RENAME TO fixture_gone",
            )
            .await
            .expect("take the defaults away in the isolated database");
        let loaded = store.load(SESSION).await;
        assert!(loaded.is_err(), "{loaded:?}");
    });
}
