//! Coordination tools through the dormant native registry, backed by an isolated hub.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use gobby_agents::coordination_wait::CoordinationWaits;
use gobby_core::family::Extensions;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_daemon::coordination_wait::candidate_family;
use gobby_daemon::mcp::registry_hook::{ServeDeps, production_families};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::fixture_database::migrated_database;

mod delivery;

const SERVER: &str = "gobby-agents";
const WAIT: &str = "wait_for_coordination";
const CANCEL: &str = "cancel_coordination_wait";
const WAITER: Uuid = Uuid::from_u128(1);
const OWNER: Uuid = Uuid::from_u128(2);
const OTHER: Uuid = Uuid::from_u128(3);
const USER: Uuid = Uuid::from_u128(4);
const MACHINE: Uuid = Uuid::from_u128(5);
const PROJECT: Uuid = Uuid::from_u128(6);
const TOKEN: &str = "fixture-coordination-lease";
const MESSAGE_MARKER: &str = "fixture-private-coordination-message";

fn fixture(test: impl AsyncFnOnce(Arc<Pool>) -> Result<()>) -> Result<()> {
    let url = database_url_for_tests()?;
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let database = migrated_database(&guard)?;
    let result = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let pool = Arc::new(Pool::build(
                database.url(),
                PoolSettings {
                    max_size: 4,
                    application_name: "gobby-gdaemon-coordination-candidate-test".into(),
                    acquire_timeout: Duration::from_secs(5),
                },
            )?);
            pool.get()
                .await?
                .batch_execute(&format!(
                    "INSERT INTO users (id, email, name, password_hash)
                       VALUES ('{USER}', 'coordination@example.test', 'Fixture', 'fixture');
                     INSERT INTO machines (id, owner_user_id) VALUES ('{MACHINE}', '{USER}');
                     INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'coordination-fixture');
                     INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
                       VALUES ('{OWNER}', 'owner', '{MACHINE}', 'codex', '{PROJECT}', 'active'),
                              ('{WAITER}', 'waiter', '{MACHINE}', 'codex', '{PROJECT}', 'active'),
                              ('{OTHER}', 'other', '{MACHINE}', 'codex', '{PROJECT}', 'active');
                     INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
                       VALUES ('{TOKEN}', 1, 'fixture');"
                ))
                .await?;
            pool.rebind_fence(WriteFence::new(TOKEN, 1));
            test(pool).await
        });
    database.teardown()?;
    result
}

fn registry(pool: Arc<Pool>, candidate: bool) -> Result<ToolRegistry> {
    let mut families = production_families(&mut ServeDeps {
        composer_release: None,
        pool: Arc::clone(&pool),
        services: &mut Extensions::new(),
        worker_ops: gobby_daemon::lifecycle::worker_ops::WorkerOps::new(
            tokio::sync::watch::channel(None).1,
        ),
    });
    if candidate {
        families.push(candidate_family(pool));
    }
    Ok(ToolRegistry::new(families)?)
}

fn caller(session: Uuid) -> ToolContext {
    ToolContext {
        session_id: Some(session.to_string()),
        project_id: Some(PROJECT.to_string()),
        caller: Some(ToolCaller::Session {
            session_id: session.to_string(),
            user_id: Some(USER.to_string()),
            project_id: PROJECT.to_string(),
        }),
        ..ToolContext::default()
    }
}

async fn call(registry: &ToolRegistry, tool: &str, context: ToolContext, args: Value) -> Value {
    registry
        .call(SERVER, tool, context, args)
        .await
        .expect("candidate coordination tool is registered and callable")
}

fn wait_id(answer: &Value) -> &str {
    answer["wait_id"].as_str().expect("coordination wait ID")
}

async fn deliver_message(pool: &Pool, from: Uuid, to: Uuid, key: Option<&str>) -> Result<()> {
    let kind = if key.is_some() {
        "coordination_release"
    } else {
        "message"
    };
    let metadata = key.map(|value| json!({"coordination_key": value}).to_string());
    pool.get()
        .await?
        .execute(
            "INSERT INTO inter_session_messages
                (id, from_session, to_session, content, priority, message_type, metadata_json, sent_at)
             VALUES ($1, $2, $3, $4, 'normal', $5, $6::text::jsonb, clock_timestamp())",
            &[&Uuid::new_v4(), &from, &to, &MESSAGE_MARKER, &kind, &metadata],
        )
        .await?;
    Ok(())
}

#[test]
fn coordination_tools_are_dormant_until_composed() -> Result<()> {
    fixture(async |pool| {
        let default = registry(Arc::clone(&pool), false)?;
        let candidate = registry(pool, true)?;
        for tool in [WAIT, CANCEL] {
            assert!(default.tool(SERVER, tool).is_none(), "default {tool}");
            let tool = candidate.tool(SERVER, tool).expect("candidate tool");
            let schema = tool.input_schema();
            assert!(schema["properties"].get("session_id").is_none());
            assert!(schema["properties"].get("project_id").is_none());
        }
        Ok(())
    })
}

