//! First-turn MCP discovery through the door (orders 5230/5231). The engine asks for the
//! `gobby-*` server inventory on a session's first prompt (gworkflows recovery.rs:214-223,
//! core.py:467-479); the door lends serve's registry to that call and marks `servers_listed`
//! through the delivery's one receipt. The server here is synthetic.

use std::sync::Arc;

use anyhow::{Result, anyhow};
use axum::http::request::Parts as InboundParts;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::mcp::{ToolFamily, ToolRegistry, ToolServer};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::receipt_store;
use gobby_daemon::mcp::dispatch::CallContext;
use gobby_daemon::mcp::intercept::{CallerSessions, NativeTools};
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_workflows::engine::driver::{DriverError, DriverOutcome};
use gobby_workflows::engine::receipt_effects::StagedEffects;
use gobby_workflows::event::HookResponse;
use serde_json::{Value, json};

use super::{
    Delivery, ENVELOPE, EXTERNAL, HUB, Hub, PROJECT, Parts, Recorder, Reply, SESSION, binding,
    decided, run,
};

const SERVER: &str = "gobby-synthetic-inventory";
/// The line the inventory renders for a connected server (mcp/server_inventory.rs).
const LISTED: &str = "- gobby-synthetic-inventory (connected)";
const INVENTORY: &str = "**Available MCP Servers:**";
const MARK: &str = "fixture_rule_mark";

/// A served registry holding one synthetic server with no tools.
struct Inventory;

impl ToolFamily for Inventory {
    fn server(&self) -> ToolServer {
        ToolServer::new(SERVER, "Synthetic inventory server", Vec::new())
    }
}

/// No call names a caller session.
struct NoCallers;

impl CallerSessions for NoCallers {
    fn resolve<'a>(
        &'a self,
        _inbound: &'a InboundParts,
        _reference: &'a str,
        _project: Option<&'a str>,
    ) -> BoxFut<'a, Option<CallContext>> {
        Box::pin(async { None })
    }
}

/// The native tools serve would hold; the caller keeps them alive while the slot points at them.
fn served() -> Result<Arc<NativeTools>> {
    let registry = ToolRegistry::new(vec![Box::new(Inventory) as Box<dyn ToolFamily>])
        .map_err(|error| anyhow!("registry: {error:?}"))?;
    let table = BackendTable::new(Vec::<(ToolKey, Backend)>::new(), None)
        .map_err(|error| anyhow!("table: {error:?}"))?;
    Ok(Arc::new(NativeTools::new(
        registry,
        table,
        Arc::new(NoCallers),
    )))
}

/// The engine's first-turn call (recovery.rs:217-222), as a pass's metadata carries it.
fn first_turn_response() -> HookResponse {
    let mut response = HookResponse::default();
    response.metadata.insert(
        "mcp_calls".into(),
        json!([{
            "server": "_proxy",
            "tool": "list_mcp_servers",
            "arguments": {"name_filter": "gobby-*"},
            "inject_result": true,
        }]),
    );
    response
}

/// An allowing pass on a session's first prompt.
fn first_turn() -> Result<DriverOutcome, DriverError> {
    Ok(decided(first_turn_response()))
}

/// The same first-turn pass, which also stages a variable of its own.
fn first_turn_marking() -> Result<DriverOutcome, DriverError> {
    Ok(DriverOutcome {
        staged_effects: StagedEffects {
            session_variables: Some(json!({ MARK: true })),
            ..StagedEffects::default()
        },
        ..decided(first_turn_response())
    })
}

/// An allowing pass on a later prompt: the engine asks for nothing once servers_listed is set.
fn later_turn() -> Result<DriverOutcome, DriverError> {
    Ok(decided(HookResponse::default()))
}

/// What one bound prompt through the door left behind.
struct Prompted {
    evaluated: bool,
    answer: String,
    pass_ran: bool,
    /// Every `hook_receipt_effects.staged_payload` for the session, oldest first.
    receipts: Vec<Value>,
    /// The session's stored variables after the delivery.
    variables: Option<Value>,
}

impl Prompted {
    fn staged_variables(&self) -> Vec<Value> {
        self.receipts
            .iter()
            .map(|payload| payload["session_variables"].clone())
            .collect()
    }
}

