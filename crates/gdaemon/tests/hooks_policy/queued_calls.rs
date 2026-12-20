//! The rule calls a pass leaves in `metadata.mcp_calls` run on the live door, after the rules and
//! before the answer (`dispatch_mcp_calls`, src/gobby/hooks/dispatchers/mcp.py:259-539;
//! `WorkflowRuleEvaluator.evaluate`, src/gobby/hooks/rule_evaluator.py:130-172).
//!
//! A call is queued when it injects no result, or when it runs in the background and the inline
//! cache does not serve it. The gateway here refuses every call, so a queued call that ran also
//! shows that no rule judged it.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, ensure};
use gobby_core::admission::AgentClaims;
use gobby_core::hook_ledger::EpochScope;
use gobby_core::mcp::{
    ToolCaller, ToolContext, ToolDefinition, ToolFamily, ToolRegistry, ToolServer,
};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::route_family::BoxFut;
use gobby_daemon::front_door::hook_execution::receipt_store;
use gobby_daemon::front_door::hook_runtime::policy::{PolicySeams, adapter_execution, rule_pass};
use gobby_daemon::mcp::dispatch::{
    CallContext, CanonicalCall, PolicyError, PolicyOutcome, PreDispatch,
};
use gobby_daemon::mcp::intercept::NativeTools;
use gobby_daemon::mcp::registry_hook::NativeToolsSlot;
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use gobby_ingress::adapter_execution::{AdapterExecutionError, AdapterExecutionPort};
use serde_json::{Value, json};
use tokio::runtime::Runtime;

use super::tool_classes::NoCallers;
use super::{
    BLOCK_REASON, BLOCK_RULE, Checkouts, ConfigEpoch, ContextExtensions, ContextParts,
    CwdMarkerCheckouts, DegradedServices, FamilyContext, FramePublisher, Frames, MCP_SERVER,
    admitted, block_rows, config_channel, seams_with_config, seed_rule, session_codex_observations,
    tool,
};
use crate::hook_execution::{
    Delivery, EXTERNAL, HUB, Hub, Logs, OWNER, PROJECT, SESSION, lane_handles, uuid,
};

/// Records its call and answers.
const QUEUED: &str = "fixture-queued-tool";
/// The same, for the call after the one a row is about.
const LATER: &str = "fixture-later-tool";
/// Answers that it failed, with `TOOL_ERROR`.
const REPORTS: &str = "fixture-failing-tool";
/// Never answers. `Door::stopped` counts the runs that were cancelled.
const HANGS: &str = "fixture-hanging-tool";
/// Registered here and still served by Python, so the call never reaches a handler.
const PROXIED: &str = "fixture-proxied-tool";

const TOOL_ERROR: &str = "the fixture tool refused its input";
const ANSWER: &str = "fixture queued answer";
const SECRET: &str = "fixture-argument-value";
const PROMPT: &str = "a synthetic prompt";
const ENVELOPE: &str = "n-1767225600000-queue";
const RUN: &str = "66666666-7777-4888-8999-aaaaaaaaaaaa";
const OTHER: &str = "77777777-8888-4999-8aaa-bbbbbbbbbbbb";
/// The rule id Python audits a call's block under (rule_evaluator.py:161-165).
const DISPATCH_BLOCK: &str = "hook-dispatch-safety";
/// How long a row waits for something that should already be happening.
const SOON: Duration = Duration::from_secs(5);

/// One call a tool handler received.
#[derive(Clone, Debug)]
struct Seen {
    tool: &'static str,
    context: ToolContext,
    arguments: Value,
}

/// Counts one run that ended without an answer.
struct Running(Arc<AtomicUsize>);

impl Drop for Running {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// The synthetic tools, with the calls they received and the runs that were cancelled.
#[derive(Clone, Default)]
struct QueueTools {
    log: Arc<Mutex<Vec<Seen>>>,
    stopped: Arc<AtomicUsize>,
}

impl ToolFamily for QueueTools {
    fn server(&self) -> ToolServer {
        let tool = |name: &'static str| {
            let log = Arc::clone(&self.log);
            let stopped = Arc::clone(&self.stopped);
            ToolDefinition::from_input_schema(
                name,
                "Synthetic queued tool",
                json!({"type": "object", "properties": {
                    "note": {"type": "string"},
                    "session_id": {"type": "string"},
                    "prompt_text": {"type": "string"},
                    "query": {"type": "string"},
                    "project_path": {"type": "string"},
                }}),
                move |context: ToolContext, arguments: Value| {
                    if let Ok(mut log) = log.lock() {
                        log.push(Seen {
                            tool: name,
                            context,
                            arguments,
                        });
                    }
                    let stopped = Arc::clone(&stopped);
                    async move {
                        match name {
                            REPORTS => Ok(json!({"success": false, "error": TOOL_ERROR})),
                            HANGS => {
                                let _running = Running(stopped);
                                std::future::pending().await
                            }
                            _ => Ok(json!(ANSWER)),
                        }
                    }
                },
            )
        };
        ToolServer::new(
            MCP_SERVER,
            "Synthetic queued tools",
            [QUEUED, LATER, REPORTS, HANGS, PROXIED].map(tool).into(),
        )
    }
}

/// A gateway policy that lets nothing through.
struct ClosedGateway;

