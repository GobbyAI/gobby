use std::path::Path;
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

#[cfg(unix)]
#[path = "replay.rs"]
mod replay;

const USER: &str = "26000000-0000-4000-8000-000000000001";
const MACHINE: &str = "26000000-0000-4000-8000-000000000002";
const PROJECT: &str = "26000000-0000-4000-8000-000000000003";
const CALLER: &str = "26000000-0000-4000-8000-000000000004";
const TARGET: &str = "26000000-0000-4000-8000-000000000005";
const TERMINAL: &str = "26000000-0000-4000-8000-000000000006";
const OTHER_USER: &str = "26000000-0000-4000-8000-000000000007";
const OTHER_MACHINE: &str = "26000000-0000-4000-8000-000000000008";

enum State<'a> {
    Sessions,
    LiveTerminal,
    ForeignTerminal,
    Transcript(&'a Path),
}

fn open_database() -> Result<Option<RunDatabase>> {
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
    Ok(Some(start_migrated_run_database(
        &guard,
        identity.runner_protocol_version,
        &identity.root_hash,
        |url| {
            let mut client = connect_readwrite_without_grant(url)?;
            SchemaRunner::new(&mut client, "public")?.apply()?;
            Ok(())
        },
    )?))
}

fn seed_api_key(client: &mut postgres::Client, key: &str, machine: &str) -> Result<()> {
    client.execute(
        "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1::text::uuid, 'terminal@example.test', 'Fixture', 'fixture')",
        &[&USER],
    )?;
    client.execute(
        "INSERT INTO machines (id, hostname, owner_user_id)
         VALUES ($1::text::uuid, 'terminal-fixture', $2::text::uuid)",
        &[&machine, &USER],
    )?;
    client.execute(
        "INSERT INTO api_keys (id, user_id, machine_id, key_hash, key_hint, label)
         VALUES (gen_random_uuid(), $1::text::uuid, $2::text::uuid, $3, $4, 'terminal fixture')",
        &[
            &USER,
            &machine,
            &api_key_format::hash(key),
            &api_key_format::hint(key),
        ],
    )?;
    Ok(())
}

fn database(key: &str, state: State<'_>) -> Result<Option<RunDatabase>> {
    let Some(run) = open_database()? else {
        return Ok(None);
    };
    let mut client = connect_readwrite_without_grant(run.url())?;
    seed_api_key(&mut client, key, MACHINE)?;
    client.batch_execute(&format!(
        "INSERT INTO projects (id, name) VALUES ('{PROJECT}', 'Terminal fixture');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
         VALUES ('{CALLER}', 'terminal-sender', '{MACHINE}', 'codex', '{PROJECT}', 'active'),
                ('{TARGET}', 'terminal-recipient', '{MACHINE}', 'codex', '{PROJECT}', 'active');"
    ))?;
    match state {
        State::Sessions => {}
        State::LiveTerminal => insert_terminal(&mut client, MACHINE)?,
        State::ForeignTerminal => {
            client.batch_execute(&format!(
                "INSERT INTO users (id, email, name, password_hash)
                 VALUES ('{OTHER_USER}', 'terminal-other@example.test', 'Other', 'fixture');
                 INSERT INTO machines (id, hostname, owner_user_id)
                 VALUES ('{OTHER_MACHINE}', 'terminal-other', '{OTHER_USER}');
                 UPDATE sessions SET machine_id = '{OTHER_MACHINE}' WHERE id = '{TARGET}';"
            ))?;
            insert_terminal(&mut client, OTHER_MACHINE)?;
        }
        State::Transcript(path) => {
            let path = path
                .to_str()
                .ok_or_else(|| anyhow!("non-UTF-8 transcript path"))?;
            client.execute(
                "UPDATE sessions SET transcript_path = $1 WHERE id = $2::text::uuid",
                &[&path, &TARGET],
            )?;
        }
    }
    Ok(Some(run))
}

fn insert_terminal(client: &mut postgres::Client, machine: &str) -> Result<()> {
    client.execute(
        "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
           locator, locator_key, host_epoch, rows, cols, project_id, session_id)
         VALUES ($1::text::uuid, 'native', 'gobby', 'live', 'test-terminal', $2::text::uuid,
           '{\"host_terminal_id\":\"fixture-host-terminal\"}', 'fixture-host-terminal',
           'fixture-host-epoch', 24, 80, $3::text::uuid, $4::text::uuid)",
        &[&TERMINAL, &machine, &PROJECT, &TARGET],
    )?;
    Ok(())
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

struct ToolResult {
    response: Value,
    frames: Vec<(String, Value)>,
}

