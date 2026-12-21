//! The S-b2b door-through chain: every row drives the production door (`HookExecution`) and pins
//! what the composed path (chain points 0-5 and 3a, the DoorRuleDriver) answers, as Python does.
//! The driver-level twins of the T1/T5 pins live with S-b2a; these prove the door reaches them.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, ensure};
use axum::body::Body;
use axum::http::Request;
use chrono::{DateTime, Utc};
use gobby_core::admission::{AgentClaims, PeerClaimant, ProcessStart, VerifiedSocketPeer};
use gobby_core::api_key_format;
use gobby_core::capability_signing_key::ensure_capability_signing_key;
use gobby_core::family::{ConfigEpoch, Extensions as ContextExtensions};
use gobby_core::git_child::{GitExit, run_git};
use gobby_core::hook_ledger::{EpochScope, Ledger};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::HookExecution;
use gobby_daemon::front_door::hook_execution::lanes::{
    CompactionDelivery, CompactionPart, HoldInput, HoldOpen, LaneOverrides, PromptPorts,
    RuleBypass, ServerNameSuggestions,
};
use gobby_daemon::hook_deferred_activation::UnboundStep;
use gobby_daemon::hook_handlers::compaction::CompactionPorts;
use gobby_daemon::websocket::broker::BroadcastBroker;
use gobby_ingress::adapter_execution::{
    AdapterExecution, AdapterExecutionError, AdapterExecutionPort, AdapterOutcome,
};
use gobby_ingress::encodes_denial;
use gobby_ingress::handlers::agent::skill_hint::{InstalledSkillTriggers, SkillHintSource};
use gobby_ingress::pipeline::DispatchError;
use gobby_ingress::pipeline::compaction::{BoundaryQuery, BoundaryScan, CompactionReader};
use gobby_ingress::seams::HandlerError;
use gobby_ingress::sessions::lookup::BoundSession;
use gobby_ingress::{Door, Replay, ReplayOutcome};
use gobby_sessions::execution_chain::validate_functions_exec_wrapper;
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_sessions::model::SessionRow;
use gobby_workflows::engine::driver::{
    DriverError, DriverInput, DriverOutcome, OutcomeSnapshot, RuleDriver,
};
use gobby_workflows::event::{HookEvent, HookResponse};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::lanes::webhooks::Observer;
use super::saved_results::claims;
use super::{
    Built, Checkouts, DENY_REASON, Delivery, EXTERNAL, HUB, Hub, NODE, NODE_PROJECT, PROJECT,
    Parts, Recorder, SESSION, admitted, allow, binding, claude_render_for, codex_port, deny,
    hub_registration, hub_tool_call, identity, node, run, session_counts, session_text,
    unavailable, unverified, uuid,
};
use crate::hooks_ingress::{
    DoorParts, Home, PEER, RemoteKey, delivery, door_with, hook_post, known_key, observe,
    session_post,
};

#[path = "chain/after_dispatch.rs"]
mod after_dispatch;
#[path = "chain/shared_worker.rs"]
mod shared_worker;

/// Python's T1 refusal head (src/gobby/hooks/event_handlers/_tool.py:76-81).
const T1_HEAD: &str = "Shell command blocked before execution: Gobby cannot prove its working \
                       directory and the command is not proven read-only. ";
/// The hub's retry (_tool.py:71-73, `node_origin()` false).
const T1_RETRY_HUB: &str = "Retry with one exec_command per functions.exec cell: a single call \
                            whose cmd and absolute workdir are literal strings in that cell's \
                            source; do not use load() or a variable for workdir.";
/// The node's retry (_tool.py:67-70, `node_origin()` true).
const T1_RETRY_NODE: &str = "On this node, retry with a command beginning cd \
                             '/absolute/task/worktree' && followed by one command, with no \
                             additional directory changes or subshells.";

const NODE_SESSION: &str = "22222222-3333-4444-8555-666666666666";

/// A native Codex Bash call with no workdir: the adapter can prove no cwd for it.
fn codex_bash(cwd: &str, machine: &str, command: &str) -> Value {
    json!({
        "session_id": EXTERNAL,
        "cwd": cwd,
        "machine_id": machine,
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "tool_input": {"command": command},
    })
}

/// One Codex delivery through the door over a bound session, with `pass` as the rule pass.
fn codex_door(
    hub: &Hub,
    pass: &Arc<Recorder>,
    scope: EpochScope,
    session: &str,
    input: Value,
) -> Result<Map<String, Value>> {
    codex_door_with(hub, pass, scope, session, input, None)
}

/// [`codex_door`] with the lane parts `lanes` replaces.
fn codex_door_with(
    hub: &Hub,
    pass: &Arc<Recorder>,
    scope: EpochScope,
    session: &str,
    input: Value,
    lanes: Option<Arc<dyn LaneOverrides>>,
) -> Result<Map<String, Value>> {
    let built: Built = Arc::default();
    let parts = Parts {
        codex: Some(codex_port(&built)),
        lanes,
        ..Parts::with(pass)
    };
    let mut delivery = Delivery::claude("PreToolUse", scope, input).header(session);
    delivery.source = "codex";
    let outcome = run(&binding(hub, parts), &delivery)?;
    Ok(outcome
        .map_err(|error| anyhow!("door refused: {error:?}"))?
        .response)
}

fn reason(response: &Map<String, Value>) -> Option<&str> {
    response.get("reason").and_then(Value::as_str)
}

fn denied(response: &Map<String, Value>) -> bool {
    response
        .get("hookSpecificOutput")
        .and_then(|output| output.get("permissionDecision"))
        .and_then(Value::as_str)
        == Some("deny")
}

/// Pin 1 (FAIL at RED: the door runs no T1). An unproven-cwd, non-read-only Bash call blocks
/// with Python's text after the rule pass allowed it.
#[test]
fn pin1_an_unproven_cwd_write_blocks_with_pythons_text() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "codex", PROJECT)?;
    let pass = Recorder::new(allow);
    let input = codex_bash(&hub.project_dir, HUB, "touch notes.txt");

    let response = codex_door(&hub, &pass, EpochScope::Local, SESSION, input)?;

    assert!(pass.seen().is_some(), "the rule pass runs before T1");
    assert!(denied(&response), "T1 denies: {response:?}");
    assert_eq!(
        reason(&response),
        Some(format!("{T1_HEAD}{T1_RETRY_HUB}").as_str())
    );
    Ok(())
}

/// Pin 2 (PASS guard). The read-only variant is not refused.
#[test]
fn pin2_an_unproven_cwd_read_only_call_passes() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "codex", PROJECT)?;
    let pass = Recorder::new(allow);
    let input = codex_bash(&hub.project_dir, HUB, "ls");

    let response = codex_door(&hub, &pass, EpochScope::Local, SESSION, input)?;

    assert!(!denied(&response), "a read-only call passes: {response:?}");
    assert_eq!(reason(&response), None);
    Ok(())
}