impl PreDispatch for ClosedGateway {
    fn deadline(&self) -> Duration {
        SOON
    }

    fn before<'a>(
        &'a self,
        _caller: &'a CallContext,
        _call: &'a CanonicalCall,
    ) -> BoxFut<'a, Result<PolicyOutcome, PolicyError>> {
        Box::pin(async { Ok(PolicyOutcome::Deny(json!({"error": "closed"}))) })
    }
}

/// What the door answered one delivery.
#[derive(Debug)]
struct Answer {
    decision: String,
    reason: String,
    /// The whole answer, for text whose place differs by event.
    text: String,
}

/// The live door over one hub, on a runtime that outlives its deliveries.
struct Door {
    port: Option<AdapterExecutionPort>,
    tools: QueueTools,
    runtime: Runtime,
    _native: Arc<NativeTools>,
}

impl Door {
    fn open(hub: &Hub) -> Result<Self> {
        Self::build(hub, json!({}), true)
    }

    /// A door that keeps `seconds` free at the end of each hook's deadline.
    fn reserving(hub: &Hub, seconds: f64) -> Result<Self> {
        Self::build(hub, json!({"hooks.blocking_call_reserve": seconds}), true)
    }

    /// The door with `config` published. Without `bound`, it has no native tools to call.
    fn build(hub: &Hub, config: Value, bound: bool) -> Result<Self> {
        let Value::Object(config) = config else {
            return Err(anyhow!("config values are an object"));
        };
        let (publisher, config) = config_channel(ConfigEpoch {
            revision: 1,
            active_values: Arc::new(config),
        });
        let tools = QueueTools::default();
        let backend = |tool| match tool {
            PROXIED => Backend::Proxy,
            _ => Backend::Native,
        };
        let native = Arc::new(NativeTools::new(
            ToolRegistry::new(vec![Box::new(tools.clone())])?,
            BackendTable::new(
                [QUEUED, LATER, REPORTS, HANGS, PROXIED]
                    .map(|tool| (ToolKey::new(MCP_SERVER, tool), backend(tool))),
                Some(Arc::new(ClosedGateway)),
            )?,
            Arc::new(NoCallers),
        ));
        let slot = NativeToolsSlot::default();
        if bound {
            slot.fill(&native);
        }
        let pass = rule_pass(
            Arc::clone(&hub.pool),
            uuid(HUB)?,
            PolicySeams {
                inline_tools: slot.clone(),
                ..seams_with_config(hub, config.clone())
            },
        )
        .hook;
        let mut extensions = ContextExtensions::new();
        extensions.insert(pass);
        // The door binds its lanes from serve's handles, which share the fixture's tools.
        let mut handles = lane_handles(&hub.pool, &hub.transcripts, &hub.home, uuid(HUB)?);
        handles.tools = Arc::new(slot.clone());
        extensions.insert(handles);
        extensions.insert(slot);
        extensions.insert(receipt_store(Arc::clone(&hub.pool)));
        extensions.insert(session_codex_observations(None));
        extensions.insert(hub.transcripts.clone());
        extensions.insert(CwdMarkerCheckouts(Checkouts::new(admitted)));
        let context = FamilyContext::new(ContextParts {
            publisher: Arc::<Frames>::default() as Arc<dyn FramePublisher>,
            backend: None,
            lease: None,
            budget: None,
            serve_pool: Some(Arc::clone(&hub.pool)),
            config,
            home: hub.home.clone(),
            degraded: DegradedServices::default(),
            config_publisher: publisher,
            startup: None,
            extensions,
        });
        Ok(Self {
            port: Some(adapter_execution(context)),
            tools,
            runtime: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?,
            _native: native,
        })
    }

    /// The door's answer to `delivery`, or its refusal.
    fn answer(&self, delivery: &Delivery) -> Result<Result<Answer, AdapterExecutionError>> {
        let port = self.port.as_ref().ok_or_else(|| anyhow!("door closed"))?;
        let outcome = self.runtime.block_on(port.0.execute(delivery.admitted()));
        Ok(outcome.map(|outcome| {
            let output = outcome.response.get("hookSpecificOutput");
            let text = |key: &str| {
                output
                    .and_then(|output| output.get(key))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            };
            Answer {
                decision: text("permissionDecision").unwrap_or_else(|| "allow".to_owned()),
                reason: text("permissionDecisionReason").unwrap_or_default(),
                text: Value::Object(outcome.response).to_string(),
            }
        }))
    }

    fn deliver(&self, delivery: &Delivery) -> Result<Answer> {
        self.answer(delivery)?
            .map_err(|error| anyhow!("door refused: {error:?}"))
    }

    /// [`Door::deliver`] for a delivery whose hook must answer before its deadline: a hook that
    /// runs out of time fails this assertion, and any other refusal stays a refusal.
    fn deliver_in_time(&self, delivery: &Delivery) -> Result<Answer> {
        match self.answer(delivery)? {
            Ok(answer) => Ok(answer),
            Err(error @ AdapterExecutionError::EvaluationTimedOut { .. }) => {
                panic!("the hook ran out of time instead of answering: {error:?}")
            }
            Err(error) => Err(anyhow!("door refused: {error:?}")),
        }
    }

    fn calls(&self) -> Result<Vec<Seen>> {
        Ok(self
            .tools
            .log
            .lock()
            .map_err(|_| anyhow!("the call log is poisoned"))?
            .clone())
    }

