//! R6 (#27021): a detached replay of a tool hook through the production door writes the call's
//! progress rows, its open tool error increment and its inherited-TTY subagent count once per
//! call id, the request id the door takes from the delivery. Each row first proves (K3) that a
//! replayed tool delivery reaches the bound tool lanes; a door refusal there is a MISMATCH.
//!
//! Python counterparts: `ProgressTracker.record_event` (progress_tracker.py:339),
//! `track_tool_outcome` (tool_error_tracker.py:378) and `_ensure_bound_grok_native_subagent`
//! (_agent.py:110) write on every delivery, replay included (python-differences row A2).

use anyhow::{Context as _, Result, anyhow, ensure};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::process_identity::process_birth_identity;
use gobby_ingress::adapter_execution::AdapterExecution;
use serde_json::{Map, Value, json};

use super::super::{Delivery, HUB, PROJECT, Parts, Recorder, SESSION, allow, binding};
use super::tool::{CALL, Claimed, bash};

const TERMINAL: &str = "4d5e6f70-8192-4a3b-9c4d-5e6f70819204";

/// One delivery of `input` as `hook_type` from `source` through the door, replayed or live.
fn deliver(
    claimed: &Claimed,
    source: &'static str,
    hook_type: &'static str,
    input: Value,
    envelope: &str,
    replayed: bool,
) -> Result<Map<String, Value>> {
    let mut delivery = Delivery::claude(hook_type, EpochScope::Local, input)
        .source(source)
        .envelope(envelope);
    if source == "claude" {
        delivery = delivery.header(SESSION);
    }
    let mut admitted = delivery.admitted();
    admitted.replayed = replayed;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let execution = binding(&claimed.hub, Parts::with(&Recorder::new(allow)));
    Ok(runtime
        .block_on(execution.execute(admitted))
        .map_err(|error| anyhow!("MISMATCH: the door refused the delivery: {error:?}"))?
        .response)
}

/// (tool starts, completions) in the session's `loop_progress`.
fn progress(claimed: &Claimed) -> Result<(i64, i64)> {
    let row = connect_readwrite_without_grant(claimed.hub.database.url())?.query_one(
        "SELECT COUNT(*) FILTER (WHERE progress_type = 'tool_started'),
                COUNT(*) FILTER (WHERE progress_type <> 'tool_started')
         FROM loop_progress WHERE session_id = $1::text::uuid",
        &[&SESSION],
    )?;
    Ok((row.try_get(0)?, row.try_get(1)?))
}

fn error_count(claimed: &Claimed) -> Result<Value> {
    Ok(claimed.variables()?["open_tool_errors"][0]["count"].clone())
}

/// A failed Claude Bash call `call`, with the failure text Claude sends.
fn failed(claimed: &Claimed, call: &str) -> Value {
    let mut body = claimed.claude(
        "PostToolUseFailure",
        "Bash",
        bash("cargo test -p fixture"),
        Some(call),
    );
    body["error"] = json!("exit status 101");
    body
}

/// #27445. A refusal quotes the token of the call. The CLI reports a tool called by its own name
/// with that text, and the session's record of open tool errors must not hold the token.
#[test]
fn a_refused_call_reported_by_its_own_name_is_stored_without_its_token() -> Result<()> {
    const REFUSED: &str = "synthetic-refused-value";
    let claimed = Claimed::new("claude")?;
    let mut post = claimed.claude(
        "PostToolUseFailure",
        "mcp__synthetic__decide",
        json!({"token": REFUSED}),
        Some(CALL),
    );
    post["error"] = json!(format!("Invalid or already used approval token: {REFUSED}"));
    deliver(
        &claimed,
        "claude",
        "post-tool-use-failure",
        post,
        "n-1766200000009-refused",
        false,
    )?;
    let variables = claimed.variables()?;
    let stored = &variables["open_tool_errors"][0]["error"];
    ensure!(
        *stored == json!("Invalid or already used approval token: [REDACTED]"),
        "the stored error is {stored}"
    );
    ensure!(
        !variables.to_string().contains(REFUSED),
        "a session variable holds the token: {variables}"
    );
    Ok(())
}

/// R6. A replayed Claude Bash call leaves one start, one completion and one error increment.
#[test]
fn a_replayed_tool_call_writes_its_progress_and_error_once() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    let input = bash("cargo test -p fixture");
    let fresh = claimed.claude("PreToolUse", "Bash", input.clone(), Some("call-fresh"));
    deliver(
        &claimed,
        "claude",
        "pre-tool-use",
        fresh,
        "n-1766200000000-fresh",
        true,
    )?;
    ensure!(
        progress(&claimed)? == (1, 0),
        "MISMATCH (K3): a replayed tool delivery did not reach the bound tool lanes: {:?}",
        progress(&claimed)?
    );

    let pre = claimed.claude("PreToolUse", "Bash", input, Some(CALL));
    for replayed in [false, true] {
        deliver(
            &claimed,
            "claude",
            "pre-tool-use",
            pre.clone(),
            "n-1766200000001-pre",
            replayed,
        )?;
    }
    let post = failed(&claimed, CALL);
    deliver(
        &claimed,
        "claude",
        "post-tool-use-failure",
        post.clone(),
        "n-1766200000002-post",
        false,
    )?;
    ensure!(
        error_count(&claimed)? == 1,
        "MISMATCH: guard: the original failure counted {}",
        error_count(&claimed)?
    );
    deliver(
        &claimed,
        "claude",
        "post-tool-use-failure",
        post,
        "n-1766200000002-post",
        true,
    )?;

    assert_eq!(
        (progress(&claimed)?, error_count(&claimed)?),
        ((2, 1), json!(1)),
        "(starts, completions) and error count after replaying {CALL}"
    );
    Ok(())
}

