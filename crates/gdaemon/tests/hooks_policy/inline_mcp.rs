//! A rule's inline tool call runs in-process as the session the hook is bound to, below the
//! gateway's own policy (`_build_inline_mcp_dispatcher`, src/gobby/hooks/factory.py:391-523).
//! The caller comes from the stored session row, never from a rule's argument. A hook that gives
//! no such caller, or a tool Python still serves, fails the call, and the rule sees the failure.
//!
//! The door cannot reach three of the refusals, so their unit rows come with the dispatcher: a
//! node hook that names a conversation is answered 403 before any rule runs, and a session row
//! cannot lack a project, a machine or a machine owner (NOT NULL columns).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow};
use gobby_core::admission::AgentClaims;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::mcp::{
    ToolCaller, ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_runtime::policy::{
    PolicySeams, RulePasses, adapter_execution, rule_pass,
};
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch,
};
use gobby_daemon::mcp::intercept::NativeTools;
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use serde_json::{Map, Value, json};

use super::tool_classes::NoCallers;
use super::{
    BLOCK_REASON, BLOCK_RULE, GATEWAY_TOOL, MCP_SERVER, context, run, seams, seed_rule,
    session_variables, tool,
};
use crate::hook_execution::{
    Delivery, EXTERNAL, HUB, Hub, NODE_PROJECT, OWNER, PROJECT, SESSION, uuid,
};

#[path = "inline_mcp/held_tool.rs"]
mod held_tool;

/// Dispatched in-process.
const NATIVE_TOOL: &str = "fixture-inline-tool";
/// Registered here and still served by Python.
const PYTHON_TOOL: &str = "fixture-python-tool";
/// The variable the rule sets when its call succeeds.
const SUCCEEDED: &str = "fixture_inline_ok";
/// The variable the rule sets before its call, so a failed call still shows that the rule ran.
const RAN: &str = "fixture_inline_ran";
const RUN: &str = "66666666-7777-4888-8999-aaaaaaaaaaaa";
const OTHER: &str = "77777777-8888-4999-8aaa-bbbbbbbbbbbb";

/// One call a tool handler received.
#[derive(Clone, Debug)]
struct Seen {
    tool: &'static str,
    context: ToolContext,
    arguments: Value,
}

type SeenLog = Arc<Mutex<Vec<Seen>>>;

/// Two synthetic tools that record the calls they receive.
struct RecordedTools(SeenLog);

impl ToolFamily for RecordedTools {
    fn server(&self) -> ToolServer {
        let tool = |name: &'static str| {
            let log = Arc::clone(&self.0);
            ToolDefinition::from_input_schema(
                name,
                "Synthetic recorded tool",
                json!({"type": "object", "properties": {
                    "note": {"type": "string"},
                    "session_id": {"type": "string"},
                }}),
                move |context: ToolContext, arguments: Value| {
                    if let Ok(mut log) = log.lock() {
                        log.push(Seen {
                            tool: name,
                            context,
                            arguments,
                        });
                    }
                    async { Ok(json!({"fixture": "inline result"})) }
                },
            )
        };
        ToolServer::new(
            MCP_SERVER,
            "Synthetic recorded tools",
            vec![tool(NATIVE_TOOL), tool(PYTHON_TOOL)],
        )
    }
}

/// The gateway's policy, which refuses every call. An inline call runs below it
/// (`enforce_workflow=False`, factory.py:475).
struct ClosedGateway;

impl PreDispatch for ClosedGateway {
    fn deadline(&self) -> Duration {
        Duration::from_secs(5)
    }

    fn before<'a>(
        &'a self,
        _: &'a CallContext,
        _: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async {
            Ok(PolicyOutcome::Deny(
                json!({"error": "the fixture gateway is closed"}),
            ))
        })
    }
}

/// Seeds a before-tool rule that sets `RAN`, then calls `tool` inline with `arguments`.
fn calling_rule(hub: &Hub, tool: &str, arguments: Value, block_on_failure: bool) -> Result<()> {
    seed_rule(
        hub,
        "fixture-inline-call",
        10,
        json!({"event": "before_tool", "effects": [
            {"type": "set_variable", "variable": RAN, "value": true},
            {
                "type": "mcp_call",
                "server": MCP_SERVER,
                "tool": tool,
                "arguments": arguments,
                "inject_result": true,
                "block_on_failure": block_on_failure,
                "success_variable": SUCCEEDED,
            },
        ]}),
    )
}

/// A hub that holds the Claude session `EXTERNAL` as `SESSION`.
fn claude_hub() -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    Ok(hub)
}