impl ToolResult {
    fn ops(&self) -> Vec<&str> {
        self.frames.iter().map(|(op, _)| op.as_str()).collect()
    }
}

fn invoke(
    tool: &str,
    arguments: Value,
    state: State<'_>,
    answers: impl IntoIterator<Item = Answer>,
) -> Result<Option<ToolResult>> {
    let key = api_key_format::generate();
    let Some(run) = database(&key, state)? else {
        return Ok(None);
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let pool = pool_for(&run)?;
        let context = verified_context(Arc::clone(&pool), &key).await?;
        let script = rig(answers);
        let ops = WorkerOps::new(watch::channel(Some(script.ops.clone())).1);
        let registry = ToolRegistry::new(vec![family(pool, ops)])?;
        let response = registry
            .call("gobby-sessions", tool, context, arguments)
            .await?;
        Ok(Some(ToolResult {
            response,
            frames: script.worker.frames(),
        }))
    })
}

fn pool_for(run: &RunDatabase) -> Result<Arc<Pool>> {
    Ok(Arc::new(Pool::build(
        run.url(),
        PoolSettings {
            max_size: 4,
            application_name: "gobby-gdaemon-terminal-tools-test".into(),
            acquire_timeout: Duration::from_secs(5),
        },
    )?))
}

#[test]
fn send_wake_refuses_failed_recipient_policy_without_gate_or_write() -> Result<()> {
    let Some(result) = invoke(
        "send_wake",
        json!({"session_id": TARGET}),
        State::Sessions,
        [Answer::Error("op_failed", "policy unavailable")],
    )?
    else {
        return Ok(());
    };
    let ops = result.ops();
    let response = &result.response;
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
    let Some(result) = invoke(
        "send_wake",
        json!({"session_id": TARGET}),
        State::Sessions,
        [Answer::Wedged],
    )?
    else {
        return Ok(());
    };
    let ops = result.ops();
    let response = &result.response;
    assert_eq!(
        response["error_code"], "send_keys_target_unconfirmed",
        "{response}; worker ops: {ops:?}"
    );
    assert_eq!(response["success"], false);
    assert_eq!(ops, ["recipient_policy"]);
    Ok(())
}

fn send_keys_arguments() -> Value {
    json!({"session_id": TARGET, "keys": "example", "idempotency_key": "fixture-key"})
}

#[test]
fn send_keys_only_writes_after_an_explicit_null_gate_result() -> Result<()> {
    let Some(result) = invoke(
        "send_keys",
        send_keys_arguments(),
        State::LiveTerminal,
        [
            Answer::Reply(Value::Null),
            Answer::Reply(json!({"_type": "Delivered"})),
        ],
    )?
    else {
        return Ok(());
    };
    assert_eq!(
        result.response,
        json!({"success": true, "idempotency_key": "fixture-key"})
    );
    assert_eq!(result.ops(), ["send_keys_target_refusal", "write_terminal"]);
    assert_eq!(result.frames[0].1["composer_gate"], false);
    Ok(())
}

#[test]
fn send_keys_refuses_uncertain_gate_replies_without_a_write() -> Result<()> {
    let mut outcomes = Vec::new();
    for answer in [
        Answer::Error("op_failed", "gate unavailable"),
        Answer::Lost,
        Answer::MissingResult,
        Answer::Reply(json!({"_type": "UnrecognizedGateResult"})),
    ] {
        let Some(result) = invoke(
            "send_keys",
            send_keys_arguments(),
            State::LiveTerminal,
            [answer.clone()],
        )?
        else {
            return Ok(());
        };
        outcomes.push((answer, result));
    }
    for (answer, result) in outcomes {
        assert_eq!(
            result.response["error_code"], "send_keys_target_unconfirmed",
            "{answer:?}: {}",
            result.response
        );
        assert_eq!(result.response["success"], false);
        assert_eq!(result.ops(), ["send_keys_target_refusal"], "{answer:?}");
    }
    Ok(())
}

#[test]
fn send_keys_composer_cleared_performs_no_additional_write() -> Result<()> {
    let Some(result) = invoke(
        "send_keys",
        send_keys_arguments(),
        State::LiveTerminal,
        [Answer::Reply(json!({"_type": "ComposerCleared"}))],
    )?
    else {
        return Ok(());
    };
    assert_eq!(
        result.response,
        json!({"success": true, "cleared": true, "idempotency_key": "fixture-key"})
    );
    assert_eq!(result.ops(), ["send_keys_target_refusal"]);
    Ok(())
}