/// Pin 3 (PASS guard). A rule block outranks T1: the rule's reason, never T1's.
#[test]
fn pin3_a_rule_block_outranks_t1() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "codex", PROJECT)?;
    let pass = Recorder::new(deny);
    let input = codex_bash(&hub.project_dir, HUB, "touch notes.txt");

    let response = codex_door(&hub, &pass, EpochScope::Local, SESSION, input)?;

    assert!(denied(&response), "{response:?}");
    assert_eq!(reason(&response), Some(DENY_REASON));
    Ok(())
}

/// Pin 6 (FAIL at RED). The retry text follows the admitted scope, never the payload: a node
/// delivery gets the node retry even when its payload names the hub machine.
#[test]
fn pin6_the_retry_text_follows_the_admitted_scope() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(NODE_SESSION, EXTERNAL, NODE, "codex", NODE_PROJECT)?;
    let pass = Recorder::new(allow);
    let node_retry = format!("{T1_HEAD}{T1_RETRY_NODE}");
    let mut input = codex_bash("/srv/node-app", NODE, "touch notes.txt");
    // A node hook that names a conversation is refused before T1.
    if let Some(input) = input.as_object_mut() {
        input.remove("session_id");
    }

    let admitted = codex_door(&hub, &pass, node()?, NODE_SESSION, input.clone())?;
    assert_eq!(reason(&admitted), Some(node_retry.as_str()), "node retry");

    input["machine_id"] = json!(HUB);
    let spoofed = codex_door(&hub, &pass, node()?, NODE_SESSION, input)?;
    assert_eq!(
        reason(&spoofed),
        Some(node_retry.as_str()),
        "a payload machine id never picks the retry"
    );
    Ok(())
}

/// Pin 4 (FAIL at RED on the denial). A T1 refusal returns before Python records the tool start
/// (_tool.py:65-82, then `record_tool_start`), so it leaves no `loop_progress` row and a refusal
/// loop never resets the stagnation clock. Until the tool handlers bind, no call writes a row,
/// so the count discriminates only from then on.
#[test]
fn pin4_a_t1_refusal_records_no_tool_start() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "codex", PROJECT)?;
    let pass = Recorder::new(allow);
    let input = codex_bash(&hub.project_dir, HUB, "touch notes.txt");

    let response = codex_door(&hub, &pass, EpochScope::Local, SESSION, input)?;

    assert!(denied(&response), "T1 denies: {response:?}");
    let rows: i64 = connect_readwrite_without_grant(hub.database.url())?
        .query_one(
            "SELECT COUNT(*) FROM loop_progress WHERE session_id = $1::text::uuid",
            &[&SESSION],
        )?
        .get(0);
    assert_eq!(rows, 0, "a refused call records no tool start");
    Ok(())
}

/// Pin 5, the door's half (PASS guard). A wrapper the validator refuses still runs when it comes
/// from a native `PreToolUse` (_tool.py:100-104). Codex has no other before-tool hook, so the
/// refusing half cannot arrive through this door and is pinned on the driver.
#[test]
fn pin5_a_native_functions_exec_skips_the_wrapper_check() -> Result<()> {
    let wrapper = json!("tools.exec_command({cmd: first}); tools.exec_command({cmd: second});");
    assert!(
        validate_functions_exec_wrapper(&wrapper).is_some(),
        "the wrapper is one T5 refuses"
    );
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "codex", PROJECT)?;
    let pass = Recorder::new(allow);
    let mut input = codex_bash(&hub.project_dir, HUB, "");
    input["tool_name"] = json!("functions.exec");
    input["tool_input"] = json!({"arguments": wrapper});

    let response = codex_door(&hub, &pass, EpochScope::Local, SESSION, input)?;

    assert!(pass.seen().is_some(), "the rule pass runs");
    assert!(!denied(&response), "{response:?}");
    assert_eq!(reason(&response), None);
    Ok(())
}

/// A prompt lane that answers a bypass for every hook.
struct Bypassing;

impl RuleBypass for Bypassing {
    fn bypass<'a>(
        &'a self,
        _event: &'a HookEvent,
        _session: Option<&'a SessionRow>,
    ) -> BoxFut<'a, bool> {
        Box::pin(async { true })
    }
}

impl ServerNameSuggestions for Bypassing {
    fn suggested_names(&self, _session: &str) -> Result<HashSet<String>, DispatchError> {
        Err(DispatchError::SeamUnavailable)
    }

    fn stage_suggested_names(
        &self,
        _session: &str,
        _names: &[String],
    ) -> Result<(), DispatchError> {
        Err(DispatchError::SeamUnavailable)
    }
}

impl SkillHintSource for Bypassing {
    fn installed_skills(
        &self,
        _project: Option<Uuid>,
    ) -> BoxFut<'_, Result<Vec<InstalledSkillTriggers>, HandlerError>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn render_hint<'a>(
        &'a self,
        _project: Option<Uuid>,
        _skill_name: &'a str,
    ) -> BoxFut<'a, Result<String, HandlerError>> {
        Box::pin(async {
            Err(HandlerError::Handler {
                message: "skill hints are not bound".into(),
            })
        })
    }
}

impl LaneOverrides for Bypassing {
    fn prompt(&self) -> Option<PromptPorts> {
        Some(PromptPorts {
            rule_bypass: Arc::new(Self),
            server_names: Arc::new(Self),
            agent_instructions: Arc::new(UnboundStep),
            skill_hints: Arc::new(Self),
        })
    }
}

/// C7 (PASS guard). A bypass never reaches a tool call: Python bypasses only prompt and stop hooks
/// (rule_evaluator.py:132-136, :205-232). A lane that answers one anyway leaves the rule pass
/// running, and its denial stands.
#[test]
fn c7_a_tool_call_ignores_the_rule_bypass() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "codex", PROJECT)?;
    let pass = Recorder::new(deny);
    let input = codex_bash(&hub.project_dir, HUB, "touch notes.txt");
    let lanes: Arc<dyn LaneOverrides> = Arc::new(Bypassing);

    let response = codex_door_with(&hub, &pass, EpochScope::Local, SESSION, input, Some(lanes))?;

    assert!(pass.seen().is_some(), "the rule pass runs");
    assert!(denied(&response), "{response:?}");
    assert_eq!(reason(&response), Some(DENY_REASON));
    Ok(())
}

/// A rule keyed on the session: it blocks exactly when the pass is bound to one.
struct SessionKeyed;

impl RuleDriver for SessionKeyed {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        let reply = if input.session_id.is_some() {
            deny()
        } else {
            allow()
        };
        Box::pin(async move { reply })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::new()
    }
}

/// Pin 8 (FAIL at RED: the door binds no new session). A session-keyed blocking rule fires on
/// the first before-tool hook of a session the hub has never seen, and that hook registered its
/// cwd marker's checkout.
#[test]
fn pin8_a_session_rule_fires_on_the_first_tool_of_a_new_session() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let checkouts = Checkouts::new(admitted);
    let parts = Parts {
        checkouts: Some(Arc::clone(&checkouts)),
        ..Parts::with(&Arc::new(SessionKeyed))
    };
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    );

    let response = run(&binding(&hub, parts), &delivery)?
        .map_err(|error| anyhow!("door refused: {error:?}"))?
        .response;

    assert_eq!(checkouts.seen(), vec![hub_registration(&hub)?]);
    assert!(denied(&response), "the session rule blocks: {response:?}");
    Ok(())
}

