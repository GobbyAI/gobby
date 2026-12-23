//! A gateway call whose after phase recorded the step completion marks the CLI's own AfterTool
//! for the same call a duplicate, so the native step completion does not run a second time.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow};
use axum::http::{HeaderMap, HeaderValue, Request};
use gobby_core::admission::{Admission, AgentClaims, Caller};
use gobby_core::hook_ledger::EpochScope;
use gobby_core::mcp::ToolRegistry;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_daemon::front_door::hook_runtime::policy::{adapter_execution, rule_pass};
use gobby_daemon::front_door::internal_call::VerifiedCredential;
use gobby_daemon::lifecycle::worker_exchange::{ExchangeClient, ExchangeDriver, Retire};
use gobby_daemon::lifecycle::worker_handshake::{ChannelError, WorkerChannel, WorkerSession};
use gobby_daemon::mcp::cancel::{CallEntry, EntryCall, Registry};
use gobby_daemon::mcp::completion::Completion;
use gobby_daemon::mcp::dispatch::{CanonicalCall, PostDispatch, PreDispatch};
use gobby_daemon::mcp::intercept::NativeTools;
use gobby_daemon::mcp::preflight::{Preflight, WorkerHandle};
use gobby_daemon::mcp::routing::{Backend, BackendTable, ToolKey};
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};

use super::{
    Frames, GATEWAY_TOOL, MCP_SERVER, RewriteProbe, RewriteTool, context, run, seams, seed_rule,
    session_variables, tool,
};
use crate::hook_execution::{Delivery, EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};

/// The variable the synthetic after-tool rule sets when the event is marked a duplicate.
const DUPLICATE: &str = "fixture_direct_duplicate";
/// A session other than the hub row's, named by a foreign bearer's claims.
const FOREIGN_SESSION: &str = "22222222-3333-4444-8555-6666666666f0";

/// The worker's replies, in order, and the phase of each op request it was sent.
#[derive(Default)]
struct Script {
    replies: Mutex<VecDeque<Value>>,
    phases: Mutex<Vec<String>>,
}

struct Scripted(Arc<Script>);

impl WorkerChannel for Scripted {
    fn exchange(
        &mut self,
        request: &[u8],
        _reply_limit: usize,
    ) -> impl Future<Output = Result<Vec<u8>, ChannelError>> + Send {
        let frame: Value = serde_json::from_slice(request).unwrap_or(Value::Null);
        let script = Arc::clone(&self.0);
        async move {
            let phase = frame["body"]["params"]["request"]["phase"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            script.phases.lock().expect("the phase log").push(phase);
            let reply = script
                .replies
                .lock()
                .expect("the script")
                .pop_front()
                .ok_or(ChannelError)?;
            Ok(json!({
                "protocol_version": 1,
                "generation": frame["generation"],
                "operation_id": frame["operation_id"],
                "result": reply,
            })
            .to_string()
            .into_bytes())
        }
    }
}

/// One worker generation, published on the watch the preflight and completion read.
struct Worker {
    script: Arc<Script>,
    _driver: ExchangeDriver,
    current: watch::Sender<Option<ExchangeClient<Scripted>>>,
    _retire: mpsc::UnboundedReceiver<Retire>,
}

impl Worker {
    fn new(replies: Vec<Value>) -> Self {
        let script = Arc::new(Script::default());
        script.replies.lock().expect("the script").extend(replies);
        let (retire, retired) = mpsc::unbounded_channel();
        let session = WorkerSession::new(7).expect("a nonzero generation");
        let (driver, client) =
            ExchangeDriver::spawn(Scripted(Arc::clone(&script)), session, retire);
        Self {
            script,
            _driver: driver,
            current: watch::channel(Some(client)).0,
            _retire: retired,
        }
    }

    fn handle(&self) -> WorkerHandle<Scripted> {
        WorkerHandle::new(self.current.subscribe())
    }

    fn phases(&self) -> Vec<String> {
        self.script.phases.lock().expect("the phase log").clone()
    }
}

/// The policy the gateway call is bound to.
enum Gateway {
    /// The hook door's rule pass, as serve binds it when hooks resolve Native.
    HookDoor,
    /// The worker preflight, as serve binds it when hooks resolve Proxy.
    Preflight,
}

/// One gateway call, if any, followed by the CLI's own PreToolUse and PostToolUse for it.
struct Case {
    gateway: Option<Gateway>,
    /// The session the caller's verified bearer names.
    bearer_session: &'static str,
    /// Whether a gateway-only before-tool rule rewrites the call's arguments.
    rewrite: bool,
    replies: Vec<Value>,
}

/// The duplicate variable after each of two identical CLI PostToolUse deliveries for the call,
/// and the worker's op phases.
struct Seen {
    duplicates: Vec<Option<Value>>,
    phases: Vec<String>,
}

fn after_reply(direct_completion: Option<bool>) -> Value {
    let mut reply = json!({"after_ran": true, "tracked": false});
    if let Some(direct_completion) = direct_completion {
        reply["direct_completion"] = json!(direct_completion);
    }
    reply
}

fn preflight_allow() -> Value {
    json!({
        "decision": "allow",
        "server_name": MCP_SERVER,
        "tool_name": GATEWAY_TOOL,
        "arguments": {"label": "after"},
        "effective_session_id": SESSION,
        "project_id": PROJECT,
        "dispatch_project_id": PROJECT,
        "outcome_class": "allowed",
    })
}

fn seed_empty_session_variables(hub: &Hub) -> Result<()> {
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "INSERT INTO session_variables (session_id, variables) VALUES ($1::text::uuid, '{}'::jsonb)",
        &[&SESSION],
    )?;
    Ok(())
}

