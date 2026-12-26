use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow, ensure};
use axum::http::Request;
use gobby_core::api_key_format;
use gobby_core::mcp::{LauncherScope, ToolCaller, ToolContext, ToolRegistry};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_sessions::transcript_service::{HubTranscripts, HubTranscriptsSource};
use gobby_sessions::transcripts::paths::TranscriptFolders;
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tokio::sync::watch;
use uuid::Uuid;

use super::{family, family_with};
use crate::front_door::FrontDoorState;
use crate::front_door::admission;
use crate::front_door::auth::{AuthState, PostgresKeyResolver};
use crate::front_door::health::BackendState;
use crate::lifecycle::worker_ops::WorkerOps;
use crate::lifecycle::worker_ops::tests::{Answer, rig};
use crate::mcp::authority::AuthorizedScope;
use crate::mcp::caller_sessions::HubCallerSessions;
use crate::mcp::in_process::{BoundDispatch, bind_verified_dispatch};
use crate::mcp::intercept::CallerSessions;

#[path = "bound_pane.rs"]
mod bound_pane;
#[path = "capture_scope.rs"]
mod capture_scope;
#[cfg(unix)]
#[path = "target_gate/tests.rs"]
mod gate_tests;
#[cfg(unix)]
#[path = "replay.rs"]
mod replay;

const USER: &str = "26000000-0000-4000-8000-000000000001";
const MACHINE: &str = "26000000-0000-4000-8000-000000000002";
const PROJECT: &str = "26000000-0000-4000-8000-000000000003";
pub(crate) const CALLER: &str = "26000000-0000-4000-8000-000000000004";
pub(crate) const TARGET: &str = "26000000-0000-4000-8000-000000000005";
pub(crate) const TERMINAL: &str = "26000000-0000-4000-8000-000000000006";
/// How long the fixture waits for the scripted worker's reply: every script answers at once
/// except a wedged one, which this bound ends.
const WORKER_REPLY_BUDGET: Duration = Duration::from_secs(2);
const OTHER_USER: &str = "26000000-0000-4000-8000-000000000007";
const OTHER_MACHINE: &str = "26000000-0000-4000-8000-000000000008";

