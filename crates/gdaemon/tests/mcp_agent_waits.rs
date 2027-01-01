//! Agent wait contracts through the production tool registry.

use std::sync::Arc;
use std::time::Duration;

use gobby_core::family::Extensions;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_registry};
use gobby_test_support::database::RunDatabase;
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};

use crate::fixture_database::migrated_database;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "mcp_agent_waits/capture.rs"]
mod capture;
#[path = "mcp_agent_waits/corpus.rs"]
mod corpus;

const PROJECT: &str = "71000000-0000-4000-8000-000000000001";
const AWAY: &str = "71000000-0000-4000-8000-000000000002";
const SESSION: &str = "72000000-0000-4000-8000-000000000001";
const AWAY_SESSION: &str = "72000000-0000-4000-8000-000000000002";
const USER: &str = "73000000-0000-4000-8000-000000000001";
const MACHINE: &str = "74000000-0000-4000-8000-000000000001";
const ACTIVE: &str = "75111223-1000-4000-8000-000000000001";
const FINISHED: &str = "75000000-0000-4000-8000-000000000002";
const MISSING: &str = "75000000-0000-4000-8000-000000000003";
const FOREIGN: &str = "75111223-2000-4000-8000-000000000004";
const HIDDEN: &str = "75000000-0000-4000-8000-000000000005";
const OTHER_USER: &str = "73000000-0000-4000-8000-000000000002";
const OTHER_MACHINE: &str = "74000000-0000-4000-8000-000000000002";
const OTHER_SESSION: &str = "72000000-0000-4000-8000-000000000003";
const TERMINAL: &str = "76000000-0000-4000-8000-000000000001";

fn fixture(test: impl AsyncFnOnce(Arc<Pool>, ToolRegistry, &RunDatabase)) -> anyhow::Result<()> {
    fixture_with(|_, _| {}, test)
}

/// [`fixture`], with the services `serve` adds before the registry is built.
fn fixture_with(
    serve: impl FnOnce(&Arc<Pool>, &mut Extensions),
    test: impl AsyncFnOnce(Arc<Pool>, ToolRegistry, &RunDatabase),
) -> anyhow::Result<()> {
    let url = database_url_for_tests().expect("DATABASE_URL names the isolated hub");
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = migrated_database(&guard)?;
    let pool = Arc::new(Pool::build(
        database.url(),
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-agent-waits".into(),
            acquire_timeout: Duration::from_secs(1),
        },
    )?);
    let fixture_database = &database;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async move {
            let client = pool.get().await.expect("fixture connection");
            client
                .batch_execute(&format!(
                    r"
INSERT INTO users (id, email, name, password_hash)
VALUES ('{USER}', 'agent-waits@example.test', 'Synthetic', 'synthetic'),
       ('{OTHER_USER}', 'agent-waits-other@example.test', 'Synthetic', 'synthetic');
INSERT INTO machines (id, hostname, owner_user_id)
VALUES ('{MACHINE}', 'agent-waits', '{USER}'),
       ('{OTHER_MACHINE}', 'agent-waits-other', '{OTHER_USER}');
INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'agent-waits'), ('{AWAY}', 'away');
INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status)
VALUES ('{SESSION}', 'agent-waits-caller', '{MACHINE}', 'claude', '{PROJECT}', 1, 'active'),
       ('{AWAY_SESSION}', 'agent-waits-away', '{MACHINE}', 'claude', '{AWAY}', 1, 'active'),
       ('{OTHER_SESSION}', 'agent-waits-other', '{OTHER_MACHINE}', 'claude', '{PROJECT}', 2, 'active');
INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, status, completed_at)
VALUES ('{ACTIVE}', '{MACHINE}', '{SESSION}', 'claude', '', 'running', NULL),
       ('{FINISHED}', '{MACHINE}', '{SESSION}', 'claude', '', 'success', now()),
       ('{FOREIGN}', '{MACHINE}', '{AWAY_SESSION}', 'claude', '', 'running', NULL),
       ('{HIDDEN}', '{OTHER_MACHINE}', '{OTHER_SESSION}', 'claude', '', 'running', NULL);
