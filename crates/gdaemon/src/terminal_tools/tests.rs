use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, ensure};
use axum::http::Request;
use gobby_core::api_key_format;
use gobby_core::mcp::{ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tokio::sync::watch;

use super::family;
use crate::front_door::FrontDoorState;
use crate::front_door::admission;
use crate::front_door::auth::{AuthState, PostgresKeyResolver};
use crate::front_door::health::BackendState;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::lifecycle::worker_ops::tests::{Answer, rig};
use crate::mcp::caller_sessions::HubCallerSessions;
use crate::mcp::intercept::CallerSessions;

const USER: &str = "26000000-0000-4000-8000-000000000001";
const MACHINE: &str = "26000000-0000-4000-8000-000000000002";
const PROJECT: &str = "26000000-0000-4000-8000-000000000003";
const CALLER: &str = "26000000-0000-4000-8000-000000000004";
const TARGET: &str = "26000000-0000-4000-8000-000000000005";

fn database(key: &str) -> Result<Option<RunDatabase>> {
    let url = match database_url_for_tests() {
        Ok(url) => url,
        Err(DbUrlError::Unset) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(
        std::env::var("GOBBY_TEST_PROTECT").as_deref() == Ok("1"),
        "terminal tool tests require the protected test hub"
    );
    let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
    let identity = schema_identity();
    let run = start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?;
    let mut client = connect_readwrite_without_grant(run.url())?;
    client.batch_execute(&format!(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ('{USER}', 'terminal@example.test', 'Fixture', 'fixture');
         INSERT INTO machines (id, hostname, owner_user_id)
         VALUES ('{MACHINE}', 'terminal-fixture', '{USER}');
         INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'Terminal fixture');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
         VALUES ('{CALLER}', 'terminal-sender', '{MACHINE}', 'codex', '{PROJECT}', 'active'),
                ('{TARGET}', 'terminal-recipient', '{MACHINE}', 'codex', '{PROJECT}', 'active');"
    ))?;
    client.execute(
        "INSERT INTO api_keys (id, user_id, machine_id, key_hash, key_hint, label)
         VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3, $4, 'terminal fixture')",
        &[
            &USER,
            &MACHINE,
            &api_key_format::hash(key),
            &api_key_format::hint(key),
        ],
    )?;
    Ok(Some(run))
}

async fn verified_context(pool: Arc<Pool>, key: &str) -> Result<ToolContext> {
    let home = tempfile::tempdir()?;
    let auth = AuthState::new(
        "terminal-fixture-proof".into(),
        Some(Arc::new(PostgresKeyResolver::new(Arc::clone(&pool)))),
        home.path().join("bootstrap.yaml"),
    )?;
    let state = FrontDoorState::new("127.0.0.1:1".parse()?, BackendState::Down, Arc::new(auth));
    let mut request = Request::post("/mcp")
        .header("authorization", format!("Bearer {key}"))
        .body(())?;
    state
        .auth
        .authenticate(&mut request)
        .await
        .map_err(|response| anyhow!("API key authentication returned {}", response.status()))?;
    ensure!(admission::attach(&state, &mut request).await.is_none());
    let (parts, ()) = request.into_parts();
    let verified = HubCallerSessions::new(pool)
        .resolve(&parts, CALLER, None)
        .await
        .ok_or_else(|| anyhow!("the seeded caller session did not resolve"))?;
    let caller = verified
        .effect_authority
        .map(|authority| authority.tool_caller());
    assert_eq!(
        caller,
        Some(ToolCaller::ApiKey {
            user_id: USER.into()
        })
    );
    assert_eq!(verified.session_id, CALLER);
    Ok(ToolContext {
        caller,
        session_id: Some(verified.session_id),
        project_id: verified.project_id,
        ..ToolContext::default()
    })
}

struct WakeResult {
    response: Value,
    ops: Vec<String>,
}

fn send_wake(answer: Answer) -> Result<Option<WakeResult>> {
    let key = api_key_format::generate();
    let Some(run) = database(&key)? else {
        return Ok(None);
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let pool = Arc::new(Pool::build(
            run.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-terminal-tools-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?);
        let context = verified_context(Arc::clone(&pool), &key).await?;
        let script = rig([answer]);
        let ops = WorkerOps::new(watch::channel(Some(script.ops.clone())).1);
        let registry = ToolRegistry::new(vec![family(pool, ops)])?;
        let result = registry
            .call(
                "gobby-sessions",
                "send_wake",
                context,
                json!({"session_id": TARGET}),
            )
            .await?;
        Ok(Some(WakeResult {
            response: result,
            ops: script.worker.ops(),
        }))
    })
}

#[test]
fn send_wake_refuses_failed_recipient_policy_without_gate_or_write() -> Result<()> {
    let Some(WakeResult { response, ops }) =
        send_wake(Answer::Error("op_failed", "policy unavailable"))?
    else {
        return Ok(());
    };
    assert_eq!(
        response["error_code"], "send_keys_target_unconfirmed",
        "{response}; worker ops: {ops:?}"
    );
    assert_eq!(response["success"], false);
    assert_eq!(ops, ["recipient_policy"]);
    Ok(())
}

#[test]
fn send_wake_refuses_lost_recipient_policy_reply_without_gate_or_write() -> Result<()> {
    let Some(WakeResult { response, ops }) = send_wake(Answer::Wedged)? else {
        return Ok(());
    };
    assert_eq!(
        response["error_code"], "send_keys_target_unconfirmed",
        "{response}; worker ops: {ops:?}"
    );
    assert_eq!(response["success"], false);
    assert_eq!(ops, ["recipient_policy"]);
    Ok(())
}