/// Adds the session `OTHER`, and a running agent run between it and `SESSION`.
fn agent_run(hub: &Hub, parent: &str, child: &str) -> Result<()> {
    hub.session(OTHER, "claude-external-2", HUB, "claude", PROJECT)?;
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(&format!(
        "INSERT INTO agent_runs
             (id, machine_id, parent_session_id, child_session_id, provider, prompt, status)
         VALUES ('{RUN}', '{HUB}', '{parent}', '{child}', 'claude', 'Fixture run', 'running');
         UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{child}';"
    ))?;
    Ok(())
}

fn before_tool(hub: &Hub) -> Delivery {
    Delivery::claude("pre-tool-use", EpochScope::Local, tool("Read", hub)).header(SESSION)
}

/// `before_tool` with no conversation named in its body.
fn unnamed(hub: &Hub) -> Delivery {
    let mut input = tool("Read", hub);
    if let Some(body) = input.as_object_mut() {
        body.remove("session_id");
    }
    Delivery::claude("pre-tool-use", EpochScope::Local, input)
}

/// What the hook answered, and the calls the tools received.
struct Answer {
    decision: String,
    reason: String,
    calls: Vec<Seen>,
}

/// The production rule passes over the tools recorded in `log`. The slot holds the tools weakly,
/// so the caller keeps them until its call is answered.
fn recorded_passes(hub: &Hub, log: &SeenLog) -> Result<(RulePasses, Arc<NativeTools>)> {
    let registry = ToolRegistry::new(vec![Box::new(RecordedTools(Arc::clone(log)))])?;
    let table = BackendTable::new(
        [
            (ToolKey::new(MCP_SERVER, NATIVE_TOOL), Backend::Native),
            (ToolKey::new(MCP_SERVER, PYTHON_TOOL), Backend::Proxy),
        ],
        Some(Arc::new(ClosedGateway)),
    )?;
    let tools = Arc::new(NativeTools::new(registry, table, Arc::new(NoCallers)));
    let inline_tools = NativeToolsSlot::default();
    inline_tools.fill(&tools);
    let passes = rule_pass(
        Arc::clone(&hub.pool),
        uuid(HUB)?,
        PolicySeams {
            inline_tools,
            ..seams(hub)
        },
    );
    Ok((passes, tools))
}