const RUN: &str = "66666666-7777-4888-8999-aaaaaaaaaaaa";
const SUCCESSOR: &str = "77777777-8888-4999-8aaa-bbbbbbbbbbbb";
const SUCCESSOR_EXTERNAL: &str = "claude-external-2";

/// A hub whose live agent run was minted for `SESSION` and is now bound to `SUCCESSOR`.
fn rebound_hub() -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    hub.session(SUCCESSOR, SUCCESSOR_EXTERNAL, HUB, "claude", PROJECT)?;
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(&format!(
        "INSERT INTO agent_runs
             (id, machine_id, parent_session_id, child_session_id, provider, prompt, status)
         VALUES ('{RUN}', '{HUB}', '{SESSION}', '{SUCCESSOR}', 'claude', 'Fixture run', 'running');
         UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{SUCCESSOR}';"
    ))?;
    Ok(hub)
}

/// The session the rule pass ran for, on a tool call whose header names `SESSION` and whose body
/// names the provider conversation `external`. `verified` carries the run's own credential.
fn attributed(hub: &Hub, external: Option<&str>, verified: bool) -> Result<Option<Uuid>> {
    let pass = Recorder::new(allow);
    let mut input = hub_tool_call(&hub.project_dir);
    input["session_id"] = json!(external);
    if let (None, Some(body)) = (external, input.as_object_mut()) {
        body.remove("session_id");
    }
    let mut delivery = Delivery::claude("pre-tool-use", EpochScope::Local, input)
        .header(SESSION)
        .agent_run();
    delivery.agent = verified.then(|| AgentClaims {
        agent_run_id: Some(RUN.to_owned()),
        ..claims(SESSION, HUB)
    });
    run(&binding(hub, Parts::with(&pass)), &delivery)?
        .map_err(|error| anyhow!("door refused: {error:?}"))?;
    Ok(pass
        .seen()
        .ok_or_else(|| anyhow!("the rule pass runs"))?
        .session_id)
}

/// R5 (FAIL at RED: the door never reads the run's binding). A verified run credential moves a
/// hook to the session its run is bound to now, when the body names that session's conversation
/// or names none (hooks.py:97-127). This is the door's half of S23; the new-session half
/// belongs to the start lane's SessionStart rows.
#[test]
fn r5_a_verified_run_speaks_for_its_current_session() -> Result<()> {
    let hub = rebound_hub()?;
    let successor = Some(uuid(SUCCESSOR)?);

    assert_eq!(attributed(&hub, None, true)?, successor, "no ids");
    assert_eq!(
        attributed(&hub, Some(SUCCESSOR_EXTERNAL), true)?,
        successor,
        "the current session's conversation"
    );
    Ok(())
}

/// R5 (PASS guard). A late hook from the original conversation keeps the header's session, and a
/// delivery with no verified credential never moves.
#[test]
fn r5_a_late_or_unverified_hook_keeps_the_header_session() -> Result<()> {
    let hub = rebound_hub()?;

    assert_eq!(
        attributed(&hub, Some(EXTERNAL), true)?,
        Some(uuid(SESSION)?),
        "a late hook"
    );
    assert_ne!(
        attributed(&hub, Some(SUCCESSOR_EXTERNAL), false)?,
        Some(uuid(SUCCESSOR)?),
        "an unverified delivery"
    );
    Ok(())
}

const STALE_RUN: &str = "88888888-9999-4aaa-8bbb-cccccccccccc";

/// Every run and terminal row the hub stores, whole, and the status of `SESSION`.
fn run_state(hub: &Hub) -> Result<[String; 3]> {
    let row = connect_readwrite_without_grant(hub.database.url())?.query_one(
        "SELECT (SELECT jsonb_agg(to_jsonb(r) ORDER BY r.id)::text FROM agent_runs r),
                (SELECT jsonb_agg(to_jsonb(t) ORDER BY t.id)::text FROM terminals t),
                (SELECT status FROM sessions WHERE id = $1::text::uuid)",
        &[&SESSION],
    )?;
    Ok([row.try_get(0)?, row.try_get(1)?, row.try_get(2)?])
}

/// The managed gate (FAIL at RED: the door never prepares the event). A SessionEnd that names an
/// earlier run of its session is acknowledged and ends nothing: both runs, the session and its
/// terminal stay as they were. The current run's SessionEnd gets past the gate to the rule pass.
#[test]
fn a_stale_runs_session_end_writes_nothing() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    hub.session(SUCCESSOR, SUCCESSOR_EXTERNAL, HUB, "claude", PROJECT)?;
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(&format!(
        "INSERT INTO agent_runs
             (id, machine_id, parent_session_id, child_session_id, provider, prompt, status)
         VALUES ('{STALE_RUN}', '{HUB}', '{SUCCESSOR}', NULL, 'claude', 'Earlier run', 'running'),
                ('{RUN}', '{HUB}', '{SUCCESSOR}', '{SESSION}', 'claude', 'Current run', 'running');
         UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{SESSION}';
         INSERT INTO terminals
             (id, backend, ownership, state, spawn_key, machine_id, project_id, session_id)
         VALUES ('99999999-aaaa-4bbb-8ccc-dddddddddddd', 'native', 'gobby', 'pending',
                 'spawn-stale-run', '{HUB}', '{PROJECT}', '{SESSION}');"
    ))?;
    let before = run_state(&hub)?;
    let end_of = |run_id: &str| {
        let input = json!({
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": "SessionEnd",
            "reason": "other",
            "terminal_context": {"gobby_agent_run_id": run_id},
        });
        Delivery::claude("session-end", EpochScope::Local, input)
            .header(SESSION)
            .agent_run()
    };

    let pass = Recorder::new(allow);
    let stale = run(&binding(&hub, Parts::with(&pass)), &end_of(STALE_RUN))?
        .map_err(|error| anyhow!("door refused: {error:?}"))?;
    assert_eq!(pass.seen(), None, "a stale end runs no rule pass");
    assert_eq!(
        stale.response,
        claude_render_for("session-end", HookResponse::default()),
        "a stale end is acknowledged"
    );
    assert_eq!(run_state(&hub)?, before, "a stale end writes nothing");

    let pass = Recorder::new(allow);
    // Only the pass matters here: the session-end lane's own rows cover what it answers.
    let _ = run(&binding(&hub, Parts::with(&pass)), &end_of(RUN))?;
    assert!(
        pass.seen().is_some(),
        "the current run's end passes the gate"
    );
    Ok(())
}

/// A hook process and two CLIs, at pids no test process holds.
const HOOK_PID: u32 = 918_273_645;
const OWNER_PID: u32 = 918_273_646;
const OTHER_PID: u32 = 918_273_647;
const CLI_START: i64 = 1_766_998_877;

/// A hook process whose parent is the CLI `cli`, or whose parent proves no CLI.
fn hook_of(cli: Option<u32>) -> VerifiedSocketPeer {
    let start = ProcessStart::from_unix_micros(CLI_START * 1_000_000);
    let claimant = cli.map(|pid| PeerClaimant::Cli {
        parent_pid: pid,
        cli_pid: pid,
        start,
    });
    VerifiedSocketPeer::new(HOOK_PID, start, claimant)
}

