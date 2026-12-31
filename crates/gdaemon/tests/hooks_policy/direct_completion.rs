//! A gateway call whose after phase recorded the step completion marks the CLI's own AfterTool
//! for the same call a duplicate, so the native step completion does not run a second time.

#[path = "direct_completion/native_gateway_after.rs"]
mod native_gateway_after;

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
    AGY_ENVELOPE, Frames, GATEWAY_TOOL, MCP_SERVER, RewriteProbe, RewriteTool, context, run, seams,
    seed_rule, session_variables, tool,
};
use crate::hook_execution::{Delivery, EXTERNAL, HUB, Hub, PROJECT, SESSION, uuid};

/// The variable the synthetic after-tool rule sets when the event is marked a duplicate.
const DUPLICATE: &str = "fixture_direct_duplicate";
/// The variable a synthetic after-tool rule sets on every after-tool rule pass.
const EVALUATED: &str = "fixture_direct_evaluated";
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
    /// Whether the after-tool rule pass ran for each delivery.
    evaluated: Vec<bool>,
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

/// A provider hook that follows the gateway calls.
enum Step {
    Boundary {
        hook_type: &'static str,
        /// The payload's event name.
        event_name: &'static str,
        /// AGY's `fullyIdle`, left out of the payload when `None`.
        fully_idle: Option<bool>,
    },
    /// The CLI's own PostToolUse for the gateway call.
    AfterTool,
}

/// What follows the CLI's PreToolUse: the gateway calls, then the provider hooks in order.
struct Sequence<'a> {
    /// Whether the session and its hooks are AGY's, else Claude's.
    agy: bool,
    calls: usize,
    steps: &'a [Step],
}

/// One gateway call and the Claude CLI's PostToolUse delivered twice.
const ONCE: Sequence<'static> = Sequence {
    agy: false,
    calls: 1,
    steps: &[Step::AfterTool, Step::AfterTool],
};

/// The CLI's own tool hook for the gateway call, in its provider's payload keys.
fn cli_delivery(
    hub: &Hub,
    agy: bool,
    hook_type: &'static str,
    event_name: &str,
    arguments: &Value,
) -> Delivery {
    if agy {
        let input = json!({
            "conversationId": EXTERNAL,
            "workspacePaths": [hub.project_dir],
            "machine_id": HUB,
            "toolCall": {"name": "mcp_gobby_call_tool", "args": {
                "server_name": MCP_SERVER, "tool_name": GATEWAY_TOOL, "arguments": arguments,
            }},
        });
        return Delivery::claude(hook_type, EpochScope::Local, input)
            .source("agy")
            .envelope(AGY_ENVELOPE);
    }
    let mut input = cli_tool(hub, event_name, arguments);
    if event_name == "PostToolUse" {
        input["tool_response"] = json!({"fixture": "completed"});
    }
    Delivery::claude(hook_type, EpochScope::Local, input)
}

fn observe(case: Case) -> Result<Seen> {
    observe_sequence(case, &ONCE)
}

fn observe_sequence(case: Case, sequence: &Sequence<'_>) -> Result<Seen> {
    let hub = Hub::new(Some(HUB))?;
    let source = if sequence.agy { "agy" } else { "claude" };
    hub.session(SESSION, EXTERNAL, HUB, source, PROJECT)?;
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
    seed_rule(
        &hub,
        "fixture-direct-completion-evaluated",
        11,
        json!({"event": "after_tool",
            "effects": [{"type": "set_variable", "variable": EVALUATED, "value": true}],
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

    let (pre, post) = if sequence.agy {
        ("PreToolUse", "PostToolUse")
    } else {
        ("pre-tool-use", "post-tool-use")
    };
    let before = cli_delivery(&hub, sequence.agy, pre, "PreToolUse", &arguments);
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
        for _ in 0..sequence.calls {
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
                        arguments: arguments.clone(),
                    },
                }))
                .context("resolve the admitted fixture caller")?;
            if case.bearer_session == FOREIGN_SESSION {
                assert_eq!(
                    result,
                    json!({"success": false, "error": "policy evaluation refused"}),
                    "a caller that is not the session's gets no native tool",
                );
                continue;
            }
            assert_eq!(
                result.get("arguments"),
                Some(&json!({"label": "after"})),
                "the native tool ran the call: {result}",
            );
        }
        phases = worker.phases();
    }

    let mut duplicates = Vec::new();
    let mut evaluated = Vec::new();
    for step in sequence.steps {
        if let Step::Boundary {
            hook_type,
            event_name,
            fully_idle,
        } = *step
        {
            let boundary = if sequence.agy {
                let mut input = json!({
                    "conversationId": EXTERNAL,
                    "workspacePaths": [hub.project_dir],
                    "machine_id": HUB,
                    "executionNum": 1,
                });
                if let Some(idle) = fully_idle {
                    input["fullyIdle"] = json!(idle);
                }
                Delivery::claude(hook_type, EpochScope::Local, input)
                    .source("agy")
                    .envelope(AGY_ENVELOPE)
            } else {
                let input = json!({
                    "session_id": EXTERNAL,
                    "cwd": hub.project_dir,
                    "machine_id": HUB,
                    "hook_event_name": event_name,
                    "stop_hook_active": false,
                    "reason": "other",
                });
                Delivery::claude(hook_type, EpochScope::Local, input)
            };
            run(&port, &boundary.header(SESSION))?
                .map_err(|error| anyhow!("the provider {event_name} was unavailable: {error:?}"))?;
            continue;
        }
        let after = cli_delivery(&hub, sequence.agy, post, "PostToolUse", &arguments);
        run(&port, &after.header(SESSION))?
            .map_err(|error| anyhow!("the provider completion was unavailable: {error:?}"))?;
        let variables = session_variables(&hub)?;
        duplicates.push(variables.get(DUPLICATE).cloned());
        evaluated.push(variables.get(EVALUATED) == Some(&json!(true)));
        clear_duplicate(&hub)?;
    }
    Ok(Seen {
        duplicates,
        evaluated,
        phases,
    })
}