#[test]
fn coordination_wait_and_cancel_require_the_verified_owner() -> Result<()> {
    fixture(async |pool| {
        let registry = registry(Arc::clone(&pool), true)?;
        let args = json!({"owner_session": OWNER, "coordination_key": "fixture"});
        for identity in [
            None,
            Some(ToolCaller::ApiKey {
                user_id: USER.to_string(),
            }),
            Some(ToolCaller::Browser {
                user_id: USER.to_string(),
            }),
            caller(OTHER).caller,
        ] {
            let mut context = caller(WAITER);
            context.caller = identity;
            let refused = call(&registry, WAIT, context, args.clone()).await;
            assert_eq!(
                refused,
                json!({"success": false, "error": "Coordination waits require active session services"})
            );
        }
        let registered = call(&registry, WAIT, caller(WAITER), args).await;
        let id = wait_id(&registered);
        let foreign = call(&registry, CANCEL, caller(OTHER), json!({"wait_id": id})).await;
        let unknown = call(
            &registry,
            CANCEL,
            caller(OTHER),
            json!({"wait_id": Uuid::new_v4()}),
        )
        .await;
        assert_eq!(foreign, unknown);
        assert_eq!(foreign["success"], false);
        let own = call(&registry, CANCEL, caller(WAITER), json!({"wait_id": id})).await;
        assert_eq!(own["outcome"], "cancelled");
        Ok(())
    })
}

#[test]
fn coordination_waits_bind_direction_and_background_ownership() -> Result<()> {
    fixture(async |pool| {
        let registry = registry(Arc::clone(&pool), true)?;
        for (args, key, matched) in [
            (
                json!({"coordination_key": "fixture"}),
                Some("fixture"),
                "released",
            ),
            (json!({"reply": true}), None, "replied"),
        ] {
            let mut args = args;
            args["owner_session"] = json!(OWNER);
            let answer = call(&registry, WAIT, caller(WAITER), args).await;
            let id = wait_id(&answer);
            deliver_message(&pool, OTHER, WAITER, key).await?;
            deliver_message(&pool, OWNER, OTHER, key).await?;
            let current = CoordinationWaits(&pool)
                .refresh(id, MACHINE)
                .await?
                .expect("wait");
            assert_eq!(
                current.outcome,
                gobby_agents::coordination_wait::WaitOutcome::Waiting
            );
            deliver_message(&pool, OWNER, WAITER, key).await?;
            let status: String = pool
                .get()
                .await?
                .query_one(
                    "SELECT outcome FROM coordination_waits WHERE id = $1",
                    &[&id],
                )
                .await?
                .get(0);
            assert_eq!(status, matched);
        }
        let background = json!({"background_task_id": "fixture-task", "brief": false});
        let answer = call(&registry, WAIT, caller(WAITER), background.clone()).await;
        assert_eq!(answer["owner_session_id"], json!(WAITER));
        let mut mixed = background;
        mixed["owner_session"] = json!(OWNER);
        let refusal = call(&registry, WAIT, caller(WAITER), mixed).await;
        assert_eq!(
            refusal["error"],
            "Omit owner_session with background_task_id: you own it"
        );
        Ok(())
    })
}

#[test]
fn coordination_registration_replays_recorded_tool_answers() -> Result<()> {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../tests/contracts/agents_completion/cases/coordination_wait.json"
    ))?;
    let cases = corpus["cases"].as_array().expect("coordination corpus");
    assert_eq!(cases.len(), 12);
    for case in cases {
        fixture(async |pool| {
            let registry = registry(Arc::clone(&pool), true)?;
            let input = &case["input"];
            let status = input["seed"]["sessions"]["owner"]["status"]
                .as_str()
                .expect("owner status");
            let client = pool.get().await?;
            client
                .execute(
                    "UPDATE sessions SET status = $1 WHERE id = $2",
                    &[&status, &OWNER],
                )
                .await?;
            if input["parent_of"]["waiter"] == "owner" {
                client
                    .execute(
                        "UPDATE sessions SET parent_session_id = $1 WHERE id = $2",
                        &[&OWNER, &WAITER],
                    )
                    .await?;
            }
            drop(client);
            let mut answers = Vec::new();
            for step in input["steps"].as_array().expect("steps") {
                let answer =
                    match step["op"].as_str().expect("operation") {
                        "register" => {
                            let mut args = step["args"].clone();
                            if args["owner_session"] == "owner" {
                                args["owner_session"] = json!(OWNER);
                            }
                            call(&registry, WAIT, caller(WAITER), args).await
                        }
                        "cancel" => call(
                            &registry,
                            CANCEL,
                            caller(WAITER),
                            json!({"wait_id": wait_id(answers.last().expect("registered wait"))}),
                        )
                        .await,
                        _ => continue,
                    };
                answers.push(answer);
            }
            let first = wait_id(&answers[0]).to_owned();
            let expiry = answers[0]["expires_at"].clone();
            for answer in &mut answers {
                assert_eq!(wait_id(answer), first, "{}", case["id"]);
                assert_eq!(answer["expires_at"], expiry, "{}", case["id"]);
                answer["wait_id"] = json!("@uuid:1@");
                answer["expires_at"] = json!("<datetime>");
                if answer.get("owner_session_id").is_some() {
                    assert_eq!(answer["owner_session_id"], json!(OWNER));
                    answer["owner_session_id"] = json!("@session:owner@");
                }
            }
            let result = if input["collect_answers"] == true {
                json!(answers)
            } else {
                answers.pop().expect("tool answer")
            };
            assert_eq!(result, case["expect"]["result"], "{}", case["id"]);
            Ok(())
        })?;
    }
    Ok(())
}