    /// The tools that ran, in the order their calls started.
    fn ran(&self) -> Result<Vec<&'static str>> {
        Ok(self.calls()?.iter().map(|call| call.tool).collect())
    }

    fn stopped(&self) -> usize {
        self.tools.stopped.load(Ordering::SeqCst)
    }

    /// Lets background work go on until `done`, or until it should long have been.
    fn settle(&self, done: impl Fn() -> bool) {
        let until = Instant::now() + SOON;
        self.runtime.block_on(async {
            while !done() && Instant::now() < until {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
    }
}

fn claude_hub() -> Result<Hub> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    Ok(hub)
}

/// One `mcp_call` effect on the fixture server, with `fields` added.
fn call(tool: &str, fields: Value) -> Value {
    let mut effect = json!({
        "type": "mcp_call",
        "server": MCP_SERVER,
        "tool": tool,
        "arguments": {},
    });
    if let (Some(effect), Value::Object(fields)) = (effect.as_object_mut(), fields) {
        effect.extend(fields);
    }
    effect
}

/// A call the hook must not pass without.
fn required(tool: &str) -> Value {
    call(tool, json!({"block_on_failure": true}))
}

fn queue(hub: &Hub, event: &str, effects: Value) -> Result<()> {
    seed_rule(
        hub,
        "fixture-queued-calls",
        10,
        json!({"event": event, "effects": effects}),
    )
}

/// A rule that blocks the tool after the queueing rule has run.
fn also_block(hub: &Hub) -> Result<()> {
    seed_rule(
        hub,
        BLOCK_RULE,
        20,
        json!({"event": "before_tool", "effects": [
            {"type": "block", "tools": ["Read"], "reason": BLOCK_REASON},
        ]}),
    )
}

fn before_tool(hub: &Hub) -> Delivery {
    Delivery::claude("pre-tool-use", EpochScope::Local, tool("Read", hub)).header(SESSION)
}

/// A prompt whose payload also claims a project path, which no call may take.
fn prompt(hub: &Hub) -> Delivery {
    Delivery::claude(
        "user-prompt-submit",
        EpochScope::Local,
        json!({
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "project_path": "/fixture/claimed-by-the-payload",
            "machine_id": HUB,
            "hook_event_name": "UserPromptSubmit",
            "prompt": PROMPT,
        }),
    )
    .header(SESSION)
}

/// A hook that names no session.
fn unnamed(hub: &Hub) -> Delivery {
    let mut input = tool("Read", hub);
    if let Some(body) = input.as_object_mut() {
        body.remove("session_id");
    }
    Delivery::claude("pre-tool-use", EpochScope::Local, input)
}

fn within(seconds: u64) -> Instant {
    Instant::now() + Duration::from_secs(seconds)
}

/// The text a failed required call blocks with, up to the error.
fn failed(tool: &str) -> String {
    format!("Auto-heal prerequisite failed: {MCP_SERVER}/{tool}: ")
}

fn assert_failed(answer: &Answer, tool: &str) {
    assert_eq!(answer.decision, "deny", "the failure blocks: {answer:?}");
    assert!(answer.reason.contains(&failed(tool)), "{}", answer.reason);
}

#[test]
fn a_queued_call_runs_once_as_the_bound_session() -> Result<()> {
    let hub = claude_hub()?;
    let arguments = json!({"note": "from the rule", "undeclared": "dropped"});
    queue(
        &hub,
        "before_tool",
        json!([call(QUEUED, json!({"arguments": arguments}))]),
    )?;
    let door = Door::open(&hub)?;

    let answer = door.deliver(&before_tool(&hub))?;

    assert_eq!(answer.decision, "allow", "{}", answer.reason);
    let calls = door.calls()?;
    let [call] = calls.as_slice() else {
        return Err(anyhow!("one queued call, got {calls:?}"));
    };
    assert_eq!(call.tool, QUEUED);
    assert_eq!(
        call.context.caller,
        Some(ToolCaller::Session {
            session_id: SESSION.to_owned(),
            user_id: Some(OWNER.to_owned()),
            project_id: PROJECT.to_owned(),
        })
    );
    assert_eq!(call.arguments["note"], "from the rule");
    assert_eq!(call.arguments["session_id"], SESSION);
    assert_eq!(call.arguments.get("undeclared"), None);
    Ok(())
}

/// mcp.py:335-359. The path is the resolved checkout's, not the payload's.
#[test]
fn a_queued_call_takes_the_arguments_its_rule_left_out() -> Result<()> {
    let hub = claude_hub()?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path)
         VALUES ($1::text::uuid, $2::text::uuid, $3)",
        &[&HUB, &PROJECT, &hub.project_dir],
    )?;
    queue(
        &hub,
        "turn_start",
        json!([
            call(QUEUED, json!({})),
            call(LATER, json!({"arguments": {"query": "the rule's own"}})),
        ]),
    )?;
    let door = Door::open(&hub)?;

    door.deliver(&prompt(&hub).envelope(ENVELOPE))?;

    let filled = |query: &str| {
        json!({
            "session_id": SESSION,
            "prompt_text": PROMPT,
            "query": query,
            "project_path": hub.project_dir,
        })
    };
    let arguments: Vec<_> = door
        .calls()?
        .into_iter()
        .map(|call| call.arguments)
        .collect();
    assert_eq!(arguments, [filled(PROMPT), filled("the rule's own")]);
    Ok(())
}