#[test]
fn send_wake_enables_the_composer_gate() -> Result<()> {
    let Some(result) = invoke(
        "send_wake",
        json!({"session_id": TARGET}),
        State::LiveTerminal,
        [
            Answer::Reply(json!({"_type": "RecipientPolicy", "withheld": []})),
            Answer::Reply(Value::Null),
            Answer::Reply(json!({"_type": "Delivered"})),
        ],
    )?
    else {
        return Ok(());
    };
    assert_eq!(result.response["success"], true);
    assert_eq!(
        result.ops(),
        [
            "recipient_policy",
            "send_keys_target_refusal",
            "write_terminal"
        ]
    );
    assert_eq!(result.frames[1].1["composer_gate"], true);
    Ok(())
}

#[test]
fn send_keys_reports_lost_write_as_indeterminate_without_retry() -> Result<()> {
    let Some(result) = invoke(
        "send_keys",
        send_keys_arguments(),
        State::LiveTerminal,
        [Answer::Reply(Value::Null), Answer::Lost],
    )?
    else {
        return Ok(());
    };
    assert_eq!(result.response["success"], false);
    assert_eq!(result.response["indeterminate"], true);
    assert_eq!(result.response["idempotency_key"], "fixture-key");
    assert_eq!(result.ops(), ["send_keys_target_refusal", "write_terminal"]);
    Ok(())
}

#[test]
fn send_keys_checks_machine_ownership_after_gate_and_before_write() -> Result<()> {
    let Some(result) = invoke(
        "send_keys",
        send_keys_arguments(),
        State::ForeignTerminal,
        [Answer::Reply(Value::Null)],
    )?
    else {
        return Ok(());
    };
    assert_eq!(result.response["success"], false);
    assert_eq!(result.response["error_code"], "terminal_write_failed");
    assert_eq!(result.response["stage"], "none");
    assert_eq!(result.ops(), ["send_keys_target_refusal"]);
    Ok(())
}

#[test]
fn capture_output_preserves_unknown_byte_counts_and_reports_backend() -> Result<()> {
    let Some(result) = invoke(
        "capture_output",
        json!({"session_id": TARGET, "lines": 6}),
        State::LiveTerminal,
        [Answer::Reply(
            json!({"_type": "SnapshotResult", "text": "captured", "truncated": false,
            "dropped_bytes": null, "total_bytes": null}),
        )],
    )?
    else {
        return Ok(());
    };
    assert_eq!(
        result.response,
        json!({"success": true, "output": "captured", "via": "native",
        "truncated": false, "dropped_bytes": null, "total_bytes": null})
    );
    assert_eq!(result.ops(), ["capture_terminal"]);
    Ok(())
}

#[test]
fn capture_output_reads_the_transcript_tail_without_a_terminal() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("transcript.jsonl");
    std::fs::write(&path, "first\nsecond\nthird\n")?;
    let Some(result) = invoke(
        "capture_output",
        json!({"session_id": TARGET, "lines": 2}),
        State::Transcript(&path),
        [],
    )?
    else {
        return Ok(());
    };
    assert_eq!(
        result.response,
        json!({"success": true, "output": "second\nthird", "via": "transcript",
        "transcript_path": path, "note": "No live pane was capturable; returned transcript tail instead."})
    );
    assert!(result.frames.is_empty());
    Ok(())
}

#[test]
fn terminate_terminal_reports_worker_exit_refusal_and_failure() -> Result<()> {
    let mut outcomes = Vec::new();
    for (reply, expected) in [
        (
            json!({"killed": true, "error": null}),
            json!({"terminal_id": TERMINAL, "state": "exited"}),
        ),
        (
            json!({"killed": false, "error": null}),
            json!({"success": false, "error_code": "not_live", "error": format!("Terminal {TERMINAL} is not live")}),
        ),
        (
            json!({"killed": false, "error": "host unavailable"}),
            json!({"success": false, "error_code": "terminal_failed", "error": format!("Failed to terminate terminal {TERMINAL}: host unavailable")}),
        ),
    ] {
        let Some(result) = invoke(
            "terminate_terminal",
            json!({"reference": TERMINAL}),
            State::LiveTerminal,
            [Answer::Reply(reply)],
        )?
        else {
            return Ok(());
        };
        outcomes.push((result, expected));
    }
    for (result, expected) in outcomes {
        let fields = expected.as_object().expect("expected termination fields");
        for (field, value) in fields {
            assert_eq!(&result.response[field], value, "{}", result.response);
        }
        assert_eq!(result.ops(), ["terminate_terminal"]);
    }
    Ok(())
}
