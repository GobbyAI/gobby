//! Native apply_persona contracts through the production tool registry.

use std::sync::Arc;
use std::time::Duration;

use gobby_core::family::Extensions;
use gobby_core::mcp::{ToolContext, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};

use crate::fixture_database::migrated_database;

const HOME: &str = "91000000-0000-4000-8000-000000000001";
const AWAY: &str = "91000000-0000-4000-8000-000000000002";
const SESSION: &str = "92000000-0000-4000-8000-000000000001";
const OTHER_SESSION: &str = "92000000-0000-4000-8000-000000000002";
const TASK: &str = "93000000-0000-4000-8000-000000000001";
const PERSONA: &str = "fixture-mcp-persona";

fn fixture(test: impl AsyncFnOnce(Arc<Pool>, ToolRegistry)) {
    let url = database_url_for_tests().expect("isolated hub URL");
    let guard =
        check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None).expect("isolated hub");
    let database = migrated_database(&guard).expect("migrate the persona fixture");
    let pool = Arc::new(
        Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-apply-persona".into(),
                acquire_timeout: Duration::from_secs(1),
            },
        )
        .expect("persona fixture pool"),
    );
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("persona fixture runtime")
        .block_on(async {
            seed(&pool).await;
            let registry = production_registry(&mut ServeDeps {
                composer_release: None,
                pool: Arc::clone(&pool),
                services: &mut Extensions::new(),
                #[cfg(unix)]
                worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
                    tokio::sync::watch::channel(None).1,
                ),
            })
            .expect("production MCP registry");
            test(pool, registry).await;
        });
    database.teardown().expect("drop the persona fixture");
}

async fn seed(pool: &Pool) {
    let client = pool.get().await.expect("persona fixture connection");
    client
        .batch_execute(&format!(
            "INSERT INTO users (id, email, name, password_hash)
               VALUES ('94000000-0000-4000-8000-000000000001', 'persona@example.test', 'Synthetic', 'synthetic');
             INSERT INTO machines (id, hostname, owner_user_id)
               VALUES ('95000000-0000-4000-8000-000000000001', 'persona-fixture', '94000000-0000-4000-8000-000000000001');
             INSERT INTO projects (id, name)
               VALUES ('{HOME}', 'persona-home'), ('{AWAY}', 'persona-away');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
               VALUES ('{SESSION}', 'persona-first', '95000000-0000-4000-8000-000000000001', 'claude', '{HOME}', 1, 'active'),
                      ('{OTHER_SESSION}', 'persona-second', '95000000-0000-4000-8000-000000000001', 'claude', '{HOME}', 2, 'active');
             INSERT INTO tasks (id, project_id, title, seq_num)
               VALUES ('{TASK}', '{HOME}', 'home task', 7),
                      ('93000000-0000-4000-8000-000000000002', '{AWAY}', 'foreign task', 9);"
        ))
        .await
        .expect("seed projects, sessions, and tasks");
    let body = json!({
        "surfaces": ["persona"],
        "prompts": {"persona": "Fixture persona."},
        "workflows": {"rule_selectors": {}}
    });
    client
        .execute(
            "INSERT INTO agent_definitions (id, name, enabled, definition_json, source)
             VALUES ('96000000-0000-4000-8000-000000000001', $1, true, $2, 'custom')",
            &[&PERSONA, &body],
        )
        .await
        .expect("seed synthetic persona");
}

async fn apply(registry: &ToolRegistry, session: Option<&str>, args: Value) -> Value {
    registry
        .call(
            "gobby-agents",
            "apply_persona",
            ToolContext {
                session_id: session.map(str::to_owned),
                ..ToolContext::default()
            },
            args,
        )
        .await
        .expect("apply_persona answer")
}

async fn stored_variables(pool: &Pool, session: &str) -> Option<Value> {
    pool.get()
        .await
        .expect("persona fixture connection")
        .query_opt(
            "SELECT variables FROM session_variables WHERE session_id = $1::text::uuid",
            &[&session],
        )
        .await
        .expect("read stored variables")
        .map(|row| row.get(0))
}

