//! Terminal tools act only on the pane bound to the target session. A pane named only in the
//! session's stored `terminal_context` is never captured, gated or typed into, and the write goes
//! to the pane that was bound when the gate ran.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use gobby_core::api_key_format;
use gobby_core::mcp::ToolRegistry;
use gobby_core::postgres_pool::Pool;
use gobby_sessions::transcript_service::HubTranscriptsSource;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{
    Answer, MACHINE, PROJECT, RUN, State, TARGET, TERMINAL, ToolResult, WORKER_REPLY_BUDGET,
    database, family_with, invoke_with, pool_for, rig, send_keys_arguments, verified_context,
};
use crate::lifecycle::worker_ops::WorkerOps;

/// A second pane on the fixture machine and project.
const OTHER_TERMINAL: &str = "26000000-0000-4000-8000-0000000000a1";

/// Python's refusal for a target with no live terminal (_terminal_send_keys_gate.py:38, :82-83,
/// :352).
const NO_LIVE_TERMINAL: &str = "send_keys refused: the target has no live terminal. \
    Use gobby-agents:send_message for cross-session communication.";

/// Makes the target a terminal seat whose stored context names `TERMINAL`.
fn terminal_seat() -> String {
    format!(
        "UPDATE sessions SET session_type = 'terminal',
             terminal_context = '{{\"gobby_terminal_id\": \"{TERMINAL}\"}}'::jsonb
         WHERE id = '{TARGET}'"
    )
}

/// A live pane with the given id and keys on the fixture machine and project, bound to
/// `session` or to nothing.
fn pane(id: &str, suffix: &str, session: Option<&str>) -> String {
    let session = session.map_or_else(|| "NULL".to_owned(), |id| format!("'{id}'"));
    format!(
        "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id, locator,
           locator_key, host_epoch, rows, cols, project_id, session_id)
         VALUES ('{id}', 'native', 'gobby', 'live', 'fixture-spawn-{suffix}', '{MACHINE}',
           '{{\"host_terminal_id\":\"fixture-host-{suffix}\"}}', 'fixture-host-{suffix}',
           'fixture-host-epoch', 24, 80, '{PROJECT}', {session})"
    )
}

/// A terminal seat whose stored context names a live, same-project pane that no session holds.
fn unbound_seat() -> String {
    format!("{}; {}", terminal_seat(), pane(TERMINAL, "unbound", None))
}

fn snapshot() -> Answer {
    Answer::Reply(
        json!({"_type": "SnapshotResult", "text": "captured", "truncated": false,
        "dropped_bytes": null, "total_bytes": null}),
    )
}

fn captured() -> Value {
    json!({"success": true, "output": "captured", "via": "native", "truncated": false,
        "dropped_bytes": null, "total_bytes": null})
}

fn no_live_terminal() -> Value {
    json!({"success": false, "error_code": "send_keys_no_live_terminal",
        "error": NO_LIVE_TERMINAL, "recovery": null, "idempotency_key": "fixture-key"})
}

fn unconfirmed() -> Value {
    json!({"success": false, "error_code": "send_keys_target_unconfirmed",
        "error": "The target's terminal could not be confirmed", "idempotency_key": "fixture-key"})
}

fn delivered() -> Value {
    json!({"success": true, "idempotency_key": "fixture-key"})
}

/// R1: a pane the stored context names but nobody binds is never captured. The call falls
/// through to the transcript, which this target lacks.
#[test]
fn capture_output_never_reads_a_pane_only_the_stored_context_names() -> Result<()> {
    let Some(result) = invoke_with(
        "capture_output",
        json!({"session_id": TARGET, "lines": 6}),
        State::Sessions,
        [snapshot()],
        &unbound_seat(),
        |_| {},
    )?
    else {
        return Ok(());
    };
    let response = &result.response;
    assert_eq!(result.ops(), Vec::<&str>::new(), "{response}");
    assert_eq!(response["success"], false, "{response}");
    assert_eq!(response["error_code"], "no_live_pane_or_transcript");
    Ok(())
}

/// R2 (control): the pane bound to the terminal seat is captured.
#[test]
fn capture_output_reads_the_pane_bound_to_a_terminal_seat() -> Result<()> {
    let Some(result) = invoke_with(
        "capture_output",
        json!({"session_id": TARGET, "lines": 6}),
        State::LiveTerminal,
        [snapshot()],
        &terminal_seat(),
        |_| {},
    )?
    else {
        return Ok(());
    };
    assert_eq!(result.response, captured());
    assert_eq!(result.ops(), ["capture_terminal"]);
    Ok(())
}