/// A hub whose `SESSION` has `status` and is owned by the CLI at `OWNER_PID`.
fn owned_hub(status: &str) -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "UPDATE sessions SET status = $1, terminal_context =
             jsonb_build_object('parent_pid', $2::bigint, 'parent_create_time', $3::bigint)
         WHERE id = $4::text::uuid",
        &[&status, &i64::from(OWNER_PID), &CLI_START, &SESSION],
    )?;
    Ok(hub)
}

/// The status and owner the hub stores for `SESSION`.
fn stored_owner(hub: &Hub) -> Result<(String, Value)> {
    let row = connect_readwrite_without_grant(hub.database.url())?.query_one(
        "SELECT status, terminal_context FROM sessions WHERE id = $1::text::uuid",
        &[&SESSION],
    )?;
    Ok((row.get(0), row.get(1)))
}

/// The identity columns of `SESSION` (status, machine, project, external id, source), its
/// `terminal_context` without `cwd`, and its stored `cwd`.
type Identity = ([String; 5], Value, Option<Value>);

fn stored_identity(hub: &Hub) -> Result<Identity> {
    let row = connect_readwrite_without_grant(hub.database.url())?.query_one(
        "SELECT status, machine_id::text, project_id::text, external_id, source,
                terminal_context
         FROM sessions WHERE id = $1::text::uuid",
        &[&SESSION],
    )?;
    let mut context: Value = row.get(5);
    let cwd = context
        .as_object_mut()
        .and_then(|context| context.remove("cwd"));
    Ok((
        [row.get(0), row.get(1), row.get(2), row.get(3), row.get(4)],
        context,
        cwd,
    ))
}

/// A replay's terminal-context write is a backfill only (session_lookup.py:394-399): `cwd` is
/// written where the stored value is null or empty, never overwritten, and no identity column
/// or other `terminal_context` field (the owner fields included) changes.
fn assert_backfill_only(before: &Identity, after: &Identity, cwd: &str, code: &str) {
    assert_eq!(after.0, before.0, "{code}: no identity column changes");
    assert_eq!(
        after.1, before.1,
        "{code}: no other terminal_context field changes"
    );
    let unset = before
        .2
        .as_ref()
        .is_none_or(|value| value.is_null() || value.as_str() == Some(""));
    let expected = if unset {
        Some(json!(cwd))
    } else {
        before.2.clone()
    };
    assert_eq!(after.2, expected, "{code}: cwd is only backfilled");
}

/// A hub tool call for `SESSION` from `peer`, sent with the hub's API key.
fn call_from(hub: &Hub, peer: Option<VerifiedSocketPeer>) -> Delivery {
    let input = hub_tool_call(&hub.project_dir);
    Delivery::claude("pre-tool-use", EpochScope::Local, input)
        .header(SESSION)
        .hub_key()
        .peer(peer)
}

/// Sends `delivery` twice through one door and asserts each is refused with `code` alone, before
/// the rule pass and without touching the row of `SESSION`.
fn refused_twice(hub: &Hub, delivery: &Delivery, code: &'static str) -> Result<()> {
    let before = stored_owner(hub)?;
    let pass = Recorder::new(allow);
    let door = binding(hub, Parts::with(&pass));

    for attempt in ["first", "replay"] {
        assert_eq!(
            run(&door, delivery)?,
            Err(AdapterExecutionError::Forbidden { code }),
            "{attempt}"
        );
    }

    assert_eq!(pass.seen(), None, "{code}: no rule pass runs");
    assert_eq!(stored_owner(hub)?, before, "{code}: the row is unchanged");
    Ok(())
}

/// R1 (FAIL at RED: the door claims nothing). A hook the session's own CLI did not send is
/// refused with the claim's code, and its replay is refused the same way
/// (session_claimant.py:324-325, :358-383). Admission answers the 403 and releases the envelope.
#[test]
fn r1_a_hook_its_session_does_not_own_is_refused_again_on_replay() -> Result<()> {
    let hub = owned_hub("active")?;

    for (peer, code) in [
        (None, "claimant_unverified"),
        (Some(hook_of(None)), "claimant_unverified"),
        (Some(hook_of(Some(OTHER_PID))), "session_claimant_mismatch"),
    ] {
        refused_twice(&hub, &call_from(&hub, peer), code)?;
    }
    Ok(())
}

/// R1 (FAIL at RED). A node's hook that names the hub's conversation is refused whatever peer it
/// arrives with, because no socket proof crosses machines, and the hub's row keeps its owner and
/// its terminal fields (recorded: 403 `claimant_unverified`, the adapter never reached).
#[test]
fn r1_a_node_hook_changes_nothing_in_another_machines_session() -> Result<()> {
    let hub = owned_hub("active")?;
    let mut input = hub_tool_call("/srv/node-app");
    input["machine_id"] = json!(NODE);
    input["terminal_context"] = json!({
        "parent_pid": OWNER_PID,
        "parent_create_time": CLI_START,
        "gobby_terminal_id": RUN,
    });

    for peer in [None, Some(hook_of(None)), Some(hook_of(Some(OWNER_PID)))] {
        let delivery = Delivery::claude("pre-tool-use", node()?, input.clone())
            .header(SESSION)
            .peer(peer);
        refused_twice(&hub, &delivery, "claimant_unverified")?;
    }
    let daemon = Delivery::claude("pre-tool-use", node()?, input).header(SESSION);
    refused_twice(&hub, &daemon, "claimant_unverified")
}

/// R1 (FAIL at RED). While no revival is bound, a later hook from the CLI that owns an expired
/// row is refused as unpinned (session_claimant.py:388-400): the row stays expired and unclaimed.
#[test]
fn r1_an_expired_row_stays_expired_while_no_revival_is_bound() -> Result<()> {
    let hub = owned_hub("expired")?;

    let owner = call_from(&hub, Some(hook_of(Some(OWNER_PID))));
    refused_twice(&hub, &owner, "session_startup_unpinned")
}