enum State<'a> {
    Sessions,
    LiveTerminal,
    ForeignTerminal,
    /// `path` stored on a recipient of `source`, read on the hub `machine` with the user home
    /// `home`.
    Transcript {
        home: &'a Path,
        machine: &'a str,
        source: &'a str,
        path: &'a Path,
    },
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
        State::Transcript { source, path, .. } => {
            let path = path
                .to_str()
                .ok_or_else(|| anyhow!("non-UTF-8 transcript path"))?;
            client.execute(
                "UPDATE sessions SET transcript_path = $1, source = $2 WHERE id = $3::text::uuid",
                &[&path, &source, &TARGET],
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
    let (context, _) = verified_dispatch(pool, key).await?;
    Ok(context)
}

async fn verified_dispatch(pool: Arc<Pool>, key: &str) -> Result<(ToolContext, BoundDispatch)> {
    let home = tempfile::tempdir()?;
    let auth = AuthState::new(
        "terminal-fixture-proof".into(),
        Some(Arc::new(PostgresKeyResolver::new(Arc::clone(&pool)))),
        home.path().join("bootstrap.yaml"),
    )?;
    let state = FrontDoorState::new("127.0.0.1:1".parse()?, BackendState::Down, Arc::new(auth));
    let mut request = Request::post("/mcp")
        .header("authorization", format!("Bearer {key}"))
        .body(axum::body::Body::empty())?;
    state
        .auth
        .authenticate(&mut request)
        .await
        .map_err(|response| anyhow!("API key authentication returned {}", response.status()))?;
    ensure!(admission::attach(&state, &mut request).await.is_none());
    let (parts, _) = request.into_parts();
    let verified = HubCallerSessions::new(pool)
        .resolve(&parts, CALLER, None)
        .await
        .ok_or_else(|| anyhow!("the seeded caller session did not resolve"))?;
    let authority = verified
        .effect_authority
        .ok_or_else(|| anyhow!("the fixture call has no verified authority"))?;
    let caller = Some(authority.tool_caller());
    assert_eq!(
        caller,
        Some(ToolCaller::ApiKey {
            user_id: USER.into()
        })
    );
    assert_eq!(verified.session_id, CALLER);
    let scope = AuthorizedScope::new(
        authority,
        Some(verified.session_id.clone()),
        verified.project_id.clone(),
        verified.project_id.clone(),
    );
    let dispatch = bind_verified_dispatch(&parts, &scope)
        .map_err(|error| anyhow!("fixture dispatch admission failed: {error:?}"))?;
    Ok((
        ToolContext {
            caller,
            session_id: Some(verified.session_id),
            project_id: verified.project_id,
            ..ToolContext::default()
        },
        dispatch,
    ))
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
    invoke_with(tool, arguments, state, answers, "", |_| {})
}

/// `invoke` with SQL run after the caller authenticates and a change to the verified context.
fn invoke_with(
    tool: &str,
    arguments: Value,
    state: State<'_>,
    answers: impl IntoIterator<Item = Answer>,
    after_auth: &str,
    adjust: impl FnOnce(&mut ToolContext),
) -> Result<Option<ToolResult>> {
    let key = api_key_format::generate();
    let transcripts = match &state {
        State::Transcript { home, machine, .. } => Some(HubTranscripts {
            hub: Uuid::parse_str(machine)?,
            folders: TranscriptFolders::new(home, None),
        }),
        _ => None,
    };
    let Some(run) = database(&key, state)? else {
        return Ok(None);
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let source: HubTranscriptsSource = Arc::new(move || transcripts.clone());
    runtime.block_on(async {
        let pool = pool_for(&run)?;
        let mut context = verified_context(Arc::clone(&pool), &key).await?;
        if !after_auth.is_empty() {
            // The pool runs as the runtime role; schema changes need the owning login role.
            pool.get()
                .await?
                .batch_execute(&format!(
                    "RESET ROLE; {after_auth}; SET ROLE gobby_daemon_runtime"
                ))
                .await?;
        }
        adjust(&mut context);
        let script = rig(answers);
        let ops = WorkerOps::new(watch::channel(Some(script.ops.clone())).1);
        let registry =
            ToolRegistry::new(vec![family_with(pool, ops, source, WORKER_REPLY_BUDGET)])?;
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

pub(crate) fn with_bound_terminal<F, Fut>(run_test: F) -> Result<()>
where
    F: FnOnce(Arc<Pool>, ToolContext) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    with_bound_terminal_dispatch(|pool, context, _| run_test(pool, context))
}

fn with_bound_terminal_dispatch<F, Fut>(run_test: F) -> Result<()>
where
    F: FnOnce(Arc<Pool>, ToolContext, BoundDispatch) -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    let key = api_key_format::generate();
    let Some(run) = database(&key, State::LiveTerminal)? else {
        println!("{}", gobby_test_support::full_daemon::SKIP_LINE);
        return Ok(());
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let pool = pool_for(&run)?;
        let (caller, dispatch) = verified_dispatch(Arc::clone(&pool), &key).await?;
        run_test(pool, caller, dispatch).await
    })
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
    assert_eq!(result.response, ownership_refusal());
    assert_eq!(result.ops(), ["send_keys_target_refusal"]);
    Ok(())
}

/// Python's answer to every ownership refusal: `NodeTerminalWriteError` is caught as the
/// `TerminalWriteError` it subclasses, so its code never reaches the caller.
fn ownership_refusal() -> Value {
    json!({
        "success": false, "error": "terminal write failed at stage none",
        "error_code": "terminal_write_failed", "stage": "none", "indeterminate": false,
        "idempotency_key": "fixture-key",
    })
}

#[test]
fn send_keys_refuses_when_the_machine_ownership_read_fails() -> Result<()> {
    // write_coordinator.py:847-849: a psycopg.Error raises machine_ownership_unavailable.
    let Some(result) = invoke_with(
        "send_keys",
        send_keys_arguments(),
        State::LiveTerminal,
        [Answer::Reply(Value::Null)],
        "ALTER TABLE machines RENAME TO machines_unreadable",
        |_| {},
    )?
    else {
        return Ok(());
    };
    assert_eq!(result.response, ownership_refusal());
    assert_eq!(result.ops(), ["send_keys_target_refusal"]);
    Ok(())
}

#[test]
fn send_keys_refuses_a_bound_caller_without_a_user_or_machine_row() -> Result<()> {
    let without_user = invoke_with(
        "send_keys",
        send_keys_arguments(),
        State::LiveTerminal,
        [Answer::Reply(Value::Null)],
        "",
        |context| {
            context.caller = Some(ToolCaller::DaemonOwned {
                launcher: LauncherScope::bound(None),
            });
        },
    )?;
    let without_machine = invoke_with(
        "send_keys",
        send_keys_arguments(),
        State::LiveTerminal,
        [Answer::Reply(Value::Null)],
        &format!(
            "ALTER TABLE terminals DROP CONSTRAINT IF EXISTS terminals_machine_id_fkey;
             UPDATE terminals SET machine_id = '{OTHER_MACHINE}' WHERE id = '{TERMINAL}';"
        ),
        |_| {},
    )?;
    for result in [without_user, without_machine].into_iter().flatten() {
        assert_eq!(result.response, ownership_refusal());
        assert_eq!(result.ops(), ["send_keys_target_refusal"]);
    }
    Ok(())
}

#[test]
fn send_keys_skips_ownership_for_an_unbound_daemon_caller() -> Result<()> {
    // compat.py:488: an unbound daemon-owned call reads no machines row.
    let Some(result) = invoke_with(
        "send_keys",
        send_keys_arguments(),
        State::ForeignTerminal,
        [
            Answer::Reply(Value::Null),
            Answer::Reply(json!({"_type": "Delivered"})),
        ],
        "",
        |context| {
            context.caller = Some(ToolCaller::DaemonOwned {
                launcher: LauncherScope::unbound(),
            });
        },
    )?
    else {
        return Ok(());
    };
    assert_eq!(
        result.response,
        json!({"success": true, "idempotency_key": "fixture-key"})
    );
    assert_eq!(result.ops(), ["send_keys_target_refusal", "write_terminal"]);
    Ok(())
}

#[test]
fn send_keys_refuses_an_unsupported_named_key_before_ownership() -> Result<()> {
    // _terminal_send_keys.py:199-207 answers before write_coordinator.write checks ownership.
    let Some(result) = invoke(
        "send_keys",
        json!({"session_id": TARGET, "keys": "not_a_key", "literal": false,
            "idempotency_key": "fixture-key"}),
        State::ForeignTerminal,
        [Answer::Reply(Value::Null)],
    )?
    else {
        return Ok(());
    };
    assert_eq!(
        result.response,
        json!({
            "success": false, "error_code": "send_keys_named_key_unsupported",
            "error": "Unsupported named key for managed terminal: not_a_key",
            "idempotency_key": "fixture-key",
        })
    );
    assert_eq!(result.ops(), ["send_keys_target_refusal"]);
    Ok(())
}

#[test]
fn send_keys_maps_the_write_shim_refusals() -> Result<()> {
    // worker/terminal_ops.py:107-117 answers these as data; _terminal_send_keys.py:223-238
    // and :255-260 give the caller's answer.
    for (reply, expected) in [
        (
            json!({"code": "terminal_write_failed", "error": "terminal write failed at stage partial", "stage": "partial"}),
            json!({"success": false, "error": "terminal write failed at stage partial",
                "error_code": "terminal_write_failed", "stage": "partial", "indeterminate": true,
                "idempotency_key": "fixture-key"}),
        ),
        (
            json!({"code": "idempotency_conflict", "error": "key reused"}),
            json!({"success": false, "error": "key reused", "error_code": "idempotency_conflict",
                "idempotency_key": "fixture-key"}),
        ),
        (
            json!({"code": "terminal_target_unavailable", "error": "the terminal write coordinator is unavailable"}),
            json!({"success": false, "error": format!("No live managed terminal for session {TARGET}"),
                "error_code": "terminal_target_unavailable", "idempotency_key": "fixture-key"}),
        ),
    ] {
        let Some(result) = invoke(
            "send_keys",
            send_keys_arguments(),
            State::LiveTerminal,
            [Answer::Reply(Value::Null), Answer::Reply(reply)],
        )?
        else {
            return Ok(());
        };
        assert_eq!(result.response, expected);
        assert_eq!(result.ops(), ["send_keys_target_refusal", "write_terminal"]);
    }
    Ok(())
}

#[test]
fn send_wake_refusal_carries_the_recipient_guidance() -> Result<()> {
    // team_communications.py:19-23.
    let Some(result) = invoke(
        "send_wake",
        json!({"session_id": TARGET}),
        State::Sessions,
        [Answer::Reply(
            json!({"_type": "RecipientPolicy", "withheld": [TARGET]}),
        )],
    )?
    else {
        return Ok(());
    };
    assert_eq!(
        result.response["error_code"],
        "message_recipient_not_allowed"
    );
    assert_eq!(
        result.response["error"],
        "The recipient definition does not admit this sender's capabilities. \
         Report to the report_to session named in your launch prompt, or through your report \
         route. Use gobby-agents:send_message(target='session', target_id=<report route>)."
    );
    assert_eq!(result.ops(), ["recipient_policy"]);
    Ok(())
}

const CHILD: &str = "26000000-0000-4000-8000-000000000009";
const OTHER_PROJECT: &str = "26000000-0000-4000-8000-00000000000a";
const RUN: &str = "26000000-0000-4000-8000-00000000000b";

#[test]
fn terminate_terminal_admits_the_callers_agent_tree_in_another_project() -> Result<()> {
    // actor_scope.py:54-65: a terminal bound to a descendant session is in scope.
    let Some(result) = invoke_with(
        "terminate_terminal",
        json!({"reference": TERMINAL}),
        State::LiveTerminal,
        [Answer::Reply(json!({"killed": true, "error": null}))],
        &format!(
            "INSERT INTO projects (id, name) VALUES ('{OTHER_PROJECT}', 'Other fixture');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
               parent_session_id)
             VALUES ('{CHILD}', 'terminal-child', '{MACHINE}', 'codex', '{OTHER_PROJECT}',
               'active', '{CALLER}');
             UPDATE terminals SET project_id = '{OTHER_PROJECT}', session_id = '{CHILD}'
             WHERE id = '{TERMINAL}';"
        ),
        |_| {},
    )?
    else {
        return Ok(());
    };
    assert_eq!(result.response["state"], "exited", "{}", result.response);
    assert_eq!(result.ops(), ["terminate_terminal"]);
    Ok(())
}

#[test]
fn terminate_terminal_refuses_an_autonomous_caller_session() -> Result<()> {
    // actor_scope.py:93-98.
    let Some(result) = invoke_with(
        "terminate_terminal",
        json!({"reference": TERMINAL}),
        State::LiveTerminal,
        [],
        &format!(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, status)
             VALUES ('{RUN}', '{MACHINE}', '{TARGET}', 'claude', 'fixture', 'running');
             UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{CALLER}';"
        ),
        |_| {},
    )?
    else {
        return Ok(());
    };
    assert_eq!(
        result.response,
        json!({"success": false, "error_code": "forbidden",
            "error": "Autonomous agent sessions cannot act on terminals"})
    );
    assert!(result.ops().is_empty());
    Ok(())
}