/// Removes the duplicate and evaluated variables, so each delivery is read on its own: the
/// rules set them, and nothing else resets them.
fn clear_duplicate(hub: &Hub) -> Result<()> {
    connect_readwrite_without_grant(hub.database.url())?.execute(
        "UPDATE session_variables SET variables = variables - $2::text - $3::text
         WHERE session_id = $1::text::uuid",
        &[&SESSION, &DUPLICATE, &EVALUATED],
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
    assert!(
        seen.phases.is_empty(),
        "the refused call reached no worker phase: {:?}",
        seen.phases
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

#[test]
fn two_identical_gateway_completions_mark_two_after_tools_and_no_third() -> Result<()> {
    let seen = observe_sequence(
        Case {
            gateway: Some(Gateway::HookDoor),
            bearer_session: SESSION,
            rewrite: false,
            replies: vec![after_reply(Some(true)), after_reply(Some(true))],
        },
        &Sequence {
            agy: false,
            calls: 2,
            steps: &[Step::AfterTool, Step::AfterTool, Step::AfterTool],
        },
    )?;
    assert_eq!(
        seen.phases,
        ["after", "after"],
        "both calls ran their after phase"
    );
    assert_eq!(
        seen.evaluated,
        [true, true, true],
        "every AfterTool was evaluated"
    );
    assert_eq!(
        seen.duplicates,
        vec![Some(json!(true)), Some(json!(true)), None],
        "each completion is its own mark, consumed once",
    );
    Ok(())
}

/// A provider boundary that ends the session's tool contexts drops its unconsumed marks, so a
/// later identical AfterTool completes the step.
fn a_boundary_clears_the_mark(
    agy: bool,
    hook_type: &'static str,
    event_name: &'static str,
) -> Result<()> {
    let seen = observe_sequence(
        Case {
            gateway: Some(Gateway::HookDoor),
            bearer_session: SESSION,
            rewrite: false,
            replies: vec![after_reply(Some(true))],
        },
        &Sequence {
            agy,
            calls: 1,
            steps: &[
                Step::Boundary {
                    hook_type,
                    event_name,
                    fully_idle: None,
                },
                Step::AfterTool,
            ],
        },
    )?;
    assert_eq!(
        seen.phases,
        ["after"],
        "{event_name}: the call ran its after phase"
    );
    assert_eq!(
        seen.evaluated,
        [true],
        "{event_name}: the AfterTool was evaluated"
    );
    assert_eq!(
        seen.duplicates,
        vec![None],
        "{event_name}: the boundary cleared the mark"
    );
    Ok(())
}

#[test]
fn session_end_clears_an_unconsumed_mark() -> Result<()> {
    a_boundary_clears_the_mark(false, "session-end", "SessionEnd")
}

#[test]
fn stop_clears_an_unconsumed_mark() -> Result<()> {
    a_boundary_clears_the_mark(false, "stop", "Stop")
}

/// An AGY Stop whose payload has no `fullyIdle` ends the turn.
#[test]
fn an_agy_stop_clears_an_unconsumed_mark() -> Result<()> {
    a_boundary_clears_the_mark(true, "Stop", "Stop")
}

/// The recorded AGY 1.1.18 order: PostInvocation follows every model call, and a Stop with
/// `fullyIdle` false comes while a command still runs. The mark waits for the late PostToolUse,
/// and the idle Stop clears what is left.
#[test]
fn an_agy_mark_waits_for_the_idle_stop() -> Result<()> {
    const MODEL_CALL: Step = Step::Boundary {
        hook_type: "PostInvocation",
        event_name: "AfterAgent",
        fully_idle: None,
    };
    const fn stop(fully_idle: bool) -> Step {
        Step::Boundary {
            hook_type: "Stop",
            event_name: "Stop",
            fully_idle: Some(fully_idle),
        }
    }
    let seen = observe_sequence(
        Case {
            gateway: Some(Gateway::HookDoor),
            bearer_session: SESSION,
            rewrite: false,
            replies: vec![after_reply(Some(true)), after_reply(Some(true))],
        },
        &Sequence {
            agy: true,
            calls: 2,
            steps: &[
                MODEL_CALL,
                MODEL_CALL,
                stop(false),
                Step::AfterTool,
                stop(true),
                Step::AfterTool,
            ],
        },
    )?;
    assert_eq!(
        seen.evaluated,
        [true, true],
        "both AfterTools were evaluated"
    );
    assert_eq!(
        seen.duplicates,
        vec![Some(json!(true)), None],
        "the late AfterTool finds its mark, and the idle Stop cleared the other"
    );
    Ok(())
}

/// The AGY control for the Stop row: without the boundary, its AfterTool is flagged.
#[test]
fn an_agy_after_tool_is_marked_without_a_boundary() -> Result<()> {
    let seen = observe_sequence(
        Case {
            gateway: Some(Gateway::HookDoor),
            bearer_session: SESSION,
            rewrite: false,
            replies: vec![after_reply(Some(true))],
        },
        &Sequence {
            agy: true,
            calls: 1,
            steps: &[Step::AfterTool],
        },
    )?;
    assert_eq!(seen.evaluated, [true], "the AGY AfterTool was evaluated");
    assert_eq!(
        seen.duplicates,
        vec![Some(json!(true))],
        "the AGY AfterTool is a duplicate"
    );
    Ok(())
}
