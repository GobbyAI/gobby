//! Rows for the hold-open lane (L10, #26908), through `Lanes::build(..).hold_open()`.
//!
//! Python: src/gobby/servers/routes/mcp/hooks.py:607-646, hook_hold_open.py:29-209,
//! hook_responses.py:193-251 and tool_approvals.py. These rows run with the Interactions handle
//! absent, which is Python's missing `pending_interaction_manager`: a web-chat delivery then
//! keeps its translated answer before any auto-allow (hook_hold_open.py:113-115), so no rule
//! approves and nothing errors. The policy itself is pinned in gsessions `approval_policy`.
//!
//! Blocked on S-b #26897, whose A12 brings `trait Interactions` and
//! `LaneHandles.hold_open_interactions`, these rows freeze in batch 2 on a bound double:
//! session, project, global and built-in auto-allow, answered without calling the double;
//! published `[]` + Read and `["tool:Wr*"]` + Read reach the double (is_err on a double that
//! refuses); an unpublished or non-list value + Read approves; held and answered; approve_always
//! persistence (hook_hold_open.py:191-197); the cap of 3 (:181-182); AskUserQuestion answers;
//! and the terminal-session Telegram AskUserQuestion branch (:57-75). That branch is owned by
//! seat 2 (gobby#23317), whose Interactions carries communications (A8); this lane routes it.
//! The earlier note that an unbound lane approves before it needs a human (C2) is moot here:
//! unbound, the lane never approves.

use std::sync::Arc;

use anyhow::Result;
use gobby_agents::messaging::wake::LiveWakeDispatcher;
use gobby_core::family::{ConfigEpoch, config_channel};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::front_door::hook_execution::lanes::{HoldInput, LaneHandles, Lanes};
use gobby_daemon::hook_handlers::composer::provider_recovery::RecoveryJobs;
use gobby_daemon::lifecycle::worker_ops::WorkerOps;
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::websocket::broker::{BroadcastBroker, BroadcastBrokerPublisher};
use gobby_ingress::sessions::coordinator::SessionCoordinator;
use gobby_sessions::StatusWorker;
use gobby_sessions::activity_pulse::ActivityPulse;
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::model::SessionRow;
use gobby_sessions::mutate::StatusSink;
use gobby_workflows::event::{HookDecision, HookResponse};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::super::{EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};

const GLOBAL_RULES_KEY: &str = "tool_approvals.global_rules";

fn handles(hub: &Hub, config: ConfigEpoch) -> Result<LaneHandles> {
    let (_publisher, config) = config_channel(config);
    let broker = BroadcastBroker::default();
    Ok(LaneHandles {
        pool: Arc::clone(&hub.pool),
        home: hub.home.clone(),
        user_home: hub.home.clone(),
        hub: uuid(HUB)?,
        config,
        publisher: Arc::new(BroadcastBrokerPublisher::new(broker.clone())),
        worker_ops: Arc::new(WorkerOps::new(tokio::sync::watch::channel(None).1)),
        activity: Arc::new(ActivityPulse::default()),
        transcripts: Arc::new(hub.transcripts.clone()),
        tools: Arc::new(NativeToolsSlot::default()),
        status: Arc::new(StatusWorker(Arc::new(|_, _| {}))),
        wake: Arc::new(LiveWakeDispatcher::default()),
        recovery: Arc::new(RecoveryJobs::new()),
        drain: None,
        coordinator: Arc::new(SessionCoordinator::default()),
        hold_open_interactions: None,
        broker,
    })
}

/// A published epoch whose only active value is the global approval rules.
fn global_rules(rules: Value) -> ConfigEpoch {
    let mut values = Map::new();
    values.insert(GLOBAL_RULES_KEY.to_owned(), rules);
    ConfigEpoch {
        revision: 1,
        active_values: Arc::new(values),
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

/// The fixture session, as `session_type` and `approved_tools_json` give it.
fn session(hub: &Hub, session_type: &str, approved: Option<Value>) -> Result<SessionRow> {
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    restyle(hub, session_type, approved)
}

/// The inserted fixture session, rewritten to `session_type` and `approved_tools_json`.
fn restyle(hub: &Hub, session_type: &str, approved: Option<Value>) -> Result<SessionRow> {
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "UPDATE sessions SET session_type = $2, approved_tools_json = $3
         WHERE id = $1::text::uuid",
        &[&SESSION, &session_type, &approved],
    )?;
    let sink: StatusSink = Arc::new(|_| panic!("a read must not dispatch session effects"));
    let row = runtime()?.block_on(async {
        HookRows::new(&hub.pool, &sink, None, uuid(HUB)?)
            .get(uuid(SESSION)?)
            .await
            .map_err(|error| anyhow::anyhow!("{error:?}"))
    })?;
    row.ok_or_else(|| anyhow::anyhow!("fixture session row"))
}

/// The hub checkout of the fixture project, whose `.gobby/project.json` carries `allow`.
fn project_rules(hub: &Hub, allow: &[&str]) -> Result<()> {
    std::fs::write(
        std::path::Path::new(&hub.project_dir).join(".gobby/project.json"),
        json!({"id": PROJECT, "name": "hook-execution-hub", "tool_approvals": {"allow": allow}})
            .to_string(),
    )?;
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path)
         VALUES ($1::text::uuid, $2::text::uuid, $3)",
        &[&HUB, &PROJECT, &hub.project_dir],
    )?;
    Ok(())
}