/// The admitted request of a verified session bearer whose claims name `session`, the
/// fixture project and the hub machine.
fn bearer(session: &str) -> axum::http::request::Parts {
    let (mut inbound, ()) = Request::new(()).into_parts();
    inbound
        .extensions
        .insert(Admission::Admitted(Caller::Agent(AgentClaims {
            kind: "session".into(),
            session_id: session.into(),
            project_id: PROJECT.into(),
            machine_id: HUB.into(),
            agent_run_id: None,
            managed_execution_id: None,
            iat: 1_700_000_000,
            exp: 4_100_000_000,
        })));
    inbound.extensions.insert(VerifiedCredential::Bearer {
        authorization: HeaderValue::from_static("Bearer fixture-session-token"),
        bound: HeaderMap::new(),
    });
    inbound
}

fn cli_tool(hub: &Hub, hook_event: &str, arguments: &Value) -> Value {
    let mut payload = tool("mcp__gobby__call_tool", hub);
    payload["hook_event_name"] = json!(hook_event);
    payload["tool_use_id"] = json!("fixture-direct-tool-use");
    payload["tool_input"] = json!({
        "server_name": MCP_SERVER, "tool_name": GATEWAY_TOOL, "arguments": arguments,
    });
    payload
}

fn observe(case: Case) -> Result<Seen> {
    let hub = Hub::new(Some(HUB))?;
    hub.session(SESSION, EXTERNAL, HUB, "claude", PROJECT)?;
    seed_empty_session_variables(&hub)?;
    seed_rule(
        &hub,
        "fixture-direct-completion-duplicate",
        10,
        json!({"event": "after_tool",
            "when": "event.metadata.get('_mcp_proxy_duplicate_after_tool') == True",
            "effects": [{"type": "set_variable", "variable": DUPLICATE, "value": true}],
        }),
    )?;
    if case.rewrite {
        seed_rule(
            &hub,
            "fixture-direct-completion-rewrite",
            20,
            json!({"event": "before_tool",
                "when": "event.metadata.get('_mcp_proxy_direct_before_tool') == True",
                "effects": [{
                    "type": "rewrite_input",
                    "input_updates": {"arguments": {"label": "after"}},
                }],
            }),
        )?;
    }
    let arguments = json!({"label": if case.rewrite { "before" } else { "after" }});
    let frames = Arc::new(Frames::default());
    let hook_worker = Arc::new(Mutex::new(Vec::new()));
    let passes = rule_pass(Arc::clone(&hub.pool), uuid(HUB)?, seams(&hub));
    let port = adapter_execution(context(&hub, &frames, &hook_worker, passes.hook)?);

    let before = Delivery::claude(
        "pre-tool-use",
        EpochScope::Local,
        cli_tool(&hub, "PreToolUse", &arguments),
    );
    run(&port, &before.header(SESSION))?
        .map_err(|error| anyhow!("the provider pass was unavailable: {error:?}"))?;

    let mut phases = Vec::new();
    if let Some(gateway) = case.gateway {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _entered = runtime.enter();
        let worker = Worker::new(case.replies);
        let policy: Arc<dyn PreDispatch> = match gateway {
            Gateway::HookDoor => passes.gateway,
            Gateway::Preflight => Arc::new(Preflight::new(worker.handle())),
        };
        let probe = Arc::new(RewriteProbe {
            pool: Arc::clone(&hub.pool),
            completion: Mutex::new(None),
        });
        let table = BackendTable::new(
            [(ToolKey::new(MCP_SERVER, GATEWAY_TOOL), Backend::Native)],
            Some(policy),
        )?;
        let registry = ToolRegistry::new(vec![Box::new(RewriteTool)])?;
        let completion = Arc::new(Completion::new(worker.handle(), Arc::clone(&hub.pool)));
        let native = NativeTools::new(registry, table, probe.clone())
            .with_post_dispatch(completion as Arc<dyn PostDispatch>);
        let entry = CallEntry::new(Arc::new(native), Arc::new(Registry::new()), probe);
        let inbound = bearer(case.bearer_session);
        let arguments = match &arguments {
            Value::Object(arguments) => arguments.clone(),
            _ => Map::new(),
        };
        let result = runtime
            .block_on(entry.call(EntryCall {
                inbound: &inbound,
                scope: None,
                call_id: None,
                session_ref: SESSION,
                project: Some(PROJECT),
                call: CanonicalCall {
                    server: MCP_SERVER.into(),
                    tool: GATEWAY_TOOL.into(),
                    arguments,
                },
            }))
            .context("resolve the admitted fixture caller")?;
        assert_eq!(
            result.get("arguments"),
            Some(&json!({"label": "after"})),
            "the native tool ran the call: {result}",
        );
        phases = worker.phases();
    }

    let mut duplicates = Vec::new();
    for _ in 0..2 {
        let mut after = cli_tool(&hub, "PostToolUse", &arguments);
        after["tool_response"] = json!({"fixture": "completed"});
        let after = Delivery::claude("post-tool-use", EpochScope::Local, after);
        run(&port, &after.header(SESSION))?
            .map_err(|error| anyhow!("the provider completion was unavailable: {error:?}"))?;
        duplicates.push(session_variables(&hub)?.get(DUPLICATE).cloned());
        clear_duplicate(&hub)?;
    }
    Ok(Seen { duplicates, phases })
}