/// The tool's own error text reaches the reason, as in Python (rule_evaluator.py:83-95).
#[test]
fn a_required_call_that_fails_blocks_with_the_tools_error() -> Result<()> {
    let hub = claude_hub()?;
    queue(&hub, "before_tool", json!([required(REPORTS)]))?;
    let door = Door::open(&hub)?;

    let answer = door.deliver(&before_tool(&hub))?;

    assert_failed(&answer, REPORTS);
    assert!(answer.reason.contains(TOOL_ERROR), "{}", answer.reason);
    assert_eq!(door.ran()?, [REPORTS]);
    Ok(())
}

#[test]
fn a_required_call_python_still_serves_blocks() -> Result<()> {
    let hub = claude_hub()?;
    queue(&hub, "before_tool", json!([required(PROXIED)]))?;
    let door = Door::open(&hub)?;

    let answer = door.deliver(&before_tool(&hub))?;

    assert_failed(&answer, PROXIED);
    assert_eq!(door.ran()?, Vec::<&str>::new());
    Ok(())
}

/// Named difference: without its proxy, Python ignores the call (mcp.py:290-292). Here an
/// unbound seam is a wiring fault, so the required call counts as failed.
#[test]
fn a_required_call_on_an_unbound_door_blocks() -> Result<()> {
    let hub = claude_hub()?;
    queue(&hub, "before_tool", json!([required(QUEUED)]))?;
    let door = Door::build(&hub, json!({}), false)?;

    assert_failed(&door.deliver(&before_tool(&hub))?, QUEUED);
    Ok(())
}

/// mcp.py:447-459. The abandoned run is cancelled, as `run_coro_blocking` cancels its future.
#[test]
fn a_required_call_past_its_own_timeout_blocks_and_stops_running() -> Result<()> {
    let hub = claude_hub()?;
    queue(
        &hub,
        "before_tool",
        json!([call(
            HANGS,
            json!({"block_on_failure": true, "timeout_seconds": 0.3}),
        )]),
    )?;
    let door = Door::open(&hub)?;

    let answer = door.deliver(&before_tool(&hub))?;

    assert_failed(&answer, HANGS);
    assert_eq!(door.ran()?, [HANGS]);
    door.settle(|| door.stopped() == 1);
    assert_eq!(door.stopped(), 1, "the abandoned run goes on");
    Ok(())
}

/// The call ends when the reserve begins, so the hook still answers: a block, not a retry.
#[test]
fn a_required_call_that_uses_up_the_hook_blocks_instead_of_timing_it_out() -> Result<()> {
    let hub = claude_hub()?;
    queue(&hub, "before_tool", json!([required(HANGS)]))?;
    let door = Door::reserving(&hub, 3.0)?;
    let deadline = within(6);

    let answer = door.deliver_in_time(&before_tool(&hub).deadline(deadline))?;

    assert!(Instant::now() < deadline, "the answer came too late");
    assert_failed(&answer, HANGS);
    assert_eq!(door.ran()?, [HANGS]);
    Ok(())
}

/// The inline port spends the same span, so its required call ends the same way.
#[test]
fn an_inline_required_call_that_uses_up_the_hook_blocks_too() -> Result<()> {
    let hub = claude_hub()?;
    queue(
        &hub,
        "before_tool",
        json!([call(
            HANGS,
            json!({"block_on_failure": true, "inject_result": true}),
        )]),
    )?;
    let door = Door::reserving(&hub, 3.0)?;
    let deadline = within(6);

    let answer = door.deliver_in_time(&before_tool(&hub).deadline(deadline))?;

    assert!(Instant::now() < deadline, "the answer came too late");
    assert_failed(&answer, HANGS);
    assert_eq!(door.ran()?, [HANGS]);
    Ok(())
}

#[test]
fn a_required_call_inside_the_reserve_blocks_without_starting() -> Result<()> {
    let hub = claude_hub()?;
    queue(&hub, "before_tool", json!([required(QUEUED)]))?;
    let door = Door::reserving(&hub, 25.0)?;

    let answer = door.deliver_in_time(&before_tool(&hub).deadline(within(20)))?;

    assert_failed(&answer, QUEUED);
    assert_eq!(door.ran()?, Vec::<&str>::new());
    Ok(())
}

/// The calls of one hook share its span: the first leaves the second nothing.
#[test]
fn an_earlier_call_spends_the_span_of_the_later_ones() -> Result<()> {
    let hub = claude_hub()?;
    queue(
        &hub,
        "before_tool",
        json!([call(HANGS, json!({})), required(QUEUED)]),
    )?;
    let door = Door::reserving(&hub, 3.0)?;

    let answer = door.deliver_in_time(&before_tool(&hub).deadline(within(6)))?;

    assert_failed(&answer, QUEUED);
    assert_eq!(door.ran()?, [HANGS]);
    Ok(())
}