/// A provider grammar for the rows: the decision lands in `hookSpecificOutput`.
fn translate(response: HookResponse) -> Map<String, Value> {
    let decision = match response.decision {
        HookDecision::Allow => "allow",
        _ => "deny",
    };
    let mut output = Map::new();
    output.insert("permissionDecision".to_owned(), json!(decision));
    if let Some(reason) = response.reason {
        output.insert("permissionDecisionReason".to_owned(), json!(reason));
    }
    let mut map = Map::new();
    map.insert("hookSpecificOutput".to_owned(), Value::Object(output));
    map
}

fn object(value: Value) -> Map<String, Value> {
    let Value::Object(map) = value else {
        panic!("an object");
    };
    map
}

/// The adapter's translated allow, carrying context the hold must keep.
fn translated_allow() -> Map<String, Value> {
    object(json!({
        "continue": true,
        "hookSpecificOutput": {"hookEventName": "PreToolUse", "additionalContext": "kept"},
    }))
}

struct Call<'a> {
    scope: EpochScope,
    session: Option<&'a SessionRow>,
    hook_type: &'a str,
    payload: Value,
    result: Map<String, Value>,
}

fn web_tool<'a>(row: &'a SessionRow, name: &str, arguments: Value) -> Call<'a> {
    Call {
        scope: EpochScope::Local,
        session: Some(row),
        hook_type: "PreToolUse",
        payload: json!({"input_data": {"tool_name": name, "arguments": arguments}}),
        result: translated_allow(),
    }
}

/// The lane's answer, or its error, for one call.
fn hold(hub: &Hub, config: ConfigEpoch, call: Call<'_>) -> Result<Result<Option<Value>>> {
    let lanes = Lanes::build(handles(hub, config)?, None);
    let held = runtime()?.block_on(lanes.hold_open().hold(HoldInput {
        scope: &call.scope,
        session: call.session,
        hook_type: call.hook_type,
        source: "claude",
        payload: &call.payload,
        result: &call.result,
        translate: &translate,
    }));
    Ok(held.map(|held| held.map(Value::Object)))
}

/// Pin: a rule or adapter denial is final. The hold is never reached, so an approval can never
/// replace it (hooks.py:620-622, hook_responses.py:229-251).
#[test]
fn a_denial_is_never_overwritten_by_an_approval() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let row = session(&hub, "web_chat", Some(json!(["tool:Edit"])))?;
    for denied in [
        json!({"continue": false}),
        json!({"decision": "block"}),
        json!({"decision": "DENY"}),
        json!({"permissionDecision": "Deny"}),
        json!({"hookSpecificOutput": {"decision": {"behavior": "deny"}}}),
        json!({"hookSpecificOutput": {"permissionDecision": "deny", "reason": "rule"}}),
    ] {
        for hook_type in ["PreToolUse", "PermissionRequest", "AskUserQuestion"] {
            let call = Call {
                result: object(denied.clone()),
                hook_type,
                ..web_tool(&row, "Edit", json!({"file_path": "/x"}))
            };
            let held = hold(&hub, ConfigEpoch::unpublished(), call)?;
            assert_eq!(held?, None, "{hook_type} {denied}");
        }
    }
    Ok(())
}