/// R5: send_keys to a terminal seat with no bound pane answers the gate's own refusal, with no
/// gate op and no write.
#[test]
fn send_keys_refuses_a_seat_whose_only_pane_is_the_stored_context() -> Result<()> {
    let Some(result) = invoke_with(
        "send_keys",
        send_keys_arguments(),
        State::Sessions,
        [
            Answer::Reply(Value::Null),
            Answer::Reply(json!({"_type": "Delivered"})),
        ],
        &unbound_seat(),
        |_| {},
    )?
    else {
        return Ok(());
    };
    assert_eq!(result.response, no_live_terminal());
    assert_eq!(result.ops(), Vec::<&str>::new());
    Ok(())
}

/// R6: a clearing key takes the same refusal, so no unbound pane's composer is drained.
#[test]
fn send_keys_never_clears_the_composer_of_a_pane_only_the_stored_context_names() -> Result<()> {
    let Some(result) = invoke_with(
        "send_keys",
        json!({"session_id": TARGET, "keys": "ctrl_u", "literal": false,
            "idempotency_key": "fixture-key"}),
        State::Sessions,
        [Answer::Reply(json!({"_type": "ComposerCleared"}))],
        &unbound_seat(),
        |_| {},
    )?
    else {
        return Ok(());
    };
    assert_eq!(result.response, no_live_terminal());
    assert_eq!(result.ops(), Vec::<&str>::new());
    Ok(())
}

/// R7: send_wake checks the recipient policy, then takes the same refusal.
#[test]
fn send_wake_refuses_a_seat_whose_only_pane_is_the_stored_context() -> Result<()> {
    let Some(result) = invoke_with(
        "send_wake",
        json!({"session_id": TARGET}),
        State::Sessions,
        [
            Answer::Reply(json!({"_type": "RecipientPolicy", "withheld": []})),
            Answer::Reply(Value::Null),
            Answer::Reply(json!({"_type": "Delivered"})),
        ],
        &unbound_seat(),
        |_| {},
    )?
    else {
        return Ok(());
    };
    // send_wake takes no idempotency key, so the call generates one.
    let mut response = result.response.clone();
    let generated = response
        .as_object_mut()
        .and_then(|fields| fields.remove("idempotency_key"));
    assert!(generated.is_some_and(|key| key.is_string()), "{response}");
    let mut expected = no_live_terminal();
    if let Some(fields) = expected.as_object_mut() {
        fields.remove("idempotency_key");
    }
    assert_eq!(response, expected);
    assert_eq!(result.ops(), ["recipient_policy"]);
    Ok(())
}

/// R8 (control): with the pane bound, the gate runs with its usual fields and the write goes to
/// the bound pane.
#[test]
fn send_keys_writes_to_the_pane_bound_to_a_terminal_seat() -> Result<()> {
    let Some(result) = invoke_with(
        "send_keys",
        send_keys_arguments(),
        State::LiveTerminal,
        [
            Answer::Reply(Value::Null),
            Answer::Reply(json!({"_type": "Delivered"})),
        ],
        &terminal_seat(),
        |_| {},
    )?
    else {
        return Ok(());
    };
    assert_eq!(result.response, delivered());
    assert_eq!(result.ops(), ["send_keys_target_refusal", "write_terminal"]);
    let mut gate_fields: Vec<&str> = result.frames[0]
        .1
        .as_object()
        .map(|params| params.keys().map(String::as_str).collect())
        .unwrap_or_default();
    gate_fields.sort_unstable();
    assert_eq!(
        gate_fields,
        [
            "clear_held",
            "composer_gate",
            "session_id",
            "terminal_context"
        ]
    );
    assert_eq!(result.frames[1].1["request"]["terminal_id"], TERMINAL);
    Ok(())
}

/// Runs `sql` as the owning login role on a pooled connection.
async fn as_owner(pool: &Pool, sql: &str) -> Result<()> {
    pool.get()
        .await?
        .batch_execute(&format!("RESET ROLE; {sql}; SET ROLE gobby_daemon_runtime"))
        .await?;
    Ok(())
}