#[test]
fn coordination_wait_uses_verified_project_and_stored_provider() -> Result<()> {
    fixture(async |pool| {
        let registry = registry(Arc::clone(&pool), true)?;
        let client = pool.get().await?;
        let away = Uuid::from_u128(7);
        let run = Uuid::from_u128(8);
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'coordination-away')",
                &[&away],
            )
            .await?;
        client
            .execute(
                "UPDATE sessions SET project_id = $1, seq_num = 1, status = 'paused' WHERE id = $2",
                &[&away, &OWNER],
            )
            .await?;
        client
            .execute("UPDATE sessions SET seq_num = 1 WHERE id = $1", &[&OTHER])
            .await?;
        let mut ctx = caller(WAITER);
        ctx.project_id = Some(away.to_string());
        let result = call(
            &registry,
            WAIT,
            ctx,
            json!({"owner_session": "#1", "statuses": ["paused"], "brief": false}),
        )
        .await;
        assert_eq!(result["owner_session_id"], json!(OTHER));
        assert_eq!(result["outcome"], "waiting");
        let result = call(
            &registry,
            WAIT,
            caller(WAITER),
            json!({"owner_session": OWNER, "statuses": ["paused"]}),
        )
        .await;
        assert_eq!(result["outcome"], "status_matched");
        assert_eq!(result["matched_status"], "paused");

        client.execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id, provider, prompt, status)
             VALUES ($1, $2, $3, $4, 'grok', 'fixture', 'running')",
            &[&run, &MACHINE, &OWNER, &WAITER],
        ).await?;
        let background = json!({"background_task_id": "fixture-task"});
        let result = call(&registry, WAIT, caller(WAITER), background.clone()).await;
        assert_eq!(result["error_code"], "headless_agent_run");
        client.execute(
            "UPDATE agent_runs SET resume_metadata_json = '{\"provider_cli_mode\":\"terminal\"}' WHERE id = $1",
            &[&run],
        ).await?;
        let result = call(&registry, WAIT, caller(WAITER), background).await;
        assert_eq!(result["outcome"], "waiting");
        Ok(())
    })
}

#[test]
fn coordination_tool_writes_refuse_lost_and_replaced_leases() -> Result<()> {
    for revoked in [false, true] {
        fixture(async |pool| {
            let registry = registry(Arc::clone(&pool), true)?;
            let args = json!({"owner_session": OWNER, "coordination_key": "before"});
            let answer = call(&registry, WAIT, caller(WAITER), args).await;
            let id = wait_id(&answer);
            let capture = pool.capture_fence();
            if revoked {
                pool.revoke_fence();
            } else {
                pool.get().await?.execute(
                    "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
                    &[&TOKEN],
                ).await?;
                pool.rebind_fence(WriteFence::new(TOKEN, 2));
            }
            let (registered, cancelled) = capture
                .scope(async {
                    let registered = registry
                        .call(
                            SERVER,
                            WAIT,
                            caller(WAITER),
                            json!({
                                "owner_session": OWNER, "coordination_key": "after"
                            }),
                        )
                        .await;
                    let cancelled = registry
                        .call(
                            SERVER,
                            CANCEL,
                            caller(WAITER),
                            json!({
                                "wait_id": id
                            }),
                        )
                        .await;
                    (registered, cancelled)
                })
                .await;
            assert!(registered.is_err(), "stale registration must be refused");
            assert!(cancelled.is_err(), "stale cancellation must be refused");
            let row = pool
                .get()
                .await?
                .query_one("SELECT count(*), min(outcome) FROM coordination_waits", &[])
                .await?;
            assert_eq!(row.get::<_, i64>(0), 1);
            assert_eq!(row.get::<_, String>(1), "waiting");
            Ok(())
        })?;
    }
    Ok(())
}
