//! The session-activation reconcile runs ahead of the rule pass on session start, before
//! agent and before tool, in the hook door and the MCP gateway
//! (hooks/hook_manager.py:586, :628; mcp_proxy/services/result_handling.py:141), and fails
//! open: its failure never decides a call.

use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow, ensure};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_runtime::policy::{
    PolicySeams, SessionActivation, adapter_execution, rule_pass,
};
use gobby_daemon::mcp::dispatch::{CallContext, CanonicalCall, PolicyOutcome, PreDispatch};
use gobby_ingress::adapter_execution::AdapterExecutionPort;
use gobby_workflows::engine::driver::DriverError;
use gobby_workflows::event::{HookEvent, HookEventType};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{
    BLOCK_REASON, Frames, GATEWAY_TOOL, MCP_SERVER, context, run, seams, seed_rule, seed_rules,
    session_variables, tool, unconfigured,
};
use crate::hook_execution::{Delivery, EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};

type Call = (HookEventType, Uuid, Option<Uuid>);

/// Each reconcile it is asked for, in order; with `fail` set, every one fails.
#[derive(Default)]
struct Recording {
    calls: Mutex<Vec<Call>>,
    fail: bool,
}

impl Recording {
    fn calls(&self) -> Result<Vec<Call>> {
        Ok(self
            .calls
            .lock()
            .map_err(|_| anyhow!("activation lock"))?
            .clone())
    }
}

impl SessionActivation for Recording {
    fn reconcile<'a>(
        &'a self,
        event: &'a HookEvent,
        session_id: Uuid,
        project: Option<Uuid>,
    ) -> BoxFut<'a, Result<(), DriverError>> {
        Box::pin(async move {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push((event.event_type, session_id, project));
            }
            if self.fail {
                return Err(DriverError::SeamUnavailable);
            }
            Ok(())
        })
    }
}

/// The door and the gateway over a rule pass whose reconcile is `activation`.
fn passes(
    hub: &Hub,
    activation: &Arc<Recording>,
) -> Result<(AdapterExecutionPort, Arc<dyn PreDispatch>)> {
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        unconfigured(),
        PolicySeams {
            activation: Arc::clone(activation) as Arc<dyn SessionActivation>,
            ..seams()
        },
    );
    let gateway = Arc::clone(&passes.gateway);
    let frames = Arc::new(Frames::default());
    let worker = Arc::new(Mutex::new(Vec::<(&'static str, Value)>::new()));
    let port = adapter_execution(context(hub, &frames, &worker, passes.hook)?);
    Ok((port, gateway))
}

/// A Claude hook of `name` from the hub session, with `fields` added.
fn hook(hub: &Hub, name: &str, fields: Value) -> Value {
    let mut input = json!({
        "session_id": EXTERNAL,
        "cwd": hub.project_dir,
        "machine_id": HUB,
        "hook_event_name": name,
    });
    if let (Some(input), Value::Object(fields)) = (input.as_object_mut(), fields) {
        input.extend(fields);
    }
    input
}

fn gateway_call(gateway: &Arc<dyn PreDispatch>) -> Result<bool> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let call = CanonicalCall {
        server: MCP_SERVER.to_owned(),
        tool: GATEWAY_TOOL.to_owned(),
        arguments: Map::new(),
    };
    let caller = CallContext::new(SESSION, Some(PROJECT.to_owned()));
    match runtime.block_on(gateway.before(&caller, &call)) {
        Ok(PolicyOutcome::Allow) => Ok(true),
        Ok(PolicyOutcome::Deny(_)) => Ok(false),
        other => Err(anyhow!("the gateway call answered {other:?}")),
    }
}

/// Session start, before agent and before tool reconcile their bound session ahead of the
/// pass; an after-tool hook does not; the gateway reconciles its caller's session.
#[test]
fn activation_reconciles_ahead_of_each_activating_pass() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    let activation = Arc::new(Recording::default());
    let (port, gateway) = passes(&hub, &activation)?;

    let deliveries = [
        (
            "session-start",
            hook(&hub, "SessionStart", json!({"source": "startup"})),
        ),
        (
            "user-prompt-submit",
            hook(&hub, "UserPromptSubmit", json!({"prompt": "hello"})),
        ),
        ("pre-tool-use", tool("Glob", &hub)),
        (
            "post-tool-use",
            hook(
                &hub,
                "PostToolUse",
                json!({"tool_name": "Glob", "tool_input": {"pattern": "*.md"},
                       "tool_response": "README.md"}),
            ),
        ),
    ];
    for (hook_type, input) in deliveries {
        run(
            &port,
            &Delivery::claude(hook_type, EpochScope::Local, input).header(SESSION),
        )?
        .map_err(|error| anyhow!("the {hook_type} delivery failed: {error:?}"))?;
    }
    ensure!(gateway_call(&gateway)?, "the gateway call is allowed");

    let session = uuid(SESSION)?;
    let project = Some(uuid(PROJECT)?);
    assert_eq!(
        activation.calls()?,
        vec![
            (HookEventType::SessionStart, session, project),
            (HookEventType::BeforeAgent, session, project),
            (HookEventType::BeforeTool, session, project),
            (HookEventType::BeforeTool, session, project),
        ],
        "session start, before agent, before tool and the gateway call reconcile; after tool does not"
    );
    Ok(())
}

/// A failing reconcile is called and then passed over: the pass still allows, writes and
/// blocks exactly as the rules say, in the door and the gateway.
#[test]
fn a_failed_activation_never_decides_the_pass() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_rules(&hub)?;
    seed_rule(
        &hub,
        "fixture-policy-block-gateway",
        20,
        json!({"event": "before_tool", "effects": [{
            "type": "block",
            "mcp_tools": [format!("{MCP_SERVER}:{GATEWAY_TOOL}")],
            "reason": BLOCK_REASON,
        }]}),
    )?;
    let activation = Arc::new(Recording {
        fail: true,
        ..Recording::default()
    });
    let (port, gateway) = passes(&hub, &activation)?;
    let decide = |name: &str| -> Result<Option<Value>> {
        let outcome = run(
            &port,
            &Delivery::claude("pre-tool-use", EpochScope::Local, tool(name, &hub)).header(SESSION),
        )?
        .map_err(|error| anyhow!("the {name} delivery failed: {error:?}"))?;
        ensure!(outcome.evaluated, "the pass evaluated the {name} call");
        Ok(outcome
            .response
            .get("hookSpecificOutput")
            .and_then(|output| output.get("permissionDecision"))
            .cloned())
    };

    let glob = decide("Glob")?;
    ensure!(
        glob != Some(json!("deny")),
        "the Glob call is not denied: {glob:?}"
    );
    assert_eq!(
        session_variables(&hub)?.get("fixture_composed"),
        Some(&json!(true)),
        "the pass wrote its variables after the failed reconcile"
    );
    assert_eq!(
        decide("Read")?,
        Some(json!("deny")),
        "the rule still blocks Read"
    );
    ensure!(
        !gateway_call(&gateway)?,
        "the rule still blocks the gateway call"
    );
    assert_eq!(
        activation.calls()?.len(),
        3,
        "each of the three passes called the failing reconcile first"
    );
    Ok(())
}