#[test]
fn terminate_terminal_reports_an_unavailable_caller_session_read() -> Result<()> {
    let Some(result) = invoke_with(
        "terminate_terminal",
        json!({"reference": TERMINAL}),
        State::LiveTerminal,
        [],
        "ALTER TABLE sessions RENAME TO sessions_unreadable",
        |_| {},
    )?
    else {
        return Ok(());
    };
    assert_eq!(
        result.response,
        json!({"success": false, "error_code": "terminal_service_unavailable",
            "error": "Daemon-tracked terminal service is unavailable"})
    );
    assert!(result.ops().is_empty());
    Ok(())
}

#[test]
fn terminate_terminal_runs_a_sessionless_daemon_call_as_the_operator() -> Result<()> {
    // _terminal_termination.py:48-64: a daemon-owned call has no principal, so no session
    // context makes it the operator.
    let Some(result) = invoke_with(
        "terminate_terminal",
        json!({"reference": TERMINAL}),
        State::ForeignTerminal,
        [Answer::Reply(json!({"killed": true, "error": null}))],
        "",
        |context| {
            context.caller = Some(ToolCaller::DaemonOwned {
                launcher: LauncherScope::unbound(),
            });
            context.session_id = None;
            context.project_id = None;
        },
    )?
    else {
        return Ok(());
    };
    assert_eq!(result.response["state"], "exited", "{}", result.response);
    assert_eq!(result.ops(), ["terminate_terminal"]);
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
    let day = dir.path().join(".codex/sessions/2026/12/17");
    std::fs::create_dir_all(&day)?;
    let path = day.join("transcript.jsonl");
    std::fs::write(&path, "first\nsecond\nthird\n")?;
    let Some(result) = invoke(
        "capture_output",
        json!({"session_id": TARGET, "lines": 2}),
        State::Transcript {
            home: dir.path(),
            machine: MACHINE,
            source: "codex",
            path: &path,
        },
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

#[cfg(unix)]
#[test]
fn capture_output_refuses_a_transcript_outside_its_own_folder() -> Result<()> {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir()?;
    let home = dir.path();
    let month = home.join(".codex/sessions/2026/12");
    let owned = month.join("17/owned.jsonl");
    let outside = home.join("elsewhere/secret.jsonl");
    let claude = home.join(".claude/projects/project/secret.jsonl");
    for file in [&owned, &outside, &claude] {
        std::fs::create_dir_all(file.parent().expect("a fixture folder"))?;
        std::fs::write(file, "private text\n")?;
    }
    let linked_file = month.join("17/linked.jsonl");
    symlink(&outside, &linked_file)?;
    symlink(home.join("elsewhere"), month.join("18"))?;
    let linked_folder = month.join("18/secret.jsonl");

    let mut outcomes = Vec::new();
    for (case, machine, source, path) in [
        ("linked file", MACHINE, "codex", &linked_file),
        ("linked folder", MACHINE, "codex", &linked_folder),
        ("another machine", OTHER_MACHINE, "codex", &owned),
        ("another provider", MACHINE, "codex", &claude),
        ("unknown source", MACHINE, "unknown", &owned),
        ("missing root", MACHINE, "grok", &owned),
    ] {
        assert!(path.is_file(), "{case}: the stored path leads to a file");
        let Some(result) = invoke(
            "capture_output",
            json!({"session_id": TARGET, "lines": 2}),
            State::Transcript {
                home,
                machine,
                source,
                path,
            },
            [],
        )?
        else {
            return Err(anyhow!("this row needs the test hub"));
        };
        outcomes.push((case, result.response));
    }
    let refused = json!({
        "success": false, "error_code": "no_live_pane_or_transcript",
        "error": format!("No live managed terminal for session {TARGET}"),
        "transcript_error": "transcript_not_found",
    });
    let expected: Vec<_> = outcomes
        .iter()
        .map(|(case, _)| (*case, refused.clone()))
        .collect();
    assert_eq!(outcomes, expected);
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

/// Unbound, the terminal tools' transcripts are none, and a capture refuses them as it refuses
/// an absent source. Only the first bind takes.
#[test]
fn terminal_transcripts_refuse_unbound_and_bind_once() -> Result<()> {
    let holder = super::TerminalTranscripts::default();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let stored = super::transcript::Stored {
        machine: Uuid::from_u128(1),
        source: "codex",
        path: Some("/absent/transcript.jsonl"),
    };
    let unbound = runtime.block_on(super::transcript::capture(
        Some(stored),
        10,
        holder.current(),
    ));
    assert_eq!(unbound, Err("transcript_not_found".to_owned()));
    let bound = |hub: u128| -> HubTranscriptsSource {
        let transcripts = HubTranscripts {
            hub: Uuid::from_u128(hub),
            folders: TranscriptFolders::new(Path::new("/absent"), None),
        };
        Arc::new(move || Some(transcripts.clone()))
    };
    holder.bind(bound(1));
    holder.bind(bound(2));
    assert_eq!(
        holder.current().map(|transcripts| transcripts.hub),
        Some(Uuid::from_u128(1))
    );
    Ok(())
}
