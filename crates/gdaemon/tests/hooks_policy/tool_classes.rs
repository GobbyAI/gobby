//! The composed rule pass classifies tools as their registrations declare them. A tool registered
//! `terminal_control` is an operator tool, which a step's MCP allow-list does not bind
//! (`is_operator_tool`, src/gobby/workflows/enforcement/blocking.py:261-276;
//! src/gobby/workflows/engine/enforcement_checks.py:733). A tool registered `read_only` is
//! admitted by the same handle (engine/enforcement_checks.py:802, :951-956).

use std::sync::Arc;

use anyhow::{Result, anyhow, ensure};
use axum::http::request::Parts;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::mcp::{ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_runtime::policy::{
    PolicySeams, RegisteredTools, RulePasses, adapter_execution, rule_pass,
};
use gobby_daemon::mcp::dispatch::{CallContext, CanonicalCall, PolicyOutcome};
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::mcp::routing::BackendTable;
use serde_json::{Map, Value, json};

use super::{MCP_SERVER, context, run, seams, seed_rule, tool};
use crate::hook_execution::{Delivery, EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};

/// Registered `terminal_control`.
pub(crate) const TERMINAL_TOOL: &str = "fixture-terminal-tool";
/// Registered `read_only`.
const READ_ONLY_TOOL: &str = "fixture-read-only-tool";
/// Registered with neither flag.
pub(crate) const PLAIN_TOOL: &str = "fixture-plain-tool";
/// The one MCP tool the step lists.
const LISTED_TOOL: &str = "fixture-listed-tool";
const TERMINAL_REASON: &str = "a synthetic rule saw the terminal tool as an operator tool";
const PLAIN_REASON: &str = "a synthetic rule saw the plain tool as an operator tool";

/// A synthetic family registering one tool of each class on the fixture server.
struct ClassedTools;

impl ToolFamily for ClassedTools {
    fn server(&self) -> ToolServer {
        let tool = |name: &'static str| {
            ToolDefinition::from_input_schema(
                name,
                "Synthetic classed tool",
                json!({"type": "object"}),
                |_: ToolContext, _: Value| async { Ok(Value::Null) },
            )
        };
        ToolServer::new(
            MCP_SERVER,
            "Synthetic tool classes",
            vec![
                tool(TERMINAL_TOOL).terminal_control(true),
                tool(READ_ONLY_TOOL).read_only(true),
                tool(PLAIN_TOOL),
            ],
        )
    }
}

/// No caller session resolves: these tools are only registered, never dispatched.
pub(super) struct NoCallers;

impl CallerSessions for NoCallers {
    fn resolve<'a>(
        &'a self,
        _: &'a Parts,
        _: &'a str,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async { None })
    }
}

/// The gateway's registrations, as serve fills its slot: the slot and the tools it points at,
/// which the caller keeps alive while the slot is read.
pub(crate) struct Registered {
    pub(crate) slot: NativeToolsSlot,
    _tools: Arc<NativeTools>,
}

impl Registered {
    pub(crate) fn new() -> Result<Self> {
        let registry = ToolRegistry::new(vec![Box::new(ClassedTools)])?;
        let table = BackendTable::new(std::iter::empty(), None)?;
        let tools = Arc::new(NativeTools::new(registry, table, Arc::new(NoCallers)));
        let slot = NativeToolsSlot::default();
        slot.fill(&tools);
        Ok(Self {
            slot,
            _tools: tools,
        })
    }

    pub(crate) fn handle(&self) -> Arc<dyn RegisteredTools> {
        Arc::new(self.slot.clone())
    }
}

/// A hub whose session is on a step that lists one MCP tool, and the passes over the
/// registrations.
fn stepped() -> Result<(Hub, Registered, RulePasses)> {
    let hub = step_hub()?;
    let (registered, passes) = passes(&hub)?;
    Ok((hub, registered, passes))
}

/// A hub whose session is on a step that lists one MCP tool.
fn step_hub() -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let snapshot = json!({"steps": [
        {"name": "work", "allowed_mcp_tools": [format!("{MCP_SERVER}:{LISTED_TOOL}")]},
    ]});
    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    admin.execute(
        "INSERT INTO agent_step_instances (id, session_id, agent_name, current_step, snapshot_json)
         VALUES (gen_random_uuid(), $1::text::uuid, 'fixture-seat', 'work', $2::text::jsonb)",
        &[&SESSION, &snapshot.to_string()],
    )?;
    Ok(hub)
}

fn passes(hub: &Hub) -> Result<(Registered, RulePasses)> {
    let registered = Registered::new()?;
    let passes = passes_over(hub, registered.handle())?;
    Ok((registered, passes))
}

fn passes_over(hub: &Hub, registrations: Arc<dyn RegisteredTools>) -> Result<RulePasses> {
    Ok(rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        PolicySeams {
            registrations,
            ..seams(hub)
        },
    ))
}

/// The gateway's decision on a call to `tool` on the fixture server.
fn gateway(passes: &RulePasses, tool: &str) -> Result<PolicyOutcome> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let call = CanonicalCall {
        server: MCP_SERVER.to_owned(),
        tool: tool.to_owned(),
        arguments: Map::new(),
    };
    let caller = CallContext::new(SESSION, Some(PROJECT.to_owned()));
    runtime
        .block_on(passes.gateway.before(&caller, &call))
        .map_err(|error| anyhow!("the gateway pass failed: {error:?}"))
}