/// Without Interactions, Python returns before the auto-allow (hook_hold_open.py:113-115), so
/// every local web-chat delivery keeps its translated answer. That covers a session-approved
/// tool (legacy key), project rules at the trusted hub checkout (never the payload cwd), the
/// global defaults, published global rules, the built-in exemptions and a tool that needs a
/// human. None of them approves and none errors.
#[test]
fn without_interactions_every_web_chat_case_keeps_its_answer() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    project_rules(&hub, &["tool:Ed*"])?;
    session(&hub, "web_chat", None)?;
    let cases: [(Option<Value>, ConfigEpoch, &str, Value); 9] = [
        (
            Some(json!(["Edit"])),
            ConfigEpoch::unpublished(),
            "Edit",
            json!({"file_path": "/x"}),
        ),
        (
            None,
            ConfigEpoch::unpublished(),
            "Edit",
            json!({"file_path": "/x"}),
        ),
        (None, ConfigEpoch::unpublished(), "Read", json!({})),
        (None, global_rules(json!(["tool:Wr*"])), "Write", json!({})),
        (
            None,
            ConfigEpoch::unpublished(),
            "mcp__gobby__call_tool",
            json!({"server_name": "gobby-tasks", "tool_name": "list_tasks"}),
        ),
        (
            None,
            ConfigEpoch::unpublished(),
            "mcp__gobby__list_tools",
            json!({}),
        ),
        (
            None,
            ConfigEpoch::unpublished(),
            "Bash",
            json!({"command": "gcode search hold"}),
        ),
        (
            None,
            ConfigEpoch::unpublished(),
            "Bash",
            json!({"command": "gcode search x > out"}),
        ),
        (
            None,
            ConfigEpoch::unpublished(),
            "mcp__gobby__call_tool",
            json!({"server_name": "acme", "tool_name": "create_issue"}),
        ),
    ];
    for (approved, config, name, arguments) in cases {
        let row = restyle(&hub, "web_chat", approved.clone())?;
        for hook_type in ["PreToolUse", "AskUserQuestion"] {
            let mut call = Call {
                hook_type,
                ..web_tool(&row, name, arguments.clone())
            };
            call.payload["cwd"] = json!("/somewhere/else");
            let held = hold(&hub, config.clone(), call)?;
            assert!(
                matches!(held, Ok(None)),
                "{hook_type} {name} {approved:?}: got {held:?}"
            );
        }
    }
    Ok(())
}

/// Rust-only hardening, with no Python counterpart (Python has no remote epoch): web-chat holds
/// need local admission, so a remote delivery of a held hook kind is refused, even for a tool
/// the session approved and with Interactions absent (hold_open.rs apply).
#[test]
fn web_chat_holds_require_local_admission() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let row = session(&hub, "web_chat", Some(json!(["tool:Edit"])))?;
    for hook_type in ["PreToolUse", "AskUserQuestion"] {
        let call = Call {
            scope: EpochScope::Remote(Uuid::from_u128(0x10)),
            hook_type,
            ..web_tool(&row, "Edit", json!({"file_path": "/x"}))
        };
        let held = hold(&hub, ConfigEpoch::unpublished(), call)?;
        assert!(held.is_err(), "{hook_type} must be refused, got {held:?}");
    }
    Ok(())
}

/// What the hold leaves alone keeps the translated answer: no session, a terminal session's
/// tool, an unmapped hook type, and web-chat PermissionRequest and PostToolUse
/// (hook_responses.py:193-197, hold_open.rs apply).
#[test]
fn deliveries_outside_the_hold_keep_their_answer() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    let terminal = session(&hub, "terminal", None)?;
    let call = Call {
        session: None,
        ..web_tool(&terminal, "Edit", json!({"file_path": "/x"}))
    };
    assert_eq!(hold(&hub, ConfigEpoch::unpublished(), call)??, None);
    let call = web_tool(&terminal, "Edit", json!({"file_path": "/x"}));
    assert_eq!(hold(&hub, ConfigEpoch::unpublished(), call)??, None);
    // A terminal AskUserQuestion with no Interactions bound: Python's missing communications
    // manager returns None (hook_hold_open.py:71-76).
    for hook_type in ["PermissionRequest", "PostToolUse"] {
        let call = Call {
            hook_type,
            payload: json!({"input_data": {
                "tool_name": "AskUserQuestion", "tool_use_id": "t1", "tool_input": {"questions": []},
            }}),
            ..web_tool(&terminal, "AskUserQuestion", json!({}))
        };
        let held = hold(&hub, ConfigEpoch::unpublished(), call)??;
        assert_eq!(held, None, "terminal {hook_type}");
    }
    let web = SessionRow {
        session_type: "web_chat".to_owned(),
        ..terminal
    };
    for hook_type in ["SessionStart", "Stop", "PermissionRequest", "PostToolUse"] {
        let call = Call {
            hook_type,
            ..web_tool(&web, "Edit", json!({"file_path": "/x"}))
        };
        let held = hold(&hub, ConfigEpoch::unpublished(), call)??;
        assert_eq!(held, None, "{hook_type}");
    }
    Ok(())
}