"
                ))
                .await
                .expect("seed running and terminal runs");
            drop(client);
            let mut services = Extensions::new();
            serve(&pool, &mut services);
            let registry = production_registry(&mut ServeDeps {
                composer_release: None,
                pool: Arc::clone(&pool),
                services: &mut services,
                #[cfg(unix)]
                worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
                    tokio::sync::watch::channel(None).1,
                ),
            })
            .expect("production MCP registry");
            test(pool, registry, fixture_database).await;
        });
    database.teardown()?;
    Ok(())
}

async fn call(registry: &ToolRegistry, tool: &str, args: Value) -> Value {
    call_as(registry, tool, args, Some(caller(SESSION, PROJECT))).await
}

fn caller(session_id: &str, project_id: &str) -> ToolCaller {
    ToolCaller::Session {
        session_id: session_id.to_owned(),
        user_id: Some(USER.to_owned()),
        project_id: project_id.to_owned(),
    }
}

async fn call_as(
    registry: &ToolRegistry,
    tool: &str,
    args: Value,
    caller: Option<ToolCaller>,
) -> Value {
    call_in(registry, Some(SESSION), tool, args, caller).await
}

async fn call_in(
    registry: &ToolRegistry,
    dispatch: Option<&str>,
    tool: &str,
    args: Value,
    caller: Option<ToolCaller>,
) -> Value {
    registry
        .call(
            "gobby-agents",
            tool,
            ToolContext {
                session_id: dispatch.map(str::to_owned),
                project_id: Some(PROJECT.to_owned()),
                caller,
                ..ToolContext::default()
            },
            args,
        )
        .await
        .expect("native agent wait answer")
}

async fn subscriptions(pool: &Pool) -> Vec<(String, String)> {
    let client = pool.get().await.expect("inspect durable subscriptions");
    client
        .query(
            "SELECT completion_id::text, session_id::text FROM completion_subscribers",
            &[],
        )
        .await
        .expect("read durable subscriptions")
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect()
}

#[test]
fn wait_for_agent_returns_results_or_subscribes_once() -> anyhow::Result<()> {
    fixture(async |pool, registry, _| {
        let finished = call(&registry, "wait_for_agent", json!({"run_id": FINISHED})).await;
        assert_eq!(finished["completed"], true);
        assert_eq!(finished["notification_registered"], false);
        assert_eq!(finished["run_id"], FINISHED);
        assert_eq!(finished["status"], "success");

        let active = call(&registry, "wait_for_agent", json!({"run_id": ACTIVE})).await;
        assert_eq!(active["completed"], false);
        assert_eq!(active["notification_registered"], true);
        assert_eq!(active["notification_session_id"], SESSION);
        let repeated = call(&registry, "wait_for_agent", json!({"run_id": ACTIVE})).await;
        assert_eq!(repeated["notification_registered"], true);

        assert_eq!(
            subscriptions(&pool).await,
            [(ACTIVE.to_owned(), SESSION.to_owned())]
        );
    })
}

#[test]
fn wait_for_agent_reads_a_completion_that_holds_the_run_row() -> anyhow::Result<()> {
    fixture(async |pool, registry, _| {
        let response = settle_during_wait(&pool, &registry, Some("done"), None).await;
        assert_eq!(response["completed"], true, "{response}");
        assert_eq!(response["result"], "done");
        assert_eq!(response["notification_registered"], false);
        assert!(subscriptions(&pool).await.is_empty());
    })
}