/// With nothing reserved, the first call runs to the hook's deadline. Whatever the door then
/// answers, an answer or a timeout refusal, it starts nothing more: the row checks only which
/// calls started.
#[test]
fn no_call_starts_after_the_hooks_deadline() -> Result<()> {
    let hub = claude_hub()?;
    queue(
        &hub,
        "before_tool",
        json!([
            call(HANGS, json!({})),
            call(QUEUED, json!({"background": true})),
            call(LATER, json!({})),
        ]),
    )?;
    let door = Door::reserving(&hub, 0.0)?;

    let _late = door.answer(&before_tool(&hub).deadline(within(3)))?;

    door.runtime
        .block_on(async { tokio::time::sleep(Duration::from_millis(300)).await });
    assert_eq!(door.ran()?, [HANGS]);
    Ok(())
}

/// mcp.py:472-473.
#[test]
fn a_failed_required_call_stops_the_queue() -> Result<()> {
    let hub = claude_hub()?;
    queue(
        &hub,
        "before_tool",
        json!([
            required(REPORTS),
            call(QUEUED, json!({"background": true})),
            call(LATER, json!({})),
        ]),
    )?;
    let door = Door::open(&hub)?;

    assert_failed(&door.deliver(&before_tool(&hub))?, REPORTS);

    door.runtime
        .block_on(async { tokio::time::sleep(Duration::from_millis(300)).await });
    assert_eq!(door.ran()?, [REPORTS]);
    Ok(())
}

/// `block_on_success` does not stop the queue, and the first block in queue order wins
/// (mcp.py:474; rule_evaluator.py:58-112).
#[test]
fn a_call_that_blocks_on_success_lets_the_rest_run() -> Result<()> {
    let hub = claude_hub()?;
    queue(
        &hub,
        "before_tool",
        json!([
            call(QUEUED, json!({"block_on_success": true})),
            call(LATER, json!({})),
            required(REPORTS),
        ]),
    )?;
    let door = Door::open(&hub)?;

    let answer = door.deliver(&before_tool(&hub))?;

    assert_eq!(answer.decision, "deny");
    assert!(
        answer
            .reason
            .contains(&format!("Intercepted by {MCP_SERVER}/{QUEUED}")),
        "{}",
        answer.reason
    );
    assert_eq!(door.ran()?, [QUEUED, LATER, REPORTS]);
    Ok(())
}

/// rule_evaluator.py:143-172: the queue runs when the rules have already blocked, and a call
/// that succeeds never lifts their block.
#[test]
fn a_successful_call_leaves_the_rules_block_standing() -> Result<()> {
    let hub = claude_hub()?;
    queue(
        &hub,
        "before_tool",
        json!([required(QUEUED), call(LATER, json!({}))]),
    )?;
    also_block(&hub)?;
    let door = Door::open(&hub)?;

    let answer = door.deliver(&before_tool(&hub))?;

    assert_eq!(answer.decision, "deny");
    assert!(answer.reason.contains(BLOCK_REASON), "{}", answer.reason);
    assert_eq!(door.ran()?, [QUEUED, LATER]);
    Ok(())
}

/// rule_evaluator.py:155-167: a call's block replaces the rules' answer with its context and
/// rewritten input, and is audited under its own id.
#[test]
fn a_calls_block_replaces_the_rules_answer() -> Result<()> {
    let hub = claude_hub()?;
    queue(
        &hub,
        "before_tool",
        json!([
            {"type": "inject_context", "template": "fixture rule context"},
            {"type": "rewrite_input", "input_updates": {"file_path": "REWRITTEN.md"}},
            required(REPORTS),
        ]),
    )?;
    also_block(&hub)?;
    let door = Door::open(&hub)?;

    let answer = door.deliver(&before_tool(&hub))?;

    assert_failed(&answer, REPORTS);
    for dropped in [BLOCK_REASON, "fixture rule context", "REWRITTEN.md"] {
        assert!(!answer.text.contains(dropped), "{}", answer.text);
    }
    let audited = block_rows(&hub)?;
    assert!(
        audited.contains(&(DISPATCH_BLOCK.to_owned(), "block".to_owned())),
        "{audited:?}"
    );
    Ok(())
}

/// mcp.py:321-326: skipped even when required. The call after it still runs.
#[test]
fn a_call_that_names_no_tool_is_skipped() -> Result<()> {
    let hub = claude_hub()?;
    queue(
        &hub,
        "before_tool",
        json!([required(""), call(LATER, json!({}))]),
    )?;
    let door = Door::open(&hub)?;

    let answer = door.deliver(&before_tool(&hub))?;

    assert_eq!(answer.decision, "allow", "{}", answer.reason);
    assert_eq!(door.ran()?, [LATER]);
    Ok(())
}

/// mcp.py:335-349 (PASS at RED, where nothing is dispatched: a guard for GREEN).
#[test]
fn a_hook_with_no_session_skips_its_queue() -> Result<()> {
    let hub = claude_hub()?;
    queue(&hub, "before_tool", json!([required(QUEUED)]))?;
    let door = Door::open(&hub)?;

    let answer = door.deliver(&unnamed(&hub))?;

    assert_eq!(answer.decision, "allow", "{}", answer.reason);
    assert_eq!(door.ran()?, Vec::<&str>::new());
    Ok(())
}