/// send_keys to the bound terminal seat, with `between` run while the gate op is held.
fn send_keys_rebound_during_the_gate(
    between: &str,
    arguments: Value,
    gate_reply: Value,
) -> Result<Option<ToolResult>> {
    let key = api_key_format::generate();
    let Some(run) = database(&key, State::LiveTerminal)? else {
        return Ok(None);
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async {
        let pool = pool_for(&run)?;
        let context = verified_context(Arc::clone(&pool), &key).await?;
        as_owner(&pool, &terminal_seat()).await?;
        let script = rig([
            Answer::Held(gate_reply),
            Answer::Reply(json!({"_type": "Delivered"})),
        ]);
        let ops = WorkerOps::new(watch::channel(Some(script.ops.clone())).1);
        let source: HubTranscriptsSource = Arc::new(|| None);
        let registry = ToolRegistry::new(vec![family_with(
            Arc::clone(&pool),
            ops,
            source,
            WORKER_REPLY_BUDGET,
        )])?;
        let call = registry.call("gobby-sessions", "send_keys", context, arguments);
        let rebind = async {
            tokio::time::timeout(WORKER_REPLY_BUDGET, async {
                while !script
                    .worker
                    .ops()
                    .iter()
                    .any(|op| op == "send_keys_target_refusal")
                {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .map_err(|_| anyhow!("the gate op never reached the worker"))?;
            as_owner(&pool, between).await?;
            script.worker.release();
            anyhow::Ok(())
        };
        let (response, rebound) = tokio::join!(call, rebind);
        rebound?;
        Ok(Some(ToolResult {
            response: response?,
            frames: script.worker.frames(),
        }))
    })
}

/// R9: a binding that changes while the gate runs refuses the write: the pane rebound to
/// another terminal, and the pane released with nothing bound.
#[test]
fn send_keys_refuses_a_binding_that_changed_during_the_gate() -> Result<()> {
    let rebound = format!(
        "UPDATE terminals SET session_id = NULL WHERE id = '{TERMINAL}'; {}",
        pane(OTHER_TERMINAL, "rebound", Some(TARGET))
    );
    let released = format!("UPDATE terminals SET session_id = NULL WHERE id = '{TERMINAL}'");
    let mut outcomes = Vec::new();
    for (case, between) in [("rebound", rebound), ("released", released)] {
        let Some(result) =
            send_keys_rebound_during_the_gate(&between, send_keys_arguments(), Value::Null)?
        else {
            return Ok(());
        };
        let ops: Vec<String> = result.ops().into_iter().map(str::to_owned).collect();
        outcomes.push((case, result.response, ops));
    }
    let gate_only = vec!["send_keys_target_refusal".to_owned()];
    assert_eq!(
        outcomes,
        [
            ("rebound", unconfirmed(), gate_only.clone()),
            ("released", unconfirmed(), gate_only),
        ]
    );
    Ok(())
}

#[test]
fn send_keys_refuses_a_clear_result_after_the_target_binding_is_removed() -> Result<()> {
    let released = format!("UPDATE terminals SET session_id = NULL WHERE id = '{TERMINAL}'");
    let Some(result) = send_keys_rebound_during_the_gate(
        &released,
        json!({"session_id": TARGET, "keys": "ctrl_u", "literal": false, "idempotency_key": "fixture-key"}),
        json!({"_type": "ComposerCleared"}),
    )?
    else {
        return Ok(());
    };
    assert_eq!(result.ops(), ["send_keys_target_refusal"]);
    assert_eq!(
        result.response,
        unconfirmed(),
        "a clear result cannot authorize success after the target loses its binding"
    );
    Ok(())
}

#[cfg(unix)]
fn invoke_release_composer(state: State<'_>, after_auth: &str) -> Result<Option<ToolResult>> {
    use tokio::io::AsyncWriteExt;
    use tokio::sync::mpsc;

    use crate::front_door::sessions::{composer_worker, tools};
    use crate::lifecycle::worker_channel::{WorkerLink, read_frame};
    use crate::lifecycle::worker_exchange::ExchangeDriver;
    use crate::lifecycle::worker_handshake::{WorkerChannel, WorkerSession};
    use crate::lifecycle::worker_ops::{StopFlag, WorkerOpClient, tests::FakeWorker};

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
        as_owner(&pool, after_auth).await?;
        let (link, mut peer) = WorkerLink::test_pair()?;
        let worker = FakeWorker::answering([Answer::Reply(json!(TERMINAL))]);
        let (retire, _retires) = mpsc::unbounded_channel();
        let session = WorkerSession::new(7).expect("fixture generation is nonzero");
        let (driver, client) = ExchangeDriver::spawn(link, session, retire.clone());
        let ops = WorkerOpClient::new(client, driver.generation(), StopFlag::new(), retire);
        let ops = WorkerOps::new(watch::channel(Some(ops)).1);
        let family = tools(&pool).with_composer_release(composer_worker(ops, Arc::clone(&pool)));
        let registry = ToolRegistry::new(vec![Box::new(family)])?;
        let call = registry.call(
            "gobby-sessions",
            "release_composer",
            context,
            json!({"session_id": TARGET}),
        );
        let mut fake = worker.clone();
        let reply = async {
            let request = read_frame(&mut peer, 64 * 1024)
                .await
                .map_err(|_| anyhow!("read fixture request"))?;
            let reply = fake
                .exchange(&request, 64 * 1024)
                .await
                .map_err(|_| anyhow!("prepare fixture reply"))?;
            peer.write_u32(u32::try_from(reply.len())?).await?;
            peer.write_all(&reply).await?;
            Ok::<(), anyhow::Error>(())
        };
        let response = tokio::time::timeout(WORKER_REPLY_BUDGET, async {
            tokio::pin!(call);
            tokio::select! {
                response = &mut call => Ok(response?),
                result = reply => {
                    result?;
                    Ok::<_, anyhow::Error>(call.await?)
                }
            }
        })
        .await??;
        Ok(Some(ToolResult {
            response,
            frames: worker.frames(),
        }))
    })
}

#[cfg(unix)]
#[test]
fn release_composer_refuses_the_terminal_named_only_in_context() -> Result<()> {
    let Some(result) = invoke_release_composer(State::Sessions, &unbound_seat())? else {
        return Ok(());
    };
    assert_eq!(
        result.response,
        json!({"success": false, "error_code": "no_live_terminal", "error": format!("Session {TARGET} has no live terminal")}),
        "release must refuse when only the stored context names the terminal"
    );
    assert!(
        result.frames.is_empty(),
        "unbound release must have no effect"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn release_composer_accepts_the_terminal_bound_to_the_target() -> Result<()> {
    let Some(result) = invoke_release_composer(State::LiveTerminal, &terminal_seat())? else {
        return Ok(());
    };
    assert_eq!(
        result.response,
        json!({"success": true, "session_id": TARGET, "terminal_id": TERMINAL})
    );
    assert_eq!(result.ops(), ["release_composer"]);
    Ok(())
}

/// R10: a binding read that fails before the gate refuses with no gate op and no write.
#[test]
fn send_keys_refuses_an_unreadable_binding_before_the_gate() -> Result<()> {
    let Some(result) = invoke_with(
        "send_keys",
        send_keys_arguments(),
        State::LiveTerminal,
        [
            Answer::Reply(Value::Null),
            Answer::Reply(json!({"_type": "Delivered"})),
        ],
        &format!(
            "{}; ALTER TABLE terminals RENAME TO terminals_unreadable",
            terminal_seat()
        ),
        |_| {},
    )?
    else {
        return Ok(());
    };
    assert_eq!(result.response, unconfirmed());
    assert_eq!(result.ops(), Vec::<&str>::new());
    Ok(())
}

/// R12 (control): a run-owned pane bound to the target session is captured and typed into.
#[test]
fn terminal_tools_reach_a_run_owned_pane_bound_to_the_session() -> Result<()> {
    let run_owned = format!(
        "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt, status)
         VALUES ('{RUN}', '{MACHINE}', '{TARGET}', 'claude', 'fixture', 'running');
         UPDATE terminals SET agent_run_id = '{RUN}' WHERE id = '{TERMINAL}'"
    );
    let Some(capture) = invoke_with(
        "capture_output",
        json!({"session_id": TARGET, "lines": 6}),
        State::LiveTerminal,
        [snapshot()],
        &run_owned,
        |_| {},
    )?
    else {
        return Ok(());
    };
    let Some(send) = invoke_with(
        "send_keys",
        send_keys_arguments(),
        State::LiveTerminal,
        [
            Answer::Reply(Value::Null),
            Answer::Reply(json!({"_type": "Delivered"})),
        ],
        &run_owned,
        |_| {},
    )?
    else {
        return Ok(());
    };
    assert_eq!(
        (&capture.response, capture.ops()),
        (&captured(), vec!["capture_terminal"])
    );
    assert_eq!(
        (&send.response, send.ops()),
        (
            &delivered(),
            vec!["send_keys_target_refusal", "write_terminal"]
        )
    );
    assert_eq!(send.frames[1].1["request"]["terminal_id"], TERMINAL);
    Ok(())
}