/// The hook door's permission decision on a Claude before-tool `call`, and the whole response.
fn hook_door(hub: &Hub, passes: RulePasses, call: Value) -> Result<(String, String)> {
    let port = adapter_execution(context(hub, &Arc::default(), &Arc::default(), passes.hook)?);
    let delivery = Delivery::claude("pre-tool-use", EpochScope::Local, call).header(SESSION);
    let outcome =
        run(&port, &delivery)?.map_err(|error| anyhow!("the delivery failed: {error:?}"))?;
    ensure!(outcome.evaluated, "the composed pass evaluated the call");
    let decision = outcome
        .response
        .get("hookSpecificOutput")
        .and_then(|output| output.get("permissionDecision"))
        .and_then(Value::as_str)
        .unwrap_or("allow")
        .to_owned();
    Ok((decision, Value::Object(outcome.response).to_string()))
}

fn unlisted(outcome: &PolicyOutcome) -> bool {
    matches!(outcome, PolicyOutcome::Deny(payload)
        if payload["error"].as_str().is_some_and(|error| error.contains("is not allowed in the 'work' step")))
}

/// A call to the registered terminal-control tool passes the gateway although the step does not
/// list it.
#[test]
fn gateway_exempts_a_registered_terminal_tool_from_the_step_list() -> Result<()> {
    let (_hub, _registered, passes) = stepped()?;
    let decided = gateway(&passes, TERMINAL_TOOL)?;
    assert!(
        matches!(decided, PolicyOutcome::Allow),
        "a terminal-control registration is an operator tool: {decided:?}"
    );
    Ok(())
}

/// The hook door's pass exempts the same registered terminal-control tool.
#[test]
fn hook_door_exempts_a_registered_terminal_tool_from_the_step_list() -> Result<()> {
    let (hub, _registered, passes) = stepped()?;
    let call = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "PreToolUse",
        "tool_name": "mcp__gobby__call_tool",
        "tool_input": {"server_name": MCP_SERVER, "tool_name": TERMINAL_TOOL, "arguments": {}},
    });
    let (decision, response) = hook_door(&hub, passes, call)?;
    assert_eq!(
        decision, "allow",
        "a terminal-control registration is an operator tool: {response}"
    );
    Ok(())
}

/// A rule's `is_operator_tool` answers from the registrations: true for the terminal-control
/// tool, false for the plain one. Only the terminal rule blocks.
#[test]
fn is_operator_tool_reads_the_registered_terminal_class() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    for (name, priority, operator, reason) in [
        ("fixture-plain-operator", 10, PLAIN_TOOL, PLAIN_REASON),
        (
            "fixture-terminal-operator",
            20,
            TERMINAL_TOOL,
            TERMINAL_REASON,
        ),
    ] {
        seed_rule(
            &hub,
            name,
            priority,
            json!({"event": "before_tool", "when": format!("is_operator_tool('{operator}')"),
                   "effects": [{"type": "block", "tools": ["Read"], "reason": reason}]}),
        )?;
    }
    let (_registered, passes) = passes(&hub)?;
    let (decision, response) = hook_door(&hub, passes, tool("Read", &hub))?;
    assert_eq!(
        decision, "deny",
        "the terminal tool is an operator tool: {response}"
    );
    assert!(
        response.contains(TERMINAL_REASON) && !response.contains(PLAIN_REASON),
        "only the terminal rule blocks: {response}"
    );
    Ok(())
}

/// Fail closed: before serve fills the slot, no tool is an operator tool, so the terminal-control
/// tool stays held to the step's list.
#[test]
fn gateway_holds_a_terminal_tool_while_the_slot_is_unfilled() -> Result<()> {
    let hub = step_hub()?;
    let passes = passes_over(&hub, Arc::new(NativeToolsSlot::default()))?;
    let decided = gateway(&passes, TERMINAL_TOOL)?;
    assert!(
        unlisted(&decided),
        "an unfilled slot grants no exemption: {decided:?}"
    );
    Ok(())
}

/// Fail closed: once serve drops the tools the slot pointed at, no tool is an operator tool.
#[test]
fn gateway_holds_a_terminal_tool_after_the_tools_drop() -> Result<()> {
    let hub = step_hub()?;
    let (registered, passes) = passes(&hub)?;
    drop(registered);
    let decided = gateway(&passes, TERMINAL_TOOL)?;
    assert!(
        unlisted(&decided),
        "dropped tools grant no exemption: {decided:?}"
    );
    Ok(())
}

/// Guard: a registered read-only tool is admitted through the same registrations.
#[test]
fn gateway_admits_a_registered_read_only_tool() -> Result<()> {
    let (_hub, _registered, passes) = stepped()?;
    let decided = gateway(&passes, READ_ONLY_TOOL)?;
    assert!(
        matches!(decided, PolicyOutcome::Allow),
        "a read-only registration is admitted: {decided:?}"
    );
    Ok(())
}

/// Guard: a registered tool with neither flag is held to the step's list.
#[test]
fn gateway_holds_a_plain_tool_to_the_step_list() -> Result<()> {
    let (_hub, _registered, passes) = stepped()?;
    let decided = gateway(&passes, PLAIN_TOOL)?;
    assert!(
        unlisted(&decided),
        "an unlisted plain tool is refused: {decided:?}"
    );
    Ok(())
}