/// S1 (23402). The call id comes from the door: a payload whose verification_execution_id names
/// an already counted call, on a new door call id, is counted.
#[test]
fn a_payload_verification_id_never_stands_in_for_the_door_call_id() -> Result<()> {
    let claimed = Claimed::new("claude")?;
    deliver(
        &claimed,
        "claude",
        "post-tool-use-failure",
        failed(&claimed, CALL),
        "n-1766200000010-a",
        false,
    )?;
    ensure!(
        error_count(&claimed)? == 1,
        "MISMATCH: guard: the first failure counted"
    );

    let mut spoof = failed(&claimed, "call-2");
    spoof["verification_execution_id"] = json!(CALL);
    deliver(
        &claimed,
        "claude",
        "post-tool-use-failure",
        spoof,
        "n-1766200000011-b",
        false,
    )?;

    assert_eq!(
        (error_count(&claimed)?, progress(&claimed)?.1),
        (json!(2), 2),
        "a payload verification_execution_id suppressed a new door call"
    );
    Ok(())
}

/// The Grok child's session row and live native terminal (G1 in lanes/tool.rs).
fn grok_child(claimed: &Claimed) -> Result<Value> {
    let birth = process_birth_identity(std::process::id()).context("this process's birth")?;
    let context = json!({
        "gobby_terminal_id": TERMINAL,
        "parent_pid": std::process::id(),
        "parent_create_time": birth.created_at,
    });
    let mut admin = connect_readwrite_without_grant(claimed.hub.database.url())?;
    admin.execute(
        "UPDATE sessions SET terminal_context = $2::text::jsonb, session_type = 'terminal',
             status = 'active'
         WHERE id = $1::text::uuid",
        &[&SESSION, &context.to_string()],
    )?;
    admin.execute(
        "INSERT INTO terminals (id, backend, ownership, state, spawn_key, machine_id,
             locator, locator_key, host_epoch, rows, cols, project_id, session_id)
         VALUES ($1::text::uuid, 'native', 'gobby', 'live', 'replay-terminal',
             $2::text::uuid, '{\"host_terminal_id\":\"replay-terminal\"}', 'replay-terminal',
             'replay-epoch', 24, 80, $3::text::uuid, $4::text::uuid)",
        &[&TERMINAL, &HUB, &PROJECT, &SESSION],
    )?;
    Ok(context)
}

/// A Grok child's tool call `call`.
fn grok_call(claimed: &Claimed, context: &Value, call: &str) -> Value {
    json!({
        "sessionId": "grok-child",
        "cwd": claimed.root,
        "machine_id": HUB,
        "hook_event_name": "PreToolUse",
        "toolName": "Read",
        "toolUseId": call,
        "tool_input": {"file_path": "README.md"},
        "terminal_context": context,
    })
}

/// The subagent ended: counter and flag back to zero, other variables kept.
fn end(claimed: &Claimed) -> Result<()> {
    connect_readwrite_without_grant(claimed.hub.database.url())?.execute(
        "UPDATE session_variables
         SET variables = variables || '{\"subagent_count\": 0, \"is_subagent\": false}'::jsonb
         WHERE session_id = $1::text::uuid",
        &[&SESSION],
    )?;
    Ok(())
}

fn counters(claimed: &Claimed) -> Result<(Value, Value)> {
    let variables = claimed.variables()?;
    Ok((
        variables["subagent_count"].clone(),
        variables["is_subagent"].clone(),
    ))
}

/// R6. A Grok child's counting call replayed after the subagent ended counts nothing.
#[test]
fn a_replayed_grok_child_call_counts_its_subagent_once() -> Result<()> {
    let claimed = Claimed::new("grok")?;
    let context = grok_child(&claimed)?;
    let counted = (json!(1), json!(true));
    let ended = (json!(0), json!(false));
    let call = grok_call(&claimed, &context, "grok-call-1");
    deliver(
        &claimed,
        "grok",
        "pre_tool_use",
        call.clone(),
        "n-1766200000020-grok",
        false,
    )?;
    ensure!(
        counters(&claimed)? == counted,
        "MISMATCH: guard: the original call counted {:?}",
        counters(&claimed)?
    );
    end(&claimed)?;
    let fresh = grok_call(&claimed, &context, "grok-call-0");
    deliver(
        &claimed,
        "grok",
        "pre_tool_use",
        fresh,
        "n-1766200000021-fresh",
        true,
    )?;
    ensure!(
        counters(&claimed)? == counted,
        "MISMATCH (K3): a replayed Grok call did not reach the bound tool lanes: {:?}",
        counters(&claimed)?
    );
    end(&claimed)?;

    deliver(
        &claimed,
        "grok",
        "pre_tool_use",
        call,
        "n-1766200000020-grok",
        true,
    )?;

    assert_eq!(
        counters(&claimed)?,
        ended,
        "the replay of grok-call-1 after the subagent ended counted again"
    );
    Ok(())
}