/// Delivers `delivery` through the production door and rule pass over the recorded tools.
fn deliver(hub: &Hub, delivery: &Delivery) -> Result<Answer> {
    let log = SeenLog::default();
    let (passes, _tools) = recorded_passes(hub, &log)?;
    let port = adapter_execution(context(hub, &Arc::default(), &Arc::default(), passes.hook)?);

    let outcome = run(&port, delivery)?.map_err(|error| anyhow!("door refused: {error:?}"))?;

    let output = outcome.response.get("hookSpecificOutput");
    let text = |key: &str| {
        output
            .and_then(|output| output.get(key))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let calls = log
        .lock()
        .map_err(|_| anyhow!("the call log is poisoned"))?
        .clone();
    Ok(Answer {
        decision: text("permissionDecision").unwrap_or_else(|| "allow".to_owned()),
        reason: text("permissionDecisionReason").unwrap_or_default(),
        calls,
    })
}

/// Asserts that the rule's call to `tool` failed, blocked the hook and reached no handler.
fn assert_failed(answer: &Answer, tool: &str, case: &str) {
    assert_eq!(answer.decision, "deny", "{case}: the failure blocks");
    assert!(
        answer.reason.contains(&format!(
            "Auto-heal prerequisite failed: {MCP_SERVER}/{tool}: "
        )),
        "{case}: {}",
        answer.reason
    );
    assert!(answer.calls.is_empty(), "{case}: {:?}", answer.calls);
}

/// I1 a (FAIL at RED: the bound port refuses every call). The call runs as the bound session,
/// whose id is filled in, and an argument the tool does not declare is stripped (factory.py:430-476).
#[test]
fn i1_an_inline_call_runs_as_the_bound_session() -> Result<()> {
    let hub = claude_hub()?;
    let arguments = json!({"note": "from the rule", "undeclared": "dropped"});
    calling_rule(&hub, NATIVE_TOOL, arguments, true)?;

    let answer = deliver(&hub, &before_tool(&hub))?;

    assert_eq!(answer.decision, "allow", "{}", answer.reason);
    let [call] = answer.calls.as_slice() else {
        return Err(anyhow!("one inline call, got {:?}", answer.calls));
    };
    assert_eq!(call.tool, NATIVE_TOOL);
    assert_eq!(
        call.context.caller,
        Some(ToolCaller::Session {
            session_id: SESSION.to_owned(),
            user_id: Some(OWNER.to_owned()),
            project_id: PROJECT.to_owned(),
        })
    );
    assert_eq!(call.context.session_id.as_deref(), Some(SESSION));
    assert_eq!(call.context.project_id.as_deref(), Some(PROJECT));
    assert_eq!(
        call.arguments,
        json!({"note": "from the rule", "session_id": SESSION})
    );
    assert_eq!(session_variables(&hub)?.get(SUCCEEDED), Some(&json!(true)));
    Ok(())
}

/// I1 a (FAIL at RED, as above). A session an agent run owns calls as that run's agent. The
/// run's hook carries the run's verified token: an agent-run header nobody verified matches no
/// row, so it names no caller.
#[test]
fn i1_an_agent_sessions_inline_call_runs_as_its_agent_run() -> Result<()> {
    let hub = claude_hub()?;
    agent_run(&hub, OTHER, SESSION)?;
    calling_rule(&hub, NATIVE_TOOL, json!({}), true)?;
    let mut delivery = before_tool(&hub).agent_run();
    delivery.agent = Some(AgentClaims {
        kind: "session".to_owned(),
        session_id: SESSION.to_owned(),
        project_id: PROJECT.to_owned(),
        machine_id: HUB.to_owned(),
        agent_run_id: Some(RUN.to_owned()),
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    });

    let answer = deliver(&hub, &delivery)?;

    assert_eq!(answer.decision, "allow", "{}", answer.reason);
    let callers: Vec<_> = answer
        .calls
        .iter()
        .map(|call| &call.context.caller)
        .collect();
    assert_eq!(
        callers,
        [&Some(ToolCaller::Agent {
            session_id: SESSION.to_owned(),
            user_id: Some(OWNER.to_owned()),
            project_id: PROJECT.to_owned(),
            agent_run_id: Some(RUN.to_owned()),
        })]
    );
    Ok(())
}

/// I1 b (FAIL at RED, as above). A rule that names another session passes that id to the tool as
/// an argument. The caller and the call's session stay the bound one, where Python moves its context
/// to the named session (recorded difference).
#[test]
fn i1_a_rules_session_argument_never_changes_the_caller() -> Result<()> {
    let hub = claude_hub()?;
    hub.session(OTHER, "claude-external-2", HUB, "claude", PROJECT)?;
    calling_rule(&hub, NATIVE_TOOL, json!({"session_id": OTHER}), true)?;

    let answer = deliver(&hub, &before_tool(&hub))?;

    assert_eq!(answer.decision, "allow", "{}", answer.reason);
    let [call] = answer.calls.as_slice() else {
        return Err(anyhow!("one inline call, got {:?}", answer.calls));
    };
    assert_eq!(call.arguments["session_id"], json!(OTHER));
    assert_eq!(call.context.session_id.as_deref(), Some(SESSION));
    assert_eq!(
        call.context.caller,
        Some(ToolCaller::Session {
            session_id: SESSION.to_owned(),
            user_id: Some(OWNER.to_owned()),
            project_id: PROJECT.to_owned(),
        })
    );
    Ok(())
}

/// I1 d (PASS at RED, where every call is refused: a guard for GREEN). A verified agent whose credential names
/// another session or another project than the bound one gives the call no caller, so it fails.
#[test]
fn i1_a_credential_for_another_session_or_project_makes_no_inline_call() -> Result<()> {
    let claims = |project: &str, run: Option<&str>| AgentClaims {
        kind: "session".to_owned(),
        session_id: SESSION.to_owned(),
        project_id: project.to_owned(),
        machine_id: HUB.to_owned(),
        agent_run_id: run.map(str::to_owned),
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    };

    // The run was minted for `SESSION` and is now bound to `OTHER`, which the hook speaks for.
    let hub = claude_hub()?;
    agent_run(&hub, SESSION, OTHER)?;
    calling_rule(&hub, NATIVE_TOOL, json!({}), true)?;
    let mut rebound = unnamed(&hub).header(SESSION).agent_run();
    rebound.agent = Some(claims(PROJECT, Some(RUN)));
    assert_failed(&deliver(&hub, &rebound)?, NATIVE_TOOL, "another session");

    let hub = claude_hub()?;
    calling_rule(&hub, NATIVE_TOOL, json!({}), true)?;
    let mut elsewhere = before_tool(&hub);
    elsewhere.agent = Some(claims(NODE_PROJECT, None));
    assert_failed(&deliver(&hub, &elsewhere)?, NATIVE_TOOL, "another project");
    Ok(())
}

/// I1 e (PASS at RED, as I1 d: a guard for GREEN). A hook bound to no session has no
/// caller to run as, so its rule's call fails.
#[test]
fn i1_a_hook_with_no_session_makes_no_inline_call() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    calling_rule(&hub, NATIVE_TOOL, json!({}), true)?;

    let answer = deliver(&hub, &unnamed(&hub))?;

    assert_failed(&answer, NATIVE_TOOL, "no session");
    Ok(())
}