/// A session that is named but not verified gives the call no caller, so it fails. Only a hook
/// with no session at all skips it.
#[test]
fn a_session_the_hook_did_not_prove_fails_a_required_call() -> Result<()> {
    let hub = claude_hub()?;
    queue(
        &hub,
        "before_tool",
        json!([call(
            QUEUED,
            json!({"arguments": {"session_id": SESSION}, "block_on_failure": true}),
        )]),
    )?;
    let door = Door::open(&hub)?;
    assert_failed(&door.deliver(&unnamed(&hub))?, QUEUED);
    assert_eq!(door.ran()?, Vec::<&str>::new(), "a rule's argument");

    // The run was minted for `SESSION` and is now bound to `OTHER`, which the hook speaks for.
    let hub = claude_hub()?;
    hub.session(OTHER, "claude-external-2", HUB, "claude", PROJECT)?;
    connect_readwrite_without_grant(hub.database.url())?.batch_execute(&format!(
        "INSERT INTO agent_runs
             (id, machine_id, parent_session_id, child_session_id, provider, prompt, status)
         VALUES ('{RUN}', '{HUB}', '{SESSION}', '{OTHER}', 'claude', 'Fixture run', 'running');
         UPDATE sessions SET agent_run_id = '{RUN}' WHERE id = '{OTHER}';"
    ))?;
    queue(&hub, "before_tool", json!([required(QUEUED)]))?;
    let door = Door::open(&hub)?;
    let mut rebound = unnamed(&hub).header(SESSION).agent_run();
    rebound.agent = Some(AgentClaims {
        kind: "session".to_owned(),
        session_id: SESSION.to_owned(),
        project_id: PROJECT.to_owned(),
        machine_id: HUB.to_owned(),
        agent_run_id: Some(RUN.to_owned()),
        managed_execution_id: None,
        iat: 0,
        exp: i64::MAX,
    });
    assert_failed(&door.deliver(&rebound)?, QUEUED);
    assert_eq!(door.ran()?, Vec::<&str>::new(), "another session");
    Ok(())
}

/// mcp.py:478-522. The answer does not wait, the session's next hook is admitted while the call
/// runs, and closing the door ends it.
#[test]
fn a_background_call_outlives_its_hook_but_not_the_door() -> Result<()> {
    let hub = claude_hub()?;
    queue(
        &hub,
        "before_tool",
        json!([
            call(HANGS, json!({"background": true, "timeout_seconds": 0.1})),
            call(QUEUED, json!({})),
        ]),
    )?;
    let mut door = Door::open(&hub)?;

    for hook in 1..=2 {
        let answer = door.deliver(&before_tool(&hub))?;
        assert_eq!(answer.decision, "allow", "hook {hook}: {}", answer.reason);
        let started = || {
            door.ran()
                .map(|ran| ran.iter().filter(|tool| **tool == HANGS).count())
                .unwrap_or_default()
        };
        door.settle(|| started() == hook);
        assert_eq!(started(), hook, "the background calls that started");
    }
    door.runtime
        .block_on(async { tokio::time::sleep(Duration::from_millis(300)).await });
    assert_eq!(door.stopped(), 0, "a background call has no time limit");

    door.port = None;
    door.settle(|| door.stopped() == 2);
    assert_eq!(door.stopped(), 2, "the calls the closed door still runs");
    Ok(())
}

/// mcp.py:311, :444: a result the hook needs makes the call a foreground one.
#[test]
fn a_background_call_the_hook_needs_runs_in_the_foreground() -> Result<()> {
    let hub = claude_hub()?;
    queue(
        &hub,
        "before_tool",
        json!([call(
            REPORTS,
            json!({"background": true, "block_on_failure": true}),
        )]),
    )?;
    let door = Door::open(&hub)?;

    assert_failed(&door.deliver(&before_tool(&hub))?, REPORTS);
    assert_eq!(door.ran()?, [REPORTS]);
    Ok(())
}

/// A background call that injects and that the inline cache does not serve is queued, and its
/// answer still reaches this hook.
#[test]
fn a_queued_result_reaches_the_answer() -> Result<()> {
    let hub = claude_hub()?;
    queue(
        &hub,
        "turn_start",
        json!([call(
            QUEUED,
            json!({"background": true, "inject_result": true}),
        )]),
    )?;
    let door = Door::open(&hub)?;

    let answer = door.deliver(&prompt(&hub).envelope(ENVELOPE))?;

    assert!(answer.text.contains(ANSWER), "{}", answer.text);
    assert_eq!(door.ran()?, [QUEUED]);
    Ok(())
}

/// The log names the server and the tool. What was sent and what the tool said stay out.
#[test]
fn a_failed_background_call_logs_no_argument_and_no_tool_text() -> Result<()> {
    let hub = claude_hub()?;
    queue(
        &hub,
        "before_tool",
        json!([call(
            REPORTS,
            json!({"background": true, "arguments": {"note": SECRET}}),
        )]),
    )?;
    let door = Door::open(&hub)?;
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();

    let reported = || logs.lines().iter().any(|line| line.contains(REPORTS));
    tracing::subscriber::with_default(subscriber, || -> Result<()> {
        door.deliver(&before_tool(&hub))?;
        door.settle(reported);
        Ok(())
    })?;

    assert!(reported(), "{:?}", logs.lines());
    for line in logs.lines() {
        assert!(!line.contains(SECRET), "{line}");
        assert!(!line.contains(TOOL_ERROR), "{line}");
    }
    Ok(())
}