/// C4. A hook whose live claim was refused as unverified or unpinned is replayed unproven, as
/// Python does: the rule pass runs, and the replay settles or revives no owner, takes nothing
/// from the body's `parent_pid`, and mints no session token of its own. A rule's own tool call in
/// that pass may still act as the session. A claimant mismatch is recorded and never replayed
/// (hooks_ingress `a_replay_after_a_live_claimant_mismatch_runs_nothing`).
#[test]
fn c4_a_refused_hook_replays_unproven_and_settles_no_owner() -> Result<()> {
    for (status, peer, code) in [
        ("active", None, "claimant_unverified"),
        (
            "expired",
            Some(hook_of(Some(OWNER_PID))),
            "session_startup_unpinned",
        ),
    ] {
        let hub = owned_hub(status)?;
        refused_twice(&hub, &call_from(&hub, peer), code)?;
        let before = stored_identity(&hub)?;
        let mut input = hub_tool_call(&hub.project_dir);
        input["terminal_context"] = json!({"parent_pid": OTHER_PID});
        let body = delivery("claude", "pre-tool-use", input);
        let pass = Recorder::new(allow);
        let door = Arc::new(binding(&hub, Parts::with(&pass)));
        let home = Home::new(Some(HUB));
        let minted = Arc::new(Mutex::new(None));
        let saw = Arc::clone(&minted);

        let outcome = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(Door::default().replay(
                Replay {
                    ledger: &Ledger::new(home.path.join("hooks/inbox")),
                    envelope_id: "n-1767225600000-refused",
                    envelope: &body,
                    hub: uuid(HUB)?,
                    session: Some(uuid(SESSION)?),
                    timeout: Duration::from_secs(10),
                },
                move |admitted| {
                    Box::pin(async move {
                        let outcome = door.execute(admitted).await;
                        if let (Ok(outcome), Ok(mut saw)) = (&outcome, saw.lock()) {
                            *saw = Some(outcome.credential.is_some());
                        }
                        outcome
                    })
                },
            ));

        assert_eq!(outcome, ReplayOutcome::Settled, "{code}");
        assert!(pass.seen().is_some(), "{code}: the rule pass runs");
        let minted = *minted.lock().map_err(|_| anyhow!("poisoned"))?;
        assert_eq!(minted, Some(false), "{code}: no session token");
        // The unproven replay settles no owner; it may only backfill cwd, as Python does.
        assert_backfill_only(&before, &stored_identity(&hub)?, &hub.project_dir, code);
    }
    Ok(())
}

/// The `terminal_context` fields that name a hook's owner process.
const OWNER_FIELDS: [&str; 3] = ["parent_pid", "parent_create_time", "parent_name"];

/// The `OWNER_FIELDS` one rule pass reads.
type Owner = [Option<Value>; 3];

/// Records the owner each rule pass reads.
#[derive(Default)]
struct OwnerSeen(Mutex<Vec<Owner>>);

impl OwnerSeen {
    fn owners(&self) -> Result<Vec<Owner>> {
        let seen = self
            .0
            .lock()
            .map_err(|_| anyhow!("the owner log is poisoned"))?;
        Ok(seen.clone())
    }
}

impl RuleDriver for OwnerSeen {
    fn evaluate<'a>(
        &'a self,
        input: DriverInput<'a>,
    ) -> BoxFut<'a, Result<DriverOutcome, DriverError>> {
        let context = input.event.data.get("terminal_context");
        let owner =
            OWNER_FIELDS.map(|field| context.and_then(|context| context.get(field)).cloned());
        if let Ok(mut seen) = self.0.lock() {
            seen.push(owner);
        }
        Box::pin(async { allow() })
    }

    fn outcome_snapshot(&self) -> OutcomeSnapshot {
        OutcomeSnapshot::new()
    }
}

/// R1 (FAIL at RED). The owner a hook carries comes from the proof, never from its body: the
/// proven CLI's pid replaces the body's, and a hook that proves none loses it
/// (routes/mcp/session_claim.py:79-87).
#[test]
fn r1_the_bodys_owner_comes_from_the_proof() -> Result<()> {
    let hub = owned_hub("active")?;
    let seen = Arc::new(OwnerSeen::default());
    let door = binding(&hub, Parts::with(&seen));
    let mut input = hub_tool_call(&hub.project_dir);
    input["terminal_context"] = json!({"parent_pid": OTHER_PID});
    let daemon = Delivery::claude("pre-tool-use", EpochScope::Local, input.clone())
        .header(SESSION)
        .hub_key();
    // A real proof names a live CLI: the dispatcher's live probe drops a parent_pid it cannot
    // inspect (terminal_context.rs:115-125 = terminal_context.py:231-253). The row is stored
    // as owned by that same live CLI: only a start takes over a dead owner, so a tool call from
    // another claimant would be refused (cli_claim.rs:221-238 = session_claimant.py:371-383).
    let live = std::process::id();
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "UPDATE sessions SET terminal_context =
             jsonb_set(terminal_context, '{parent_pid}', to_jsonb($1::bigint))
         WHERE id = $2::text::uuid",
        &[&i64::from(live), &SESSION],
    )?;
    let owner = Delivery::claude("pre-tool-use", EpochScope::Local, input)
        .header(SESSION)
        .hub_key()
        .peer(Some(hook_of(Some(live))));

    for delivery in [&owner, &daemon] {
        run(&door, delivery)?.map_err(|error| anyhow!("door refused: {error:?}"))?;
    }

    let pids: Vec<_> = seen.owners()?.into_iter().map(|[pid, ..]| pid).collect();
    assert_eq!(pids, [Some(json!(live)), None]);
    Ok(())
}

/// R1 (FAIL at RED). A node's hook names no owner process to the rule pass, even when it names
/// no conversation and so claims nothing: a node's pid means nothing on the hub.
#[test]
fn r1_a_node_hook_carries_no_owner_process() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let seen = Arc::new(OwnerSeen::default());
    let input = json!({
        "cwd": "/srv/node-app/src",
        "machine_id": NODE,
        "hook_event_name": "UserPromptSubmit",
        "prompt": "hello",
        "terminal_context": {
            "parent_pid": OTHER_PID,
            "parent_create_time": CLI_START,
            "parent_name": "claude",
        },
    });
    let delivery = Delivery::claude("user-prompt-submit", node()?, input);

    run(&binding(&hub, Parts::with(&seen)), &delivery)?
        .map_err(|error| anyhow!("door refused: {error:?}"))?;

    assert_eq!(seen.owners()?, [[None, None, None]]);
    Ok(())
}

/// R1 (PASS guard). An agent run is owned by its run, so its hooks claim nothing
/// (session_claim.py:40-41).
#[test]
fn r1_an_agent_runs_hook_claims_nothing() -> Result<()> {
    let hub = owned_hub("active")?;
    let pass = Recorder::new(allow);
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .header(SESSION)
    .hub_key()
    .agent_run()
    .peer(None);

    run(&binding(&hub, Parts::with(&pass)), &delivery)?
        .map_err(|error| anyhow!("door refused: {error:?}"))?;

    assert!(pass.seen().is_some(), "the rule pass runs");
    Ok(())
}

/// C2 (PASS guard). The origin check comes before the claim (hooks.py:447-452): a delivery whose
/// hub is unknown answers that, even when its caller would also be refused.
#[test]
fn c2_the_origin_is_checked_before_the_claim() -> Result<()> {
    let hub = owned_hub("active")?;
    let delivery = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        hub_tool_call(&hub.project_dir),
    )
    .header(SESSION)
    .hub_key()
    .hub(None)
    .peer(None);

    assert_eq!(
        run(
            &binding(&hub, Parts::with(&Recorder::new(allow))),
            &delivery
        )?,
        unavailable("hub machine id unavailable")
    );
    Ok(())
}