#[test]
fn apply_persona_requires_session_context() {
    fixture(async |pool, registry| {
        let reply = apply(&registry, None, json!({"agent": PERSONA})).await;
        assert_eq!(
            reply,
            json!({"success": false, "error": "No session context — cannot apply persona"})
        );
        assert_eq!(stored_variables(&pool, SESSION).await, None);
        assert_eq!(stored_variables(&pool, OTHER_SESSION).await, None);
    });
}

#[test]
fn apply_persona_normalizes_success_and_persists_for_the_context_session() {
    fixture(async |pool, registry| {
        let reply = apply(
            &registry,
            Some(SESSION),
            json!({"agent": PERSONA, "variables": {"fixture_color": "blue"}}),
        )
        .await;
        assert_eq!(reply["persona_applied"], PERSONA);
        assert!(reply.get("success").is_none());
        let stored = stored_variables(&pool, SESSION)
            .await
            .expect("stored persona");
        assert_eq!(stored["_persona_name"], PERSONA);
        assert_eq!(stored["fixture_color"], "blue");
        assert_eq!(stored_variables(&pool, OTHER_SESSION).await, None);
    });
}

#[test]
fn apply_persona_stores_task_sequence_for_both_reference_forms() {
    fixture(async |pool, registry| {
        for (session, task) in [(SESSION, "#7"), (OTHER_SESSION, TASK)] {
            let reply = apply(
                &registry,
                Some(session),
                json!({"agent": PERSONA, "task_id": task}),
            )
            .await;
            assert_eq!(reply["persona_applied"], PERSONA, "task reference {task}");
            let stored = stored_variables(&pool, session)
                .await
                .expect("stored persona");
            assert_eq!(stored["assigned_task_id"], "#7", "task reference {task}");
        }
    });
}

#[test]
fn apply_persona_refuses_a_task_sequence_from_another_project() {
    fixture(async |pool, registry| {
        let reply = apply(
            &registry,
            Some(SESSION),
            json!({"agent": PERSONA, "task_id": "#9"}),
        )
        .await;
        assert_eq!(
            reply,
            json!({"success": false, "error": "The persona task could not be resolved"})
        );
        assert_eq!(stored_variables(&pool, SESSION).await, None);
    });
}

#[test]
fn apply_persona_refuses_a_missing_definition_before_a_bad_task() {
    fixture(async |pool, registry| {
        let reply = apply(
            &registry,
            Some(SESSION),
            json!({"agent": "fixture-missing-persona", "task_id": "#404"}),
        )
        .await;
        assert_eq!(
            reply,
            json!({"success": false, "error": "Agent definition 'fixture-missing-persona' not found"})
        );
        assert_eq!(stored_variables(&pool, SESSION).await, None);
    });
}

#[tokio::test]
async fn apply_persona_hides_the_unavailable_hub_endpoint() {
    use gobby_core::mcp::ToolError;

    let pool = Pool::build(
        "postgresql://persona-test@127.0.0.1:1/persona_test",
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-apply-persona-unavailable".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )
    .expect("unavailable hub fixture pool");
    let registry = production_registry(&mut ServeDeps {
        composer_release: None,
        pool: Arc::new(pool),
        services: &mut Extensions::new(),
        #[cfg(unix)]
        worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
            tokio::sync::watch::channel(None).1,
        ),
    })
    .expect("production MCP registry");
    let error = registry
        .call(
            "gobby-agents",
            "apply_persona",
            ToolContext {
                session_id: Some(SESSION.into()),
                ..ToolContext::default()
            },
            json!({"agent": PERSONA}),
        )
        .await
        .expect_err("unavailable hub must fail the call");
    let ToolError::Failed { code, message } = error else {
        panic!("expected ToolError::Failed, got {error:?}");
    };
    assert_eq!(code, "EXECUTION_ERROR");
    assert_eq!(message, "The Gobby PostgreSQL hub is unavailable");
}