/// mcp.py:99-133: the proxy has no such tool of its own, so a required call to it fails.
#[test]
fn a_required_call_to_an_unknown_proxy_tool_blocks() -> Result<()> {
    let hub = claude_hub()?;
    let mut unknown = required("fixture-unknown");
    unknown["server"] = json!("_proxy");
    queue(&hub, "before_tool", json!([unknown]))?;

    let answer = Door::open(&hub)?.deliver(&before_tool(&hub))?;

    assert_eq!(answer.decision, "deny", "{answer:?}");
    assert!(
        answer
            .reason
            .contains("Auto-heal prerequisite failed: _proxy/fixture-unknown: "),
        "{}",
        answer.reason
    );
    Ok(())
}

/// Named temporary difference: the proxy's tool list and schema reads do not serve a hook yet,
/// so a required call to either fails with fixed text (Python serves both, mcp.py:120-129).
#[test]
fn a_required_call_to_a_proxy_read_the_hook_lacks_blocks_with_fixed_text() -> Result<()> {
    for tool in ["list_tools", "get_tool_schema"] {
        let hub = claude_hub()?;
        let mut read = required(tool);
        read["server"] = json!("_proxy");
        queue(&hub, "before_tool", json!([read]))?;

        let answer = Door::open(&hub)?.deliver(&before_tool(&hub))?;

        assert_eq!(answer.decision, "deny", "{tool}: {answer:?}");
        let expected = format!(
            "Auto-heal prerequisite failed: _proxy/{tool}: \
             the proxy does not serve this call to a hook yet"
        );
        assert!(answer.reason.contains(&expected), "{}", answer.reason);
    }
    Ok(())
}

/// A session id the rule passes is only an argument: the call runs as the proven session.
#[test]
fn a_rules_other_session_stays_an_argument() -> Result<()> {
    let hub = claude_hub()?;
    queue(
        &hub,
        "before_tool",
        json!([call(QUEUED, json!({"arguments": {"session_id": OTHER}}))]),
    )?;
    let door = Door::open(&hub)?;

    let answer = door.deliver(&before_tool(&hub))?;

    assert_eq!(answer.decision, "allow", "{}", answer.reason);
    let calls = door.calls()?;
    let [call] = calls.as_slice() else {
        return Err(anyhow!("one queued call, got {calls:?}"));
    };
    assert_eq!(
        call.context.caller,
        Some(ToolCaller::Session {
            session_id: SESSION.to_owned(),
            user_id: Some(OWNER.to_owned()),
            project_id: PROJECT.to_owned(),
        })
    );
    assert_eq!(call.arguments["session_id"], OTHER);
    Ok(())
}

/// The private key a pass leaves the resolved path under.
const PRIVATE_KEY: &str = "_resolved_project_path";
/// Context a rule adds only when it sees the private key.
const SAW_KEY: &str = "fixture rule saw the private key";

/// A rule on `event` that tells, in its context, whether its pass sees the private key.
fn watch_key(hub: &Hub, event: &str) -> Result<()> {
    seed_rule(
        hub,
        &format!("fixture-watches-{event}"),
        30,
        json!({"event": event, "when": format!("event.metadata.get('{PRIVATE_KEY}')"),
               "effects": [{"type": "inject_context", "template": SAW_KEY}]}),
    )
}

/// Every receipt's staged effects, as text.
fn receipts_text(hub: &Hub) -> Result<String> {
    connect_readwrite_without_grant(hub.database.url())?
        .query(
            "SELECT staged_payload::text FROM hook_receipt_effects ORDER BY receipt_id",
            &[],
        )?
        .iter()
        .map(|row| Ok(row.try_get::<_, String>(0)?))
        .collect()
}

/// K1 at the door: the adapter builds the event's metadata from fixed keys only, so a payload's
/// own key, top-level or under "metadata", never reaches a call, a rule, the receipt or the log.
#[test]
fn the_adapter_drops_a_forged_resolved_path_before_any_pass() -> Result<()> {
    const FORGED: &str = "/fixture/forged-resolved-path";
    let hub = claude_hub()?;
    queue(&hub, "turn_start", json!([call(QUEUED, json!({}))]))?;
    watch_key(&hub, "turn_start")?;
    let door = Door::open(&hub)?;
    let forged = Delivery::claude(
        "user-prompt-submit",
        EpochScope::Local,
        json!({
            "session_id": EXTERNAL,
            "cwd": hub.project_dir,
            "machine_id": HUB,
            "hook_event_name": "UserPromptSubmit",
            "prompt": PROMPT,
            PRIVATE_KEY: FORGED,
            "metadata": {PRIVATE_KEY: FORGED},
        }),
    )
    .header(SESSION)
    .envelope(ENVELOPE);

    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();

    let answer = tracing::subscriber::with_default(subscriber, || door.deliver(&forged))?;

    for text in [answer.text, receipts_text(&hub)?, logs.lines().join("\n")] {
        assert!(!text.contains(SAW_KEY), "{text}");
        assert!(!text.contains(FORGED), "{text}");
    }
    let calls = door.calls()?;
    let [call] = calls.as_slice() else {
        return Err(anyhow!("one queued call, got {calls:?}"));
    };
    assert_ne!(call.arguments.get("project_path"), Some(&json!(FORGED)));
    Ok(())
}