/// One bound Claude hook whose family has no handler yet: the rule pass still runs and the door
/// answers an allow exactly as Claude's adapter renders one.
fn unbound_family_answers(event: &str, hook_type: &'static str, fields: Value) -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let pass = Recorder::new(allow);
    let mut input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": event,
    });
    if let (Some(body), Value::Object(fields)) = (input.as_object_mut(), fields) {
        body.extend(fields);
    }
    let delivery = Delivery::claude(hook_type, EpochScope::Local, input).header(SESSION);

    let response = run(&binding(&hub, Parts::with(&pass)), &delivery)?
        .map_err(|error| anyhow!("door refused: {error:?}"))?
        .response;

    assert!(pass.seen().is_some(), "{event}: the rule pass runs");
    // A SessionStart is the session's first context-building hook, so it also carries the
    // identity block (event_enrichment.py:108-117, adapters/base.py:56-80).
    let expected = match event {
        "SessionStart" => HookResponse {
            context: Some(identity(SESSION, EXTERNAL)),
            ..HookResponse::default()
        },
        _ => HookResponse::default(),
    };
    assert_eq!(
        Value::Object(response).to_string(),
        Value::Object(claude_render_for(hook_type, expected)).to_string(),
        "{event}"
    );
    Ok(())
}

/// Q2 (PASS guard). Holds while the lanes have no session-start owner; that lane's own rows take
/// over once it adds one.
#[test]
fn q2_an_unbound_start_answers_as_today() -> Result<()> {
    unbound_family_answers(
        "SessionStart",
        "session-start",
        json!({"source": "startup"}),
    )
}

/// D1. A start with no header whose external id another machine's live row owns registers
/// nothing through the door's start handler. With no session bound no start rule runs
/// (hook_manager.py:570-582; gingress ordering.rs:527-533), the answer carries no session, and
/// the foreign row stays as it was with no row added (R1 at the door start).
#[test]
fn a_door_start_of_a_foreign_owned_conversation_binds_nothing() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, NODE, "claude", PROJECT)?;
    let before = session_text(&hub, SESSION)?;
    let pass = Recorder::new(allow);
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "SessionStart",
        "source": "startup",
    });
    let delivery = Delivery::claude("session-start", EpochScope::Local, input);

    let response = run(&binding(&hub, Parts::with(&pass)), &delivery)?
        .map_err(|error| anyhow!("door refused: {error:?}"))?
        .response;

    assert!(
        pass.seen().is_none(),
        "no start rule runs without a session"
    );
    assert_eq!(
        Value::Object(response).to_string(),
        Value::Object(claude_render_for("session-start", HookResponse::default())).to_string()
    );
    assert_eq!(session_text(&hub, SESSION)?, before);
    assert_eq!(session_counts(&hub, PROJECT)?, (1, 1));
    Ok(())
}

/// Q2 (PASS guard).
#[test]
fn q2_an_unbound_tool_answers_as_today() -> Result<()> {
    let fields = json!({
        "tool_name": "Read",
        "tool_input": {"file_path": "README.md"},
        "tool_response": "contents",
    });
    unbound_family_answers("PostToolUse", "post-tool-use", fields)
}

/// Q2 (PASS guard).
#[test]
fn q2_an_unbound_agent_answers_as_today() -> Result<()> {
    let fields = json!({"agent_id": "agent-1", "agent_type": "general-purpose"});
    unbound_family_answers("SubagentStart", "subagent-start", fields)
}

/// Runs Git in `repo` and returns its output.
fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let args: Vec<OsString> = [
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "-c",
        "commit.gpgsign=false",
    ]
    .iter()
    .chain(args)
    .map(OsString::from)
    .collect();
    let output = run_git(repo, &args, None, Duration::from_secs(10))
        .map_err(|error| anyhow!("fixture Git: {error:?}"))?;
    ensure!(output.status == GitExit::Code(0), "fixture Git {args:?}");
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

/// The worktree door (PASS guard). A hub worktree-create whose project folder no longer resolves
/// finds no project, so it answers allow with no path and creates nothing, as Python does
/// (worktree.rs `worktree_create`). The repository moves away rather than going, so its branches
/// and checkouts can still be read. The bound lane blocks its own worker for registry work, which
/// needs a multi-threaded runtime.
#[test]
fn a_worktree_create_with_an_unresolvable_project_creates_nothing() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let project = Path::new(&hub.project_dir);
    git(project, &["init", "-b", "main"])?;
    git(project, &["commit", "--allow-empty", "-m", "base"])?;
    let root = project.canonicalize()?.to_string_lossy().into_owned();
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path)
         VALUES ($1::text::uuid, $2::text::uuid, $3)",
        &[&HUB, &PROJECT, &root],
    )?;
    let moved = hub.home.join("moved-project");
    std::fs::rename(project, &moved)?;
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "WorktreeCreate",
        "name": "fixture-branch",
    });
    let delivery = Delivery::claude("worktree-create", EpochScope::Local, input).header(SESSION);
    let door = binding(&hub, Parts::with(&Recorder::new(allow)));

    let response = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?
        .block_on(door.execute(delivery.admitted()))
        .map_err(|error| anyhow!("door refused: {error:?}"))?
        .response;

    assert_eq!(
        response,
        claude_render_for("worktree-create", HookResponse::default()),
        "allowed, with no path"
    );
    let branches = git(
        &moved,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    )?;
    assert_eq!(branches, "main", "no branch");
    let checkouts = git(&moved, &["worktree", "list", "--porcelain"])?;
    assert_eq!(checkouts.matches("worktree ").count(), 1, "{checkouts}");
    assert!(!project.exists(), "the project folder stays gone");
    assert!(!hub.home.join("worktrees").exists(), "no checkout folder");
    let rows: i64 = admin
        .query_one("SELECT count(*) FROM worktrees", &[])?
        .try_get(0)?;
    assert_eq!(rows, 0, "no worktrees row");
    Ok(())
}

/// A compaction lane with no owners, whose transcript reader records each query and answers one
/// stale boundary.
#[derive(Clone, Default)]
struct Boundaries(Arc<Mutex<Vec<BoundaryQuery>>>);

impl CompactionReader for Boundaries {
    fn scan<'a>(
        &'a self,
        _event: &'a HookEvent,
        query: BoundaryQuery,
    ) -> BoxFut<'a, Result<Option<BoundaryScan>, DispatchError>> {
        if let Ok(mut queries) = self.0.lock() {
            queries.push(query);
        }
        Box::pin(async {
            Ok(Some(BoundaryScan {
                newest: Some("boundary-1".to_owned()),
                fresh: false,
            }))
        })
    }
}

impl CompactionPart for Boundaries {
    fn delivery<'a>(
        &'a self,
        bound: Option<&'a BoundSession>,
        scope: HookMutationScope,
        shutting_down: bool,
        now: DateTime<Utc>,
    ) -> Box<dyn CompactionDelivery + 'a> {
        Box::new(NoOwners {
            bound,
            scope,
            shutting_down,
            now,
        })
    }

    fn transcript(&self) -> Arc<dyn CompactionReader> {
        Arc::new(self.clone())
    }
}

struct NoOwners<'a> {
    bound: Option<&'a BoundSession>,
    scope: HookMutationScope,
    shutting_down: bool,
    now: DateTime<Utc>,
}