async fn settle_during_wait(
    pool: &Pool,
    registry: &ToolRegistry,
    result: Option<&str>,
    completed_at: Option<&str>,
) -> Value {
    let mut producer = pool.get().await.expect("producer connection");
    let transaction = producer.transaction().await.expect("producer transaction");
    transaction
        .execute(
            "UPDATE agent_runs SET status = 'success', result = $2::text,
             completed_at = COALESCE($3::text::timestamptz, now()) WHERE id = $1::text::uuid",
            &[&ACTIVE, &result, &completed_at],
        )
        .await
        .expect("settle the locked run");
    let waiter = call(registry, "wait_for_agent", json!({"run_id": ACTIVE}));
    let commit_when_waiting = async {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let blocked: bool = transaction
                    .query_one(
                        "SELECT EXISTS (SELECT 1 FROM pg_locks WHERE NOT granted
                         AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                        &[],
                    )
                    .await
                    .expect("check producer lock witness")
                    .get(0);
                if blocked {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the subscription reached the producer's run lock");
        transaction.commit().await.expect("commit the completion");
    };
    let (response, ()) = tokio::join!(waiter, commit_when_waiting);
    response
}

#[test]
fn wait_for_agent_checks_scope_at_each_restart_successor() -> anyhow::Result<()> {
    fixture(async |pool, registry, _| {
        let client = pool.get().await.expect("restart fixture connection");
        for successor in [FOREIGN, FINISHED] {
            client
                .execute(
                    "UPDATE agent_runs SET status = 'cancelled', terminal_reason = 'daemon_stop',
                     resume_metadata_json = jsonb_build_object(
                       'daemon_stop_resume_consumed_by_run_id', $1::text,
                       'daemon_stop_resume_consumed_at', now()) WHERE id = $2::text::uuid",
                    &[&successor, &ACTIVE],
                )
                .await
                .expect("set restart successor");
            let answer = call(&registry, "wait_for_agent", json!({"run_id": ACTIVE})).await;
            if successor == FOREIGN {
                assert_eq!(
                    answer,
                    json!({"success": false, "error": format!("Agent run {ACTIVE} not found")}),
                );
            } else {
                assert_eq!(answer["run_id"], FINISHED, "{answer}");
                assert_eq!(answer["completed"], true);
            }
            assert!(subscriptions(&pool).await.is_empty());
        }
    })
}

#[test]
fn wait_for_output_requires_a_known_run_with_a_terminal() -> anyhow::Result<()> {
    fixture(async |_, registry, _| {
        let missing = call(
            &registry,
            "wait_for_output",
            json!({"run_id": MISSING, "pattern": "ready"}),
        )
        .await;
        assert_eq!(
            missing,
            json!({"success": false, "error": "invalid_run", "message": format!("Agent run {MISSING} not found")})
        );
        let no_terminal = call(
            &registry,
            "wait_for_output",
            json!({"run_id": ACTIVE, "pattern": "ready"}),
        )
        .await;
        assert_eq!(
            no_terminal,
            json!({"success": false, "error": "no_terminal", "message": format!("Agent run {ACTIVE} has no terminal")})
        );
    })
}

#[test]
fn both_wait_tools_require_the_verified_dispatch_session() -> anyhow::Result<()> {
    fixture(async |pool, registry, _| {
        for verified in [None, Some(caller(AWAY_SESSION, AWAY))] {
            let answer = call_as(
                &registry,
                "wait_for_agent",
                json!({"run_id": ACTIVE}),
                verified.clone(),
            )
            .await;
            assert_eq!(answer["success"], false, "{answer}");
            let answer = call_as(
                &registry,
                "wait_for_output",
                json!({"run_id": ACTIVE, "pattern": "ready"}),
                verified,
            )
            .await;
            assert_eq!(answer["success"], false, "{answer}");
            assert_ne!(answer["error"], "no_terminal", "{answer}");
        }
        assert!(subscriptions(&pool).await.is_empty());
    })
}

#[test]
fn both_wait_tools_hide_runs_outside_the_callers_scope() -> anyhow::Result<()> {
    fixture(async |pool, registry, _| {
        for run_id in [FOREIGN, HIDDEN] {
            let agent = call(&registry, "wait_for_agent", json!({"run_id": run_id})).await;
            assert_eq!(
                agent,
                json!({"success": false, "error": format!("Agent run {run_id} not found")})
            );
            let output = call(
                &registry,
                "wait_for_output",
                json!({"run_id": run_id, "pattern": "ready"}),
            )
            .await;
            assert_eq!(
                output,
                json!({"success": false, "error": "invalid_run", "message": format!("Agent run {run_id} not found")})
            );
        }
        assert!(subscriptions(&pool).await.is_empty());
    })
}

#[test]
fn run_prefix_resolution_only_counts_visible_runs() -> anyhow::Result<()> {
    fixture(async |pool, registry, _| {
        let foreign_only = "751112232000";
        let agent = call(&registry, "wait_for_agent", json!({"run_id": foreign_only})).await;
        assert_eq!(
            agent,
            json!({"success": false, "error": format!("Agent run {foreign_only} not found")})
        );
        let output = call(
            &registry,
            "wait_for_output",
            json!({"run_id": foreign_only, "pattern": "ready"}),
        )
        .await;
        assert_eq!(
            output,
            json!({"success": false, "error": "invalid_run", "message": format!("Agent run {foreign_only} not found")})
        );
        assert!(subscriptions(&pool).await.is_empty());

        let shared = "75111223";
        let agent = call(&registry, "wait_for_agent", json!({"run_id": shared})).await;
        assert_eq!(agent["run_id"], ACTIVE, "{agent}");
        assert_eq!(agent["notification_registered"], true);
        let output = call(
            &registry,
            "wait_for_output",
            json!({"run_id": shared, "pattern": "ready"}),
        )
        .await;
        assert_eq!(
            output,
            json!({"success": false, "error": "no_terminal", "message": format!("Agent run {ACTIVE} has no terminal")})
        );
        assert_eq!(
            subscriptions(&pool).await,
            [(ACTIVE.to_owned(), SESSION.to_owned())]
        );
    })
}

#[test]
fn replaced_lease_cannot_subscribe_to_a_run() -> anyhow::Result<()> {
    fixture(async |pool, registry, database| {
        let owner = crate::ag4_checkouts_fence::arm(database, &pool)
            .await
            .expect("arm the first lease");
        let old_lease = pool.capture_fence();
        crate::ag4_checkouts_fence::rebind(&owner, &pool)
            .await
            .expect("replace the lease");
        let answer = old_lease
            .scope(call(&registry, "wait_for_agent", json!({"run_id": ACTIVE})))
            .await;
        assert_eq!(answer["success"], false, "{answer}");
        assert!(subscriptions(&pool).await.is_empty());
    })
}

#[test]
fn oversized_pattern_is_refused_without_echoing_it() -> anyhow::Result<()> {
    fixture(async |pool, registry, _| {
        let client = pool.get().await.expect("terminal seed connection");
        client
            .batch_execute(&format!(
                r"
INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, project_id)
VALUES ('{TERMINAL}', 'native', 'gobby', 'pending', 'agent-wait-output', '{MACHINE}', '{PROJECT}');
UPDATE agent_runs SET terminal_id = '{TERMINAL}' WHERE id = '{ACTIVE}';
"
            ))
            .await
            .expect("bind a terminal to the running run");
        drop(client);
        let marker = "synthetic-private-pattern";
        let pattern = marker.repeat(2048);
        let response = call(
            &registry,
            "wait_for_output",
            json!({"run_id": ACTIVE, "pattern": pattern}),
        )
        .await;
        assert_eq!(response["success"], false, "{response}");
        assert_eq!(response["error"], "invalid_pattern");
        assert!(!response.to_string().contains(marker));
    })
}

#[path = "mcp_agent_waits/mutation_corpus.rs"]
mod mutation_corpus;