/// The path the start pass resolved fills its own calls, and the queue takes it away before the
/// next pass, the receipt, the log or the answer sees it.
#[test]
fn the_resolved_path_is_gone_before_the_next_pass() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "agy", PROJECT)?;
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "INSERT INTO project_checkouts (machine_id, project_id, root_path)
         VALUES ($1::text::uuid, $2::text::uuid, $3)",
        &[&HUB, &PROJECT, &hub.project_dir],
    )?;
    queue(&hub, "session_start", json!([call(QUEUED, json!({}))]))?;
    watch_key(&hub, "turn_start")?;
    let door = Door::open(&hub)?;
    let delivery = Delivery::claude(
        "PreInvocation",
        EpochScope::Local,
        json!({
            "conversationId": EXTERNAL,
            "workspacePaths": [hub.project_dir],
            "machine_id": HUB,
        }),
    )
    .source("agy")
    .header(SESSION)
    .envelope(ENVELOPE);
    let logs = Logs::default();
    let writer = logs.clone();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();

    let answer = tracing::subscriber::with_default(subscriber, || door.deliver(&delivery))?;

    let calls = door.calls()?;
    let [call] = calls.as_slice() else {
        return Err(anyhow!("one queued call, got {calls:?}"));
    };
    assert_eq!(call.arguments["project_path"], json!(hub.project_dir));
    for text in [answer.text, receipts_text(&hub)?, logs.lines().join("\n")] {
        assert!(!text.contains(SAW_KEY), "{text}");
        assert!(!text.contains(PRIVATE_KEY), "{text}");
    }
    Ok(())
}

/// The session variables the delivery's receipt holds back until the CLI has its answer.
fn staged_variables(hub: &Hub) -> Result<Vec<Value>> {
    connect_readwrite_without_grant(hub.database.url())?
        .query(
            "SELECT coalesce(staged_payload->'session_variables', '{}'::jsonb)::text
               FROM hook_receipt_effects ORDER BY receipt_id",
            &[],
        )?
        .iter()
        .map(|row| Ok(serde_json::from_str(row.try_get(0)?)?))
        .collect()
}

/// The lifecycle puts the first turn's server list in front of the rules' own calls.
#[test]
fn the_first_turn_lists_the_servers_once() -> Result<()> {
    let hub = claude_hub()?;
    queue(
        &hub,
        "turn_start",
        json!([call(
            QUEUED,
            json!({"background": true, "inject_result": true}),
        )]),
    )?;
    let door = Door::open(&hub)?;

    let answer = door.deliver(&prompt(&hub).envelope(ENVELOPE))?;

    assert_eq!(
        answer.text.matches("**Available MCP Servers:**").count(),
        1,
        "{}",
        answer.text
    );
    assert!(
        answer.text.find("**Available MCP Servers:**") < answer.text.find(ANSWER),
        "{}",
        answer.text
    );
    let staged = staged_variables(&hub)?;
    let [staged] = staged.as_slice() else {
        return Err(anyhow!("one receipt, got {staged:?}"));
    };
    assert_eq!(staged.get("servers_listed"), Some(&json!(true)));
    Ok(())
}

/// PASS at RED, where nothing is listed: a guard for GREEN. Without a list, the next turn has to
/// ask again.
#[test]
fn a_turn_that_lists_no_servers_does_not_claim_it_did() -> Result<()> {
    let hub = claude_hub()?;
    let door = Door::build(&hub, json!({}), false)?;

    let answer = door.deliver(&prompt(&hub).envelope(ENVELOPE))?;

    ensure!(
        !answer.text.contains("**Available MCP Servers:**"),
        "{}",
        answer.text
    );
    for staged in staged_variables(&hub)? {
        assert_eq!(staged.get("servers_listed"), None, "{staged}");
    }
    Ok(())
}

/// A call the rules already ran inline is not in the queue again.
#[test]
fn an_inline_call_is_not_dispatched_a_second_time() -> Result<()> {
    let hub = claude_hub()?;
    queue(
        &hub,
        "before_tool",
        json!([
            call(QUEUED, json!({"inject_result": true})),
            call(LATER, json!({})),
        ]),
    )?;
    let door = Door::open(&hub)?;

    door.deliver(&before_tool(&hub))?;

    assert_eq!(door.ran()?, [QUEUED, LATER]);
    Ok(())
}

/// session_materialize.py:132: a start pass dispatches its own queue, before the pass that
/// follows it.
#[test]
fn each_pass_of_one_delivery_runs_its_own_queue() -> Result<()> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "agy", PROJECT)?;
    queue(&hub, "session_start", json!([call(QUEUED, json!({}))]))?;
    seed_rule(
        &hub,
        "fixture-queued-turn-calls",
        10,
        json!({"event": "turn_start", "effects": [call(LATER, json!({}))]}),
    )?;
    let door = Door::open(&hub)?;
    let delivery = Delivery::claude(
        "PreInvocation",
        EpochScope::Local,
        json!({
            "conversationId": EXTERNAL,
            "workspacePaths": [hub.project_dir],
            "machine_id": HUB,
        }),
    )
    .source("agy")
    .header(SESSION)
    .envelope(ENVELOPE);

    door.deliver(&delivery)?;

    assert_eq!(door.ran()?, [QUEUED, LATER]);
    Ok(())
}