impl CompactionDelivery for NoOwners<'_> {
    fn ports(&self) -> CompactionPorts<'_> {
        CompactionPorts {
            bound: self.bound,
            scope: self.scope,
            shutting_down: self.shutting_down,
            now: self.now,
            attention: None,
            sessions: None,
            terminal: None,
            summaries: None,
        }
    }
}

impl LaneOverrides for Boundaries {
    fn compaction(&self) -> Option<Arc<dyn CompactionPart>> {
        Some(Arc::new(self.clone()))
    }
}

/// H1 (FAIL at RED: the door routes no compaction). An automatic compact is held through the
/// compaction lane's reader, and the hold outlives its delivery: the session's next hook on the
/// same door asks for a boundary after the one the compact saw.
#[test]
fn h1_a_held_compact_is_remembered_by_the_next_delivery() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let boundaries = Boundaries::default();
    let parts = Parts {
        lanes: Some(Arc::new(boundaries.clone())),
        ..Parts::with(&Recorder::new(allow))
    };
    let door = binding(&hub, parts);
    let transcript = json!(format!("{}/transcript.jsonl", hub.project_dir));
    let compact = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "PreCompact",
        "trigger": "auto",
        "transcript_path": transcript,
    });
    let mut call = hub_tool_call(&hub.project_dir);
    call["transcript_path"] = transcript;

    for (hook_type, input) in [("pre-compact", compact), ("pre-tool-use", call)] {
        let delivery = Delivery::claude(hook_type, EpochScope::Local, input).header(SESSION);
        run(&door, &delivery)?.map_err(|error| anyhow!("{hook_type} refused: {error:?}"))?;
    }

    let queries = boundaries
        .0
        .lock()
        .map_err(|_| anyhow!("the query log is poisoned"))?
        .clone();
    assert_eq!(
        queries,
        [
            BoundaryQuery::Newest,
            BoundaryQuery::After(Some("boundary-1".to_owned()))
        ]
    );
    Ok(())
}

/// A hold-open lane that counts its calls and fails each one.
#[derive(Clone, Default)]
struct FailingHold(Arc<AtomicUsize>);

impl HoldOpen for FailingHold {
    fn hold<'a>(&'a self, _input: HoldInput<'a>) -> BoxFut<'a, Result<Option<Map<String, Value>>>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Err(anyhow!("the hold-open lane is down")) })
    }
}

impl LaneOverrides for FailingHold {
    fn hold_open(&self) -> Option<Arc<dyn HoldOpen>> {
        Some(Arc::new(self.clone()))
    }
}

/// Posts `request` to the HTTP door over `parts`, whose one API key belongs to `key_machine`.
/// Answers the door's status and body.
fn through_http(
    hub: &Hub,
    parts: Parts,
    key_machine: &str,
    request: Request<Body>,
) -> Result<Value> {
    let mut extensions = ContextExtensions::new();
    extensions.insert(AdapterExecutionPort(Arc::new(binding(hub, parts))));
    let home = Home::new(Some(HUB));
    let key = RemoteKey {
        known_hash: api_key_format::hash(&known_key()),
        machine_id: key_machine.to_owned(),
        calls: AtomicUsize::new(0),
    };
    let door = door_with(
        &home.path,
        Arc::new(key),
        DoorParts {
            extensions,
            ..DoorParts::default()
        },
    );
    let peer = PEER.parse()?;
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async { observe(door.handle(request, peer, false).await).await }))
}

/// Posts `request` to the HTTP door with a failing hold-open lane and the node's API key. The
/// hold runs after `execute` returns, so only this door reaches it. Answers the door's status
/// and body, and how often it asked the lane.
fn with_failing_hold(hub: &Hub, request: Request<Body>) -> Result<(Value, usize)> {
    let hold = FailingHold::default();
    let parts = Parts {
        lanes: Some(Arc::new(hold.clone())),
        ..Parts::with(&Recorder::new(allow))
    };
    let answer = through_http(hub, parts, NODE, request)?;
    Ok((answer, hold.0.load(Ordering::SeqCst)))
}

/// R1 over HTTP (PASS guard). Only a caller with an API key claims its session
/// (session_claim.py:46-52). No CLI is proven behind these posts, and the owned session still
/// runs them: one comes with break-glass, the other with the session's own token.
#[test]
fn r1_a_post_without_an_api_key_claims_nothing() -> Result<()> {
    let hub = owned_hub("active")?;
    let body = delivery("claude", "pre-tool-use", hub_tool_call(&hub.project_dir));

    for (name, request) in [
        (
            "break-glass",
            hook_post("n-1767225600000-break-glass", &body, None),
        ),
        (
            "agent-token",
            session_post("n-1767225600000-agent-token", &body, SESSION),
        ),
    ] {
        let pass = Recorder::new(allow);
        let answer = through_http(&hub, Parts::with(&pass), HUB, request)?;
        assert_eq!(answer["status"], 200, "{name}: {answer}");
        assert!(pass.seen().is_some(), "{name}: the rule pass runs");
    }
    Ok(())
}

/// R1 over HTTP (FAIL at RED: the door claims nothing). The same hook with the hub's API key is
/// refused before the rule pass, because no CLI is proven behind it.
#[test]
fn r1_a_post_with_an_api_key_must_prove_its_claim() -> Result<()> {
    let hub = owned_hub("active")?;
    let body = delivery("claude", "pre-tool-use", hub_tool_call(&hub.project_dir));
    let request = hook_post("n-1767225600000-hub-key", &body, Some(&known_key()));
    let pass = Recorder::new(allow);

    let answer = through_http(&hub, Parts::with(&pass), HUB, request)?;

    assert_eq!(
        answer,
        json!({"status": 403, "body": {"code": "claimant_unverified"}})
    );
    assert_eq!(pass.seen(), None, "no rule pass runs");
    Ok(())
}

/// B3 (FAIL at RED: the door never asks the lane). An error from the hold-open lane is never an
/// allow: the door denies the call or refuses the delivery. The door sees one opaque error, so a
/// refused interaction and a failed count are the same case.
#[test]
fn b3_a_hold_open_error_is_never_an_allow() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let body = delivery("claude", "pre-tool-use", hub_tool_call(&hub.project_dir));
    let request = session_post("n-1767225600000-held", &body, SESSION);

    let (answer, asked) = with_failing_hold(&hub, request)?;

    assert_eq!(asked, 1, "the door asks the lane");
    if answer["status"] == 200 {
        let body = answer["body"].as_object();
        assert!(body.is_some_and(encodes_denial), "{answer}");
    }
    Ok(())
}