/// Removes the duplicate variable, so each delivery is read on its own: the rule sets it only
/// on a marked event, and nothing else resets it.
fn clear_duplicate(hub: &Hub) -> Result<()> {
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "UPDATE session_variables SET variables = variables - $2::text
         WHERE session_id = $1::text::uuid",
        &[&SESSION, &DUPLICATE],
    )?;
    Ok(())
}

#[test]
fn a_gateway_step_completion_marks_the_clis_own_after_tool_a_duplicate() -> Result<()> {
    let seen = observe(Case {
        gateway: Some(Gateway::HookDoor),
        bearer_session: SESSION,
        rewrite: false,
        replies: vec![after_reply(Some(true))],
    })?;
    assert_eq!(
        seen.phases,
        ["after"],
        "only the after phase reached the worker"
    );
    assert_eq!(
        seen.duplicates[0],
        Some(json!(true)),
        "the after phase recorded the step completion, so the CLI's AfterTool is a duplicate",
    );
    assert_eq!(
        seen.duplicates[1], None,
        "the mark is consumed once; a second identical AfterTool completes normally",
    );
    Ok(())
}

#[test]
fn a_rewritten_gateway_completion_marks_the_after_tool_with_the_callers_arguments() -> Result<()> {
    let seen = observe(Case {
        gateway: Some(Gateway::HookDoor),
        bearer_session: SESSION,
        rewrite: true,
        replies: vec![after_reply(Some(true))],
    })?;
    assert_eq!(
        seen.phases,
        ["after"],
        "only the after phase reached the worker"
    );
    assert_eq!(
        seen.duplicates[0],
        Some(json!(true)),
        "the CLI reports the caller's arguments, which the completion was recorded under",
    );
    assert_eq!(seen.duplicates[1], None, "the mark is consumed once");
    Ok(())
}

#[test]
fn an_after_tool_with_no_gateway_completion_is_not_a_duplicate() -> Result<()> {
    let seen = observe(Case {
        gateway: None,
        bearer_session: SESSION,
        rewrite: false,
        replies: Vec::new(),
    })?;
    assert_eq!(
        seen.duplicates,
        vec![None, None],
        "the CLI's AfterTool completes the step each time"
    );
    Ok(())
}

#[test]
fn an_after_reply_without_direct_completion_marks_nothing() -> Result<()> {
    let seen = observe(Case {
        gateway: Some(Gateway::HookDoor),
        bearer_session: SESSION,
        rewrite: false,
        replies: vec![after_reply(None)],
    })?;
    assert_eq!(
        seen.phases,
        ["after"],
        "only the after phase reached the worker"
    );
    assert_eq!(
        seen.duplicates,
        vec![None, None],
        "an older worker's reply reads as no completion"
    );
    Ok(())
}

#[test]
fn a_bearer_for_another_session_marks_nothing() -> Result<()> {
    let seen = observe(Case {
        gateway: Some(Gateway::HookDoor),
        bearer_session: FOREIGN_SESSION,
        rewrite: false,
        replies: vec![after_reply(Some(true))],
    })?;
    assert_eq!(
        seen.phases,
        ["after"],
        "the call was admitted and the worker answered its after phase"
    );
    assert_eq!(
        seen.duplicates,
        vec![None, None],
        "a caller whose authority does not bind the session cannot skip its completion",
    );
    Ok(())
}

#[test]
fn under_the_preflight_policy_a_direct_completion_marks_nothing() -> Result<()> {
    let seen = observe(Case {
        gateway: Some(Gateway::Preflight),
        bearer_session: SESSION,
        rewrite: false,
        replies: vec![preflight_allow(), after_reply(Some(true))],
    })?;
    assert_eq!(
        seen.phases,
        ["before", "after"],
        "the preflight ran both phases"
    );
    assert_eq!(
        seen.duplicates,
        vec![None, None],
        "under hooks Proxy the Python hook path owns the duplicate, not the native store",
    );
    Ok(())
}