/// I1 f (PASS at RED, as I1 d: a guard for GREEN). A tool Python still serves fails the
/// call: it blocks when the rule asks for that, and never counts as a success.
#[test]
fn i1_a_tool_python_still_serves_fails_the_inline_call() -> Result<()> {
    for block_on_failure in [true, false] {
        let hub = claude_hub()?;
        calling_rule(&hub, PYTHON_TOOL, json!({}), block_on_failure)?;

        let answer = deliver(&hub, &before_tool(&hub))?;

        if block_on_failure {
            assert_failed(&answer, PYTHON_TOOL, "blocking");
        } else {
            assert_eq!(answer.decision, "allow", "{}", answer.reason);
            assert!(answer.calls.is_empty(), "{:?}", answer.calls);
        }
        let variables = session_variables(&hub)?;
        assert_eq!(variables.get(RAN), Some(&json!(true)), "the rule ran");
        assert_eq!(
            variables.get(SUCCEEDED),
            None,
            "block_on_failure {block_on_failure}"
        );
    }
    Ok(())
}

/// I1 g (PASS at RED, as I1 d: a guard for GREEN). The gateway shares the hook door's driver, and a
/// rule's inline call is refused there too, even for a tool this daemon serves. The refusal is a
/// failure, never a deferred or successful call: it blocks when the rule asks for that, nothing
/// the rule does on success happens, and another rule's block stands with its own reason. The
/// gateway's answer carries no context, so an injected line has no outcome to assert here.
#[test]
fn i1_the_gateway_refuses_a_rules_inline_call() -> Result<()> {
    for (block_on_failure, other_block) in
        [(true, false), (false, false), (true, true), (false, true)]
    {
        let case = format!("block_on_failure {block_on_failure}, other block {other_block}");
        let hub = claude_hub()?;
        seed_rule(
            &hub,
            "fixture-inline-call",
            10,
            json!({"event": "before_tool", "effects": [
                {"type": "set_variable", "variable": RAN, "value": true},
                {
                    "type": "mcp_call",
                    "server": MCP_SERVER,
                    "tool": NATIVE_TOOL,
                    "arguments": {},
                    "inject_result": true,
                    "block_on_failure": block_on_failure,
                    "block_on_success": true,
                    "success_variable": SUCCEEDED,
                },
            ]}),
        )?;
        if other_block {
            // Runs after the calling rule, so the call is made before this rule blocks.
            seed_rule(
                &hub,
                BLOCK_RULE,
                20,
                json!({"event": "before_tool", "effects": [{
                    "type": "block",
                    "mcp_tools": [format!("{MCP_SERVER}:{GATEWAY_TOOL}")],
                    "reason": BLOCK_REASON,
                }]}),
            )?;
        }
        let log = SeenLog::default();
        let (passes, _tools) = recorded_passes(&hub, &log)?;
        let caller = CallContext::new(SESSION, Some(PROJECT.to_owned()));
        let call = CanonicalCall {
            server: MCP_SERVER.to_owned(),
            tool: GATEWAY_TOOL.to_owned(),
            arguments: Map::new(),
        };

        let decided = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(passes.gateway.before(&caller, &call));

        let error = match &decided {
            Ok(PolicyOutcome::Allow) => None,
            Ok(PolicyOutcome::Deny(payload)) => payload["error"].as_str(),
            _ => return Err(anyhow!("{case}: the gateway decides: {decided:?}")),
        };
        assert_eq!(
            error.is_some(),
            block_on_failure || other_block,
            "{case}: {decided:?}"
        );
        let error = error.unwrap_or_default();
        assert_eq!(
            error.contains(&format!(
                "Auto-heal prerequisite failed: {MCP_SERVER}/{NATIVE_TOOL}: "
            )),
            block_on_failure,
            "{case}: {error}"
        );
        assert_eq!(error.contains(BLOCK_REASON), other_block, "{case}: {error}");
        assert!(!error.contains("Intercepted by"), "{case}: {error}");
        let calls = log
            .lock()
            .map_err(|_| anyhow!("the call log is poisoned"))?
            .clone();
        assert!(calls.is_empty(), "{case}: {calls:?}");
        let variables = session_variables(&hub)?;
        assert_eq!(
            variables.get(RAN),
            Some(&json!(true)),
            "{case}: the rule ran"
        );
        assert_eq!(variables.get(SUCCEEDED), None, "{case}");
    }
    Ok(())
}