/// B3 (FAIL at RED on the 403). A node's hook opens and resolves no held question: one that
/// names a conversation is refused first, and one that names none never asks the lane.
#[test]
fn b3_a_node_hook_never_reaches_the_hold_open_lane() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(NODE_SESSION, EXTERNAL, NODE, "claude", NODE_PROJECT)?;
    let mut input = hub_tool_call("/srv/node-app");
    input["machine_id"] = json!(NODE);
    let post = |envelope: &str, input: &Value| {
        let body = delivery("claude", "pre-tool-use", input.clone());
        hook_post(envelope, &body, Some(&known_key()))
    };
    let named = post("n-1767225600000-named", &input);
    if let Some(input) = input.as_object_mut() {
        input.remove("session_id");
    }
    let unnamed = post("n-1767225600000-unnamed", &input);

    let (answer, asked) = with_failing_hold(&hub, named)?;
    assert_eq!(answer["status"], 403, "{answer}");
    let refused = answer["body"].to_string();
    assert!(refused.contains("claimant_unverified"), "{refused}");
    assert_eq!(asked, 0, "a refused hook holds nothing");

    let (answer, asked) = with_failing_hold(&hub, unnamed)?;
    assert_eq!(answer["status"], 200, "{answer}");
    assert_eq!(asked, 0, "a hook with no conversation holds nothing");
    Ok(())
}

/// L7 (FAIL at RED: the door broadcasts nothing). One hook sends exactly one frame to the
/// confined observer of its own session and none to another session's. A node's hook is refused
/// and sends nothing.
#[test]
fn l7_one_hook_sends_one_frame_to_its_own_observer() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    hub.session(NODE_SESSION, EXTERNAL, NODE, "claude", NODE_PROJECT)?;
    let broker = BroadcastBroker::default();
    let parts = Parts {
        broker: broker.clone(),
        config: ConfigEpoch {
            revision: 1,
            active_values: Arc::default(),
        },
        ..Parts::with(&Recorder::new(allow))
    };
    let door = binding(&hub, parts);
    let mut input = hub_tool_call(&hub.project_dir);
    let local = Delivery::claude("pre-tool-use", EpochScope::Local, input.clone()).header(SESSION);
    input["cwd"] = json!("/srv/node-app");
    input["machine_id"] = json!(NODE);
    let remote = Delivery::claude("pre-tool-use", node()?, input).header(NODE_SESSION);

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut own = Observer::confined(&broker, 1, PROJECT, SESSION)?;
            let mut other = Observer::confined(&broker, 2, PROJECT, SUCCESSOR)?;
            let mut of_node = Observer::confined(&broker, 3, NODE_PROJECT, NODE_SESSION)?;
            door.execute(local.admitted())
                .await
                .map_err(|error| anyhow!("door refused: {error:?}"))?;
            assert_eq!(door.execute(remote.admitted()).await, unverified());

            let frames = own.received(&broker).await?;
            assert_eq!(frames.len(), 1, "one hook, one frame: {frames:?}");
            assert_eq!(frames[0]["type"], "hook_event");
            assert_eq!(frames[0]["event_type"], "pre-tool-use");
            assert!(other.received(&broker).await?.is_empty(), "another session");
            assert!(of_node.received(&broker).await?.is_empty(), "a node's hook");
            Ok(())
        })
}

/// The outcome of one hook the door answers.
fn answered(door: &HookExecution, delivery: &Delivery) -> Result<AdapterOutcome> {
    run(door, delivery)?.map_err(|error| anyhow!("door refused: {error:?}"))
}

/// R2 (FAIL at RED: the door mints nothing). A live decision from the CLI that owns the session
/// mints its token once the rule pass reaches a verdict.
#[test]
fn r2_a_live_verdict_mints_the_owners_token() -> Result<()> {
    let hub = owned_hub("active")?;
    ensure_capability_signing_key(&hub.home)?;
    let door = binding(&hub, Parts::with(&Recorder::new(allow)));
    let decision = call_from(&hub, Some(hook_of(Some(OWNER_PID)))).live(RUN);

    let settled = answered(&door, &decision)?;
    assert!(settled.evaluated);
    let credential = settled
        .credential
        .ok_or_else(|| anyhow!("a verdict mints the owner's token"))?;
    assert_eq!(credential.session_id, SESSION);
    assert_eq!(credential.provider_session_id, EXTERNAL);
    Ok(())
}

/// A hub whose `SESSION` is owned by the CLI at `OWNER_PID`, with a startup mark nobody pinned.
fn marked_hub() -> Result<Hub> {
    let hub = owned_hub("active")?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "INSERT INTO session_startup_marks (machine_id, source, external_id)
         VALUES ($1, 'claude', $2)",
        &[&HUB, &EXTERNAL],
    )?;
    Ok(hub)
}

/// The CLI pid the startup mark of `SESSION` holds.
fn pinned(hub: &Hub) -> Result<Option<i32>> {
    let row = connect_readwrite_without_grant(hub.database.url())?.query_one(
        "SELECT cli_pid FROM session_startup_marks WHERE external_id = $1",
        &[&EXTERNAL],
    )?;
    Ok(row.try_get(0)?)
}

/// A start of `SESSION` from the CLI that owns it, sent with the hub's API key.
fn owners_start(hub: &Hub) -> Delivery {
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "SessionStart",
        "source": "startup",
    });
    Delivery::claude("session-start", EpochScope::Local, input)
        .header(SESSION)
        .hub_key()
        .peer(Some(hook_of(Some(OWNER_PID))))
}

/// R2 (FAIL at RED: the door settles nothing). With no signing key a start still pins its owner
/// and answers the hook; it only mints no token.
#[test]
fn r2_a_missing_signing_key_still_pins_the_owner() -> Result<()> {
    let hub = marked_hub()?;
    let door = binding(&hub, Parts::with(&Recorder::new(allow)));

    let started = answered(&door, &owners_start(&hub))?;

    assert_eq!(started.credential, None, "no key, no token");
    assert_eq!(pinned(&hub)?, Some(i32::try_from(OWNER_PID)?));
    Ok(())
}

/// R2 (FAIL at RED on the control). A settlement that fails costs the hook its token and nothing
/// else (session_claim.py: the exception is logged and the response returned). The same start
/// gets a token once the write succeeds.
#[test]
fn r2_a_settlement_error_keeps_the_hooks_answer() -> Result<()> {
    let hub = marked_hub()?;
    ensure_capability_signing_key(&hub.home)?;
    let door = binding(&hub, Parts::with(&Recorder::new(allow)));
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.batch_execute(
        "CREATE FUNCTION fixture_refuse_pin() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RAISE EXCEPTION 'the fixture refuses this pin'; END $$;
         CREATE TRIGGER fixture_refuse_pin BEFORE UPDATE ON session_startup_marks
             FOR EACH ROW EXECUTE FUNCTION fixture_refuse_pin();",
    )?;

    let failed = answered(&door, &owners_start(&hub))?;
    assert_eq!(failed.credential, None, "a failed settlement mints nothing");
    assert_eq!(pinned(&hub)?, None, "the pin was refused");

    admin.batch_execute("DROP TRIGGER fixture_refuse_pin ON session_startup_marks")?;
    // Only a session's first context-building hook carries its identity block
    // (event_enrichment.py:108-117), and the door counts first hooks per binding, so the retried
    // start runs through a fresh binding to be a first hook as the failed one was.
    let fresh = binding(&hub, Parts::with(&Recorder::new(allow)));
    let settled = answered(&fresh, &owners_start(&hub))?;
    assert!(settled.credential.is_some(), "the same start mints a token");
    assert_eq!(failed.response, settled.response, "the answer is the same");
    Ok(())
}