/// One bound session's prompt under an envelope, with the production receipt store and, when
/// given, serve's native tools in the door's slot.
fn prompt(
    tools: Option<&Arc<NativeTools>>,
    reply: Reply,
    variables: Option<Value>,
) -> Result<Prompted> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    if let Some(variables) = &variables {
        hub.variables(SESSION, variables)?;
    }
    let slot = NativeToolsSlot::default();
    if let Some(tools) = tools {
        slot.fill(tools);
    }
    let pass = Recorder::new(reply);
    let parts = Parts {
        receipts: Some(receipt_store(Arc::clone(&hub.pool)).0),
        tools: slot,
        ..Parts::with(&pass)
    };
    let input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": "UserPromptSubmit",
        "prompt": "fix the flaky row",
    });
    let delivery = Delivery::claude("user-prompt-submit", EpochScope::Local, input)
        .header(SESSION)
        .envelope(ENVELOPE);
    let outcome =
        run(&binding(&hub, parts), &delivery)?.map_err(|error| anyhow!("refused: {error:?}"))?;

    let mut admin = connect_readwrite_without_grant(hub.database.url())?;
    let receipts = admin
        .query(
            "SELECT COALESCE(staged_payload::text, 'null') FROM hook_receipt_effects
             WHERE session_id::text = $1 ORDER BY created_at, receipt_id",
            &[&SESSION],
        )?
        .iter()
        .map(|row| -> Result<Value> { Ok(serde_json::from_str(row.try_get(0)?)?) })
        .collect::<Result<Vec<_>>>()?;
    let variables = admin
        .query(
            "SELECT variables::text FROM session_variables WHERE session_id::text = $1",
            &[&SESSION],
        )?
        .first()
        .map(|row| -> Result<Value> { Ok(serde_json::from_str(row.try_get(0)?)?) })
        .transpose()?;
    Ok(Prompted {
        evaluated: outcome.evaluated,
        answer: Value::Object(outcome.response).to_string(),
        pass_ran: pass.seen().is_some(),
        receipts,
        variables,
    })
}

/// R1 (guard: the door's queued `_proxy` call reads the served registry, GREEN 5122; it failed on
/// the 5230 r3 tip through D-5161, fixed in GREEN 5231). With serve's tools in the slot, the
/// first prompt's discovery reads the served registry: the answer carries
/// the synthetic server's inventory line, and the delivery's receipt stages servers_listed.
/// Nothing settles at the door, so the stored variables do not hold it yet
/// (recorded_corpus.rs:1211-1212).
#[test]
fn the_door_lends_the_served_registry_to_first_turn_discovery() -> Result<()> {
    let tools = served()?;
    let prompted = prompt(Some(&tools), first_turn, None)?;
    assert!(prompted.pass_ran && !prompted.evaluated);
    assert!(prompted.answer.contains(INVENTORY), "{}", prompted.answer);
    assert!(prompted.answer.contains(LISTED), "{}", prompted.answer);
    assert_eq!(
        prompted.staged_variables(),
        [json!({"servers_listed": true})]
    );
    assert_eq!(
        prompted
            .variables
            .as_ref()
            .and_then(|variables| variables.get("servers_listed")),
        None
    );
    Ok(())
}

/// R2 (guard, like R1; failed on the 5230 r3 tip through D-5161). Discovery's mark rides the same receipt as the pass's own effects: the
/// delivery keeps one receipt, whose staged variables hold both (lead ruling 11b108cb: one
/// receipt step per delivery, no second settle path).
#[test]
fn first_turn_discovery_rides_the_deliverys_one_receipt() -> Result<()> {
    let tools = served()?;
    let prompted = prompt(Some(&tools), first_turn_marking, None)?;
    assert!(prompted.pass_ran && !prompted.evaluated);
    assert_eq!(
        prompted.staged_variables(),
        [json!({ MARK: true, "servers_listed": true })]
    );
    Ok(())
}

/// R4 (PASS at 5230, pin). With no served tools there is no inventory to read
/// (hooks/dispatchers/mcp.py:290-292): the pass runs, the prompt is answered, nothing is
/// refused, and no inventory reaches the agent.
#[test]
fn with_no_served_tools_first_turn_discovery_makes_no_call_and_no_refusal() -> Result<()> {
    let prompted = prompt(None, first_turn, None)?;
    assert!(prompted.pass_ran && !prompted.evaluated);
    assert!(!prompted.answer.contains(INVENTORY), "{}", prompted.answer);
    assert!(!prompted.answer.contains(LISTED), "{}", prompted.answer);
    Ok(())
}

/// R5 (PASS at 5230, pin). A session whose servers_listed is already set gets no discovery:
/// the engine asks for nothing (recovery.rs:214-216), so no inventory is read and no receipt
/// stages the mark again.
#[test]
fn a_listed_session_gets_no_discovery() -> Result<()> {
    let tools = served()?;
    let prompted = prompt(
        Some(&tools),
        later_turn,
        Some(json!({"servers_listed": true})),
    )?;
    assert!(prompted.pass_ran && !prompted.evaluated);
    assert!(!prompted.answer.contains(INVENTORY), "{}", prompted.answer);
    assert!(
        prompted
            .staged_variables()
            .iter()
            .all(|variables| variables.get("servers_listed").is_none()),
        "{:?}",
        prompted.receipts
    );
    Ok(())
}

/// R6 (RED at 5230: Rust staged the mark only when discovery returned context; GREEN 5231
/// marks on queueing, ordering.rs). Python marks the first prompt even without a proxy
/// (core.py:470-479), so with no served tools the delivery's one receipt still stages
/// servers_listed, and no inventory reaches the agent.
#[test]
fn with_no_served_tools_the_first_turn_still_marks_servers_listed() -> Result<()> {
    let prompted = prompt(None, first_turn, None)?;
    assert!(prompted.pass_ran && !prompted.evaluated);
    assert!(!prompted.answer.contains(INVENTORY), "{}", prompted.answer);
    assert_eq!(
        prompted.staged_variables(),
        [json!({"servers_listed": true})]
    );
    Ok(())
}
