//! The Claude host against a fake CLI that speaks the stream-json protocol.
use std::collections::VecDeque;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use gobby_core::acp::{CallbackError, SandboxLaunch, SandboxPrepare, SandboxRequest};
use gobby_core::admission::Caller;
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::postgres_pool::{FenceCapture, Pool};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_sessions::approval_policy::AdmittedWrite;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

use super::Host;
use super::ports::{ClaudePort, ClaudeProcess, Paged, PreparedModel, SandboxLists, StagedContext};
use crate::hosts::launch::{LaunchHistory, ProviderLaunch, SandboxPolicy, SandboxSnapshot};
use crate::hosts::ports::{HostPorts, StoredChat};
use crate::hosts::state::StorageOwner;
use crate::hosts::{ChatHosts, ProviderHost, StopOutcome};
use crate::lifecycle::{
    LifecycleDecision, LifecycleError, LifecycleEvent, LifecycleFuture, LifecyclePass,
    LifecyclePort, LifecycleSession, PromptDelivery,
};
use crate::turn_hooks::TurnPolicy;
use crate::turn_output::TurnStreamError;
use crate::wire::{HistoryMessage, decode_optional_fields};
use crate::ws_config::{ChatMode, LiveConfig};
use crate::ws_heartbeat::ChatRuntime;
use crate::ws_turn::{
    PreparationSelection, TurnCompletion, TurnEnd, TurnHost, TurnIdentity, TurnOutput, TurnRequest,
    TurnSession,
};

mod endpoints;
mod permissions;
mod port;
mod stops;

const SESSION: &str = "22222222-0000-4000-8000-000000000001";
const PROJECT: &str = "33333333-0000-4000-8000-000000000001";
const ID: &str = "conversation";
const SYSTEM_PROMPT: &str = "private system prompt";
const PROVIDER_TEXT: &str = "private provider text";
const LIMIT: Duration = Duration::from_secs(10);

/// Answers the version probe and the handshake, and logs what the host sends.
const CLI: &str = r#"#!/usr/bin/env -S python3 -I
import json, os, stat, sys, time

ROOT = os.path.dirname(os.path.abspath(__file__))
LOG = os.path.join(ROOT, "log.jsonl")

if sys.argv[1:] in (["-v"], ["--version"]):
    if os.path.exists(os.path.join(ROOT, "record-version-probe")):
        with open(os.path.join(ROOT, "version-probe"), "w") as probe:
            probe.write(sys.argv[1])
    print("2.1.0 (Claude Code)")
    sys.exit(0)

def log(**entry):
    with open(LOG, "a") as out:
        out.write(json.dumps(entry) + "\n")

def starts():
    if not os.path.exists(LOG):
        return 0
    with open(LOG) as entries:
        return sum(json.loads(entry)["event"] == "start" for entry in entries)

def send(frame):
    print(json.dumps(frame), flush=True)

def read():
    line = sys.stdin.readline()
    if not line:
        log(event="eof")
        sys.exit(0)
    return json.loads(line)

def reply(frame):
    send({"type": "control_response", "response": {
        "subtype": "success", "request_id": frame["request_id"], "response": {}}})

inbox = []
interrupts = 0
serial = 0

def pump():
    global interrupts
    frame = read()
    if frame["type"] == "control_request":
        log(event="control", request=frame["request"])
        interrupts += frame["request"]["subtype"] == "interrupt"
        reply(frame)
    else:
        inbox.append(frame)

def take(matches):
    while True:
        for index, frame in enumerate(inbox):
            if matches(frame):
                return inbox.pop(index)
        pump()

def idle():
    take(lambda frame: False)

def interrupted():
    while not interrupts:
        pump()

def until(name):
    while not os.path.exists(os.path.join(ROOT, name)):
        time.sleep(0.01)

def prompt():
    frame = take(lambda frame: frame["type"] == "user")
    log(event="prompt", content=frame["message"]["content"])

def ask(name, request):
    global serial
    serial += 1
    send({"type": "control_request", "request_id": f"cli-{serial}", "request": request})
    return name, f"cli-{serial}"

def hook(name, **fields):
    request = {"hook_event_name": name, "session_id": "fixture", "cwd": ROOT,
               "transcript_path": os.path.join(ROOT, "main.jsonl"), **fields}
    return ask(name, {"subtype": "hook_callback", "input": request,
                      "tool_use_id": fields.get("tool_use_id"),
                      "callback_id": HOOKS[name][0]["hookCallbackIds"][0]})

def permission(tool, arguments, **fields):
    return ask("permission", {"subtype": "can_use_tool", "tool_name": tool,
                              "input": arguments, **fields})

def answer(asked):
    name, request_id = asked
    frame = take(lambda frame: frame["type"] == "control_response"
                 and frame["response"]["request_id"] == request_id)
    log(event="answer", name=name, response=frame["response"].get("response"))

def post_tool(tool_use_id, **fields):
    return hook("PostToolUse", tool_name="Read", tool_input={}, tool_response="text",
                tool_use_id=tool_use_id, **fields)

def init(session):
    send({"type": "system", "subtype": "init", "session_id": session})

def compacted():
    send({"type": "system", "subtype": "compact_boundary"})

def stream(event, parent=None):
    send({"type": "stream_event", "session_id": "fixture", "parent_tool_use_id": parent,
          "event": event})

def request(parent=None):
    stream({"type": "message_start", "message": {"usage": {"input_tokens": 1}}}, parent)

def assistant(content, **fields):
    send({"type": "assistant", "parent_tool_use_id": None, "session_id": "fixture",
          "message": {"model": "old", "content": content}, **fields})

def tool(tool_use_id):
    assistant([{"type": "tool_use", "id": tool_use_id, "name": "Read", "input": {}}])

def done(session="fixture", **fields):
    send({"type": "result", "subtype": "success", "is_error": False, "session_id": session,
          "duration_ms": 1, "num_turns": 1, "usage": {"input_tokens": 1, "output_tokens": 1},
          **fields})

def opening():
    prompt()
    answer(hook("UserPromptSubmit", prompt="hello"))

def turn(session="fixture"):
    opening()
    request()
    done(session)

START = starts() + 1
flags = sys.argv[1:]
# Only the names: a value can be a secret of the machine that runs the test.
entry = {"event": "start", "argv": flags, "sandbox": os.environ.get("FIXTURE_SANDBOX"),
         "key": os.environ.get("FIXTURE_KEY"), "names": sorted(os.environ)}
if "--system-prompt-file" in flags:
    path = flags[flags.index("--system-prompt-file") + 1]
    with open(path) as text:
        entry["prompt"] = {
            "path": path, "text": text.read(),
            "file": stat.S_IMODE(os.stat(path).st_mode),
            "directory": stat.S_IMODE(os.stat(os.path.dirname(path)).st_mode)}
initialize = read()
HOOKS = initialize["request"].get("hooks") or {}
log(**entry, hooks=HOOKS)
if os.path.exists(os.path.join(ROOT, "refuse")):
    sys.exit(1)
resuming = any(flag == "--resume" or flag.startswith("--resume=") for flag in flags)
if resuming and os.path.exists(os.path.join(ROOT, "refuse-resume")):
    sys.exit(1)
reply(initialize)
"#;

/// Every turn runs to its Result.
const TURNS: &str = "while True:\n    turn()\n";

struct State {
    mode: ChatMode,
    resume: Option<String>,
    /// The launch value holds the first entry; every later read takes the next one.
    history: VecDeque<LaunchHistory>,
    queue: Vec<Value>,
    /// Queued entries that fit one answer.
    limit: usize,
    /// Parts are split at `|` and count towards the limit like queued entries.
    pages_parts: bool,
    page_fails: bool,
    commits: Vec<StagedContext>,
    contexts: Vec<(LifecycleEvent, &'static str)>,
    evaluated: Vec<LifecycleEvent>,
    transcripts: Vec<PathBuf>,
    /// Prompt acknowledgements and ended streams, in order.
    steps: Vec<&'static str>,
    results: Vec<Option<TurnStreamError>>,
    hold_tools: bool,
    hold_transcript: bool,
    /// The data of every Stop that was evaluated.
    stops: Vec<Value>,
    /// What the rules answer when Claude asks to stop, in order. `Null` stands for rules
    /// that failed or were late.
    stop_answers: VecDeque<Value>,
    hold_stop: bool,
    /// What the BeforeTool rules answer. `Null` stands for rules that failed.
    judgement: Option<Value>,
    /// Files below the root whose write the plan write rule admits. It blocks every other
    /// write. `None` stands for a pass without that rule.
    admitted: Option<Vec<&'static str>>,
    /// Files below the root that the same rule admits as workspace files, not as plans.
    workspace: Vec<&'static str>,
    /// The pinned policy, when it is enabled.
    sandbox: Option<Value>,
    sandbox_prepare: Option<SandboxPrepare>,
    settings: Option<PathBuf>,
    sandbox_lists: Option<SandboxLists>,
    script: port::Script,
}

/// Every boundary around the host: stores, launch inputs and lifecycle rules.
struct Fake {
    root: PathBuf,
    /// Only its lease is used. It never connects.
    pool: Pool,
    state: Mutex<State>,
    release_tools: Notify,
    release_stop: Notify,
    release_page: Notify,
    release_prepare: Notify,
}

impl Fake {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }
}

fn target() -> TurnIdentity {
    TurnIdentity {
        conversation_id: ID.into(),
        project_id: PROJECT.into(),
        session_id: SESSION.into(),
    }
}

impl HostPorts for Fake {
    fn read<'a>(
        &'a self,
        _conversation: &'a str,
        _session_hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<StoredChat>, String>> {
        Box::pin(async move {
            let (mode, model) = {
                let state = self.state();
                (state.mode, state.script.stored_model.unwrap_or("old"))
            };
            Ok(Some(StoredChat {
                target: target(),
                config: LiveConfig {
                    provider: Some("claude".into()),
                    mode,
                    ..LiveConfig::default()
                },
                model: Some(model.into()),
                project_root: Some(self.root.clone()),
                approved_tools: Vec::new(),
                ended: false,
                cleared_external_id: None,
            }))
        })
    }

    fn launch<'a>(
        &'a self,
        _provider: &'a str,
        _request: &'a TurnRequest,
        row: &'a StoredChat,
    ) -> BoxFut<'a, Result<ProviderLaunch, String>> {
        Box::pin(async move {
            let (sandbox, history, resume) = {
                let mut state = self.state();
                (
                    state.sandbox.clone(),
                    state.history.pop_front(),
                    state.resume.clone(),
                )
            };
            Ok(ProviderLaunch {
                cwd: self.root.clone(),
                workspace_generation: 0,
                model: row.model.clone(),
                reasoning_effort: None,
                permission_mode: row.config.mode,
                sandbox: SandboxSnapshot {
                    policy_hash: "fixture-policy".into(),
                    policy: sandbox.map_or(SandboxPolicy::Disabled, SandboxPolicy::Enabled),
                },
                daemon_port: 1,
                websocket_port: 2,
                provider_resume_id: resume,
                session_ref: Some("#1".into()),
                source_session_id: None,
                history: history.unwrap_or(LaunchHistory::None),
                system_prompt_override: None,
                agy_hook_proof: None,
            })
        })
    }

    fn activate<'a>(
        &'a self,
        _: &'a TurnIdentity,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Result<bool, String>> {
        Box::pin(async { Ok(true) })
    }

    fn clear<'a>(&'a self, _: &'a TurnIdentity) -> BoxFut<'a, Result<bool, String>> {
        Box::pin(async { Ok(true) })
    }

    fn persist_approval<'a>(
        &'a self,
        _: &'a TurnIdentity,
        _: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn global_rules(&self) -> Option<Value> {
        None
    }

    fn set_context_route<'a>(
        &'a self,
        _: &'a TurnIdentity,
        _: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn plan_timed_out<'a>(&'a self, _: &'a TurnIdentity) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

impl ClaudePort for Fake {
    fn process<'a>(
        &'a self,
        _: &'a TurnIdentity,
        launch: &'a ProviderLaunch,
    ) -> BoxFut<'a, Result<ClaudeProcess, String>> {
        Box::pin(async move {
            let model = match launch.model.as_deref() {
                Some(model) => Some(self.prepared(model).await?),
                None => None,
            };
            let key = self.state().script.key;
            let path = std::env::var_os("PATH").expect("PATH");
            let (sandbox_prepare, settings, sandbox_lists) = {
                let state = self.state();
                (
                    state.sandbox_prepare.clone(),
                    state.settings.clone(),
                    state.sandbox_lists.clone(),
                )
            };
            Ok(ClaudeProcess {
                cli_path: self.root.join("claude"),
                supervisor: gobby_core::acp::SupervisorCommand {
                    executable: std::env::var_os("GOBBY_TEST_ACP_SUPERVISOR")
                        .expect("nextest gcore-child-fixtures provides the ACP supervisor")
                        .into(),
                    dispatch_arg: "--acp-supervisor".into(),
                },
                model,
                sandbox_prepare,
                parent_env: [("PATH".into(), path)].into(),
                env_overrides: [("FIXTURE_OVERRIDE".into(), "1".into())].into(),
                required_env: [
                    ("FIXTURE_REQUIRED".into(), "1".into()),
                    ("FIXTURE_KEY".into(), key.into()),
                ]
                .into(),
                settings,
                sandbox_lists,
                mcp_servers: json!({"gobby": {"command": "gobby", "args": []}}),
                system_prompt: SYSTEM_PROMPT.into(),
                current_branch: None,
                worktree_path: None,
            })
        })
    }

    fn history<'a>(&'a self, _: &'a TurnIdentity, _: Option<&'a str>) -> BoxFut<'a, LaunchHistory> {
        Box::pin(async move {
            self.state()
                .history
                .pop_front()
                .unwrap_or(LaunchHistory::None)
        })
    }

    fn deliverable(&self, text: &str) -> bool {
        let unsplittable = self.state().script.unsplittable;
        unsplittable.is_none_or(|run| !text.contains(run))
    }

    fn page<'a>(
        &'a self,
        _: &'a TurnIdentity,
        staged: Option<&'a StagedContext>,
        owed: &'a [Value],
        mut parts: Vec<String>,
    ) -> BoxFut<'a, Result<Paged, String>> {
        Box::pin(async move {
            let held = self.state().script.held_part;
            if held.is_some_and(|held| parts.iter().any(|part| part == held)) {
                self.release_page.notified().await;
            }
            let mut state = self.state();
            if staged.is_none() {
                state.script.order.push("read");
            }
            let run = state.script.unsplittable;
            let endless = run.is_some_and(|run| parts.iter().any(|part| part.contains(run)));
            if state.page_fails || endless {
                return Err(PROVIDER_TEXT.into());
            }
            let mut staged = staged.cloned().unwrap_or_else(|| StagedContext {
                stored: state.queue.clone(),
                rest: state.queue.clone(),
            });
            staged.rest.extend(owed.iter().cloned());
            let mut waiting = vec![0; parts.len()];
            if state.pages_parts {
                for (part, pages) in std::mem::take(&mut parts).iter().zip(&mut waiting) {
                    let before = staged.rest.len();
                    staged.rest.extend(part.split('|').map(Value::from));
                    *pages = staged.rest.len() - before;
                }
            }
            let fitting = state.limit.min(staged.rest.len());
            let text: Vec<String> = staged
                .rest
                .drain(..fitting)
                .map(|entry| entry.as_str().unwrap().to_owned())
                .chain(parts)
                .collect();
            // The answer takes from the front, so what waits of the parts is at the end.
            let mut left = staged.rest.len();
            for pages in waiting.iter_mut().rev() {
                *pages = left.min(*pages);
                left -= *pages;
            }
            Ok(Paged {
                text: (!text.is_empty()).then(|| text.join("\n\n")),
                context: staged,
                waiting,
            })
        })
    }

    fn lease(&self) -> Result<FenceCapture, String> {
        let mut state = self.state();
        state.script.order.push("lease");
        if state.script.lease_fails {
            return Err(PROVIDER_TEXT.into());
        }
        // Each lease is a new one, as if the daemon had lost the one before and won it again.
        self.pool.rebind_fence(WriteFence::new("fixture", 1));
        let lease = self.pool.capture_fence();
        state.script.leases.push(lease.clone());
        Ok(lease)
    }

    fn commit<'a>(
        &'a self,
        _: &'a TurnIdentity,
        lease: &'a FenceCapture,
        staged: &'a StagedContext,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let mut state = self.state();
            state.script.order.push("commit");
            state.script.committed.push(lease.clone());
            if state.script.commit_fails {
                return Err(PROVIDER_TEXT.into());
            }
            state.queue = staged.rest.clone();
            // A commit that changes nothing is of no interest to any row.
            if staged.stored != staged.rest {
                state.commits.push(staged.clone());
            }
            Ok(())
        })
    }

    fn transcript<'a>(
        &'a self,
        _: &'a TurnIdentity,
        provider_session_id: &'a str,
        path: &'a Path,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            let (hold, fails) = {
                let mut state = self.state();
                state.transcripts.push(path.into());
                let session = provider_session_id.to_owned();
                state.script.provider_sessions.push(session);
                (state.hold_transcript, state.script.transcript_fails)
            };
            if hold {
                std::future::pending::<()>().await;
            }
            if fails {
                return Err(PROVIDER_TEXT.into());
            }
            Ok(())
        })
    }

    fn prepare<'a>(
        &'a self,
        _: &'a TurnIdentity,
        model: &'a str,
    ) -> BoxFut<'a, Result<PreparedModel, String>> {
        Box::pin(self.prepared(model))
    }

    fn endpoint_identity(&self, model: &str) -> Option<u64> {
        self.current(model)
    }

    fn context_window<'a>(&'a self, model: &'a PreparedModel) -> BoxFut<'a, Option<u64>> {
        Box::pin(async move {
            let hangs = {
                let script = &mut self.state().script;
                let limit = model.endpoint.as_ref().and_then(|endpoint| endpoint.limit);
                script.windows.push((model.name.clone(), limit));
                script.window_hangs
            };
            if hangs {
                std::future::pending::<()>().await;
            }
            None
        })
    }
}

impl LifecyclePort for Fake {
    fn evaluate<'a>(
        &'a self,
        session: &'a LifecycleSession,
        event: LifecycleEvent,
        data: Map<String, Value>,
        _deadline: Instant,
    ) -> LifecycleFuture<'a, LifecyclePass> {
        Box::pin(async move {
            if event == LifecycleEvent::Stop {
                // The turn runner's own Stop names a reason; Claude's question does not.
                let asked = !data.contains_key("reason");
                let (answer, hold) = {
                    let mut state = self.state();
                    state.evaluated.push(event);
                    state.stops.push(Value::Object(data));
                    let answer = asked.then(|| state.stop_answers.pop_front()).flatten();
                    (answer, state.hold_stop && asked)
                };
                if hold {
                    self.release_stop.notified().await;
                }
                return LifecyclePass {
                    decision: match answer {
                        Some(Value::Object(response)) => LifecycleDecision::Response(response),
                        _ => LifecycleDecision::NoDecision,
                    },
                    prompt_delivery: None,
                    plan_write: None,
                };
            }
            let judged = event == LifecycleEvent::BeforeTool;
            let mut plan_write = None;
            let admitted = self.state().admitted.clone().filter(|_| judged);
            let written = data
                .get("tool_input")
                .and_then(|input| input["file_path"].as_str());
            if let (Some(path), Some(admitted)) = (written, admitted) {
                let workspace = self.state().workspace.clone();
                let named = |names: &[&'static str]| {
                    let mut names = names.iter().copied();
                    names.find(|name| Path::new(path).ends_with(name))
                };
                let plan = named(&admitted);
                let Some(name) = plan.or_else(|| named(&workspace)) else {
                    return LifecyclePass {
                        decision: LifecycleDecision::Response(Map::from_iter([
                            ("decision".into(), "block".into()),
                            ("reason".into(), "not a plan file".into()),
                        ])),
                        prompt_delivery: None,
                        plan_write: None,
                    };
                };
                plan_write = Some(AdmittedWrite {
                    targets: vec![self.root.canonicalize().unwrap().join(name)],
                    is_plan: plan.is_some(),
                });
            }
            let (context, judgement, hold) = {
                let mut state = self.state();
                state.evaluated.push(event);
                if plan_write.is_some() && state.judgement.is_none() {
                    state.judgement = Some(json!({"decision": "allow"}));
                }
                let scripted = (event == LifecycleEvent::AfterTool)
                    .then(|| state.script.after_tool.pop_front())
                    .flatten();
                let context = scripted.or_else(|| {
                    let mut contexts = state.contexts.iter();
                    let found = contexts.find(|(owner, _)| *owner == event);
                    found.map(|(_, context)| *context)
                });
                (
                    context,
                    state.judgement.clone().filter(|_| judged),
                    state.hold_tools && judged,
                )
            };
            if hold {
                self.release_tools.notified().await;
            }
            LifecyclePass {
                decision: match (judgement, context) {
                    (Some(Value::Object(response)), _) => LifecycleDecision::Response(response),
                    (Some(_), _) => LifecycleDecision::Blocked { reason: "failed" },
                    (None, Some(context)) => LifecycleDecision::Response(Map::from_iter([(
                        "context".into(),
                        context.into(),
                    )])),
                    (None, None) => LifecycleDecision::NoDecision,
                },
                prompt_delivery: (event == LifecycleEvent::BeforeAgent).then(|| {
                    PromptDelivery::new(session.session_id, Map::new(), vec!["message".into()])
                }),
                plan_write,
            }
        })
    }

    fn acknowledge_prompt<'a>(
        &'a self,
        delivery: &'a mut PromptDelivery,
        _deadline: Instant,
    ) -> LifecycleFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async move {
            self.state().steps.push("acknowledged");
            delivery.mark_acknowledged();
            Ok(())
        })
    }
}

/// Keeps each typed stream result, which the chat frames do not show.
struct Recorder {
    hosts: ChatHosts,
    fake: Arc<Fake>,
}

impl TurnHost for Recorder {
    fn resolve<'a>(
        &'a self,
        conversation: &'a str,
        session_hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<TurnIdentity>, String>> {
        self.hosts.resolve(conversation, session_hint)
    }

    fn prepare<'a>(&'a self, request: &'a TurnRequest) -> BoxFut<'a, Result<TurnSession, String>> {
        self.hosts.prepare(request)
    }

    fn storage_owner(&self, target: &TurnIdentity) -> Option<StorageOwner> {
        self.hosts.storage_owner(target)
    }

    fn prepare_with_host_status<'a>(
        &'a self,
        request: &'a TurnRequest,
    ) -> BoxFut<'a, Result<(TurnSession, bool), String>> {
        self.hosts.prepare_with_host_status(request)
    }

    fn prepare_with_effort<'a>(
        &'a self,
        request: &'a TurnRequest,
        effort: Option<&'a str>,
    ) -> BoxFut<'a, Result<(TurnSession, bool), String>> {
        self.hosts.prepare_with_effort(request, effort)
    }

    fn switch_turn_model<'a>(
        &'a self,
        target: &'a TurnIdentity,
        model: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        self.hosts.switch_turn_model(target, model)
    }

    fn stream<'a>(
        &'a self,
        request: &'a TurnRequest,
        output: &'a mut TurnOutput<'_>,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        Box::pin(async move {
            let result = self.hosts.stream(request, output).await;
            let mut state = self.fake.state();
            state.steps.push("streamed");
            state.results.push(result.as_ref().err().copied());
            result
        })
    }

    fn end<'a>(
        &'a self,
        target: &'a TurnIdentity,
        reason: TurnEnd,
    ) -> BoxFut<'a, Result<(), String>> {
        self.hosts.end(target, reason)
    }

    fn live_model(&self, target: &TurnIdentity) -> Option<String> {
        self.hosts.live_model(target)
    }

    fn preparation_selection(&self, target: &TurnIdentity) -> Option<PreparationSelection> {
        self.hosts.preparation_selection(target)
    }

    fn cancel_preparation<'a>(
        &'a self,
        target: &'a TurnIdentity,
        selection: Option<&'a PreparationSelection>,
        configuration_changed: bool,
    ) -> BoxFut<'a, Result<(), String>> {
        self.hosts
            .cancel_preparation(target, selection, configuration_changed)
    }

    fn publish_preparation_model<'a>(
        &'a self,
        target: &'a TurnIdentity,
        model: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        self.hosts.publish_preparation_model(target, model)
    }

    fn tool_policy(&self, target: &TurnIdentity) -> TurnPolicy {
        self.hosts.tool_policy(target)
    }
}

#[derive(Default)]
struct Output(Mutex<Vec<Value>>);

impl WsSender for Output {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        // Queued during the call: a caller may drop the receipt.
        if let WsFrame::Text(text) = frame {
            let frame = serde_json::from_str(&text).unwrap();
            self.0.lock().unwrap().push(frame);
        }
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _: u16, _: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

/// The fixture's private directory, removed at the end of the test.
struct Root(PathBuf);

impl Drop for Root {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Rig {
    fake: Arc<Fake>,
    host: Arc<Host>,
    recorder: Arc<Recorder>,
    runtime: ChatRuntime,
    connection: WsConnection,
    output: Arc<Output>,
    root: Root,
}

impl Rig {
    /// `body` is what the fake CLI does after the handshake.
    fn new(body: &str) -> Self {
        let root = std::env::temp_dir().join(format!("gchat-claude-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let cli = root.join("claude");
        fs::write(&cli, format!("{CLI}\n{body}")).unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        let fake = Arc::new(Fake {
            root: root.clone(),
            pool: port::unconnected_pool(),
            state: Mutex::new(State {
                mode: ChatMode::Bypass,
                resume: None,
                history: VecDeque::new(),
                queue: Vec::new(),
                limit: 1,
                pages_parts: false,
                page_fails: false,
                commits: Vec::new(),
                contexts: Vec::new(),
                evaluated: Vec::new(),
                transcripts: Vec::new(),
                steps: Vec::new(),
                results: Vec::new(),
                hold_tools: false,
                hold_transcript: false,
                stops: Vec::new(),
                stop_answers: VecDeque::new(),
                hold_stop: false,
                judgement: None,
                admitted: None,
                workspace: Vec::new(),
                sandbox: None,
                sandbox_prepare: None,
                settings: None,
                sandbox_lists: Some(rendered_lists()),
                script: port::Script::default(),
            }),
            release_tools: Notify::new(),
            release_stop: Notify::new(),
            release_page: Notify::new(),
            release_prepare: Notify::new(),
        });
        let host = Arc::new(Host::new(fake.clone()));
        let provider: Arc<dyn ProviderHost> = host.clone();
        let recorder = Arc::new(Recorder {
            hosts: ChatHosts::with_providers(fake.clone(), [("claude", provider)].into()),
            fake: fake.clone(),
        });
        let output = Arc::new(Output::default());
        Self {
            runtime: ChatRuntime::default()
                .with_turn_host(recorder.clone())
                .with_lifecycle(fake.clone()),
            connection: WsConnection {
                id: WsConnectionId::new(1),
                caller: Caller::BreakGlass,
                sender: output.clone(),
            },
            fake,
            host,
            recorder,
            output,
            root: Root(root),
        }
    }

    fn queue(&self, entries: &[&str]) {
        self.fake.state().queue = entries.iter().map(|entry| json!(entry)).collect();
    }

    async fn send(&self, kind: &'static str, request: &str) {
        let frame = json!({
            "type": kind, "conversation_id": ID, "request_id": request, "content": "hello",
        });
        self.runtime
            .handle(&self.connection, kind, frame)
            .await
            .unwrap();
    }

    /// Run one turn to its last frame, which is `Null` when none arrives in time.
    async fn turn(&self, request: &str) -> Value {
        self.send("chat_message", request).await;
        let last = || {
            self.frames().into_iter().find(|frame| {
                frame["request_id"] == request
                    && (frame["done"] == true
                        || matches!(frame["type"].as_str(), Some("error" | "chat_error")))
            })
        };
        eventually(|| last().is_some()).await;
        last().unwrap_or_default()
    }

    fn frames(&self) -> Vec<Value> {
        self.output.0.lock().unwrap().clone()
    }

    /// What the CLI logged under `event`.
    fn logged(&self, event: &str) -> Vec<Value> {
        let log = fs::read_to_string(self.root.0.join("log.jsonl")).unwrap_or_default();
        log.lines()
            // The last line can still be in writing.
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|entry| entry["event"] == event)
            .collect()
    }

    /// The answers the CLI received for `name`, in order.
    fn answers(&self, name: &str) -> Vec<Value> {
        self.logged("answer")
            .into_iter()
            .filter(|entry| entry["name"] == name)
            .map(|entry| entry["response"].clone())
            .collect()
    }

    /// The context in each answer to the hook `name`.
    fn contexts(&self, name: &str) -> Vec<String> {
        self.answers(name)
            .iter()
            .map(|answer| {
                let text = &answer["hookSpecificOutput"]["additionalContext"];
                text.as_str().unwrap_or_default().to_owned()
            })
            .collect()
    }

    fn acknowledged(&self) -> usize {
        let steps = &self.fake.state().steps;
        steps.iter().filter(|step| **step == "acknowledged").count()
    }

    fn results(&self) -> Vec<Option<TurnStreamError>> {
        self.fake.state().results.clone()
    }

    fn touch(&self, name: &str) {
        fs::write(self.root.0.join(name), "").unwrap();
    }

    /// The prompt file the first process was started with.
    fn prompt_file(&self) -> Option<PathBuf> {
        let start = self.logged("start").into_iter().next()?;
        start["prompt"]["path"].as_str().map(PathBuf::from)
    }
}

/// Whether `condition` holds within the limit.
async fn eventually(condition: impl Fn() -> bool) -> bool {
    let end = Instant::now() + LIMIT;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() > end {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// The value of `flag` in one start, given after it or after an equals sign.
fn argument<'a>(start: &'a Value, flag: &str) -> Option<&'a str> {
    let mut argv = start["argv"].as_array()?.iter().filter_map(Value::as_str);
    while let Some(argument) = argv.next() {
        match argument.strip_prefix(flag) {
            Some("") => return argv.next(),
            Some(value) if value.starts_with('=') => return value.strip_prefix('='),
            _ => {}
        }
    }
    None
}

fn denied(answer: &Value) -> bool {
    answer["behavior"] == "deny" || answer["hookSpecificOutput"]["permissionDecision"] == "deny"
}

fn said(text: &str) -> LaunchHistory {
    LaunchHistory::Loaded(vec![HistoryMessage {
        id: Uuid::nil(),
        conversation_id: ID.into(),
        role: "user".into(),
        content: text.into(),
        seq: 1,
        created_at: chrono::DateTime::UNIX_EPOCH,
        optional: decode_optional_fields(None, None, None),
    }])
}

// Delivery

#[tokio::test]
async fn claude_receives_the_added_context_once_before_the_prompt() {
    let rig = Rig::new("opening()\nrequest()\ndone()\nidle()\n");
    let frame = json!({
        "type": "chat_message", "conversation_id": ID, "request_id": "wire-context",
        "content": "hello", "inject_context": "wire-only note",
    });
    rig.runtime
        .handle(&rig.connection, "chat_message", frame)
        .await
        .unwrap();
    let completed = eventually(|| {
        rig.frames()
            .iter()
            .any(|frame| frame["request_id"] == "wire-context" && frame["done"] == true)
    })
    .await;
    assert!(completed, "{:?}", rig.frames());

    let prompts = rig.logged("prompt");
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0]["content"], "hello");
    let contexts = rig.contexts("UserPromptSubmit");
    assert_eq!(contexts.len(), 1);
    let context = &contexts[0];
    assert_eq!(context.matches("<gobby-context>").count(), 1, "{context:?}");
    assert_eq!(
        context.matches("</gobby-context>").count(),
        1,
        "{context:?}"
    );
    assert_eq!(context.matches("wire-only note").count(), 1, "{context:?}");
    let (_, block) = context.split_once("<gobby-context>").unwrap();
    let (body, _) = block.split_once("</gobby-context>").unwrap();
    assert!(body.ends_with("\n\nwire-only note\n"), "{context:?}");
    assert_eq!(rig.fake.state().steps, ["acknowledged", "streamed"]);
}

#[tokio::test]
async fn a_prompt_is_delivered_once_and_before_the_turn_ends() {
    let rig = Rig::new("opening()\nrequest()\nrequest()\ndone()\nidle()\n");
    rig.fake.state().contexts = vec![(LifecycleEvent::BeforeAgent, "agent context")];
    let last = rig.turn("first").await;
    assert_eq!(last["sdk_session_id"], "fixture");
    assert_eq!(rig.logged("prompt")[0]["content"], "hello");
    let contexts = rig.contexts("UserPromptSubmit");
    assert_eq!(contexts.len(), 1);
    assert!(contexts[0].contains("agent context"), "{contexts:?}");
    assert!(
        contexts[0].contains("You are in YOLO MODE."),
        "{contexts:?}"
    );
    assert_eq!(rig.fake.state().steps, ["acknowledged", "streamed"]);
}

#[tokio::test]
async fn a_prompt_hook_that_never_ran_leaves_the_context_owed() {
    let rig = Rig::new("prompt()\nrequest()\ndone()\nidle()\n");
    let last = rig.turn("first").await;
    assert_eq!(last["sdk_session_id"], "fixture");
    assert_eq!(rig.acknowledged(), 0);
}

#[tokio::test]
async fn a_process_that_dies_after_the_prompt_is_not_started_again_in_that_turn() {
    let rig = Rig::new("if START == 1:\n    opening()\n    sys.exit(0)\nturn()\nidle()\n");
    rig.queue(&["queued"]);
    let last = rig.turn("first").await;
    assert_eq!(rig.results(), [Some(TurnStreamError::Connection)]);
    assert_eq!(last["type"], "chat_error");
    assert_eq!(last["code"], "CONNECTION_ERROR");
    assert_eq!(
        last["error"],
        "Connection to Claude API failed. Please try again."
    );
    assert_eq!(rig.logged("start").len(), 1);
    assert!(rig.contexts("UserPromptSubmit")[0].contains("queued"));
    // The answer was lost, so nothing is settled and the next turn sends it again.
    assert_eq!(rig.acknowledged(), 0);
    assert!(rig.fake.state().commits.is_empty());
    let last = rig.turn("second").await;
    assert_eq!(last["sdk_session_id"], "fixture");
    assert!(rig.contexts("UserPromptSubmit")[1].contains("queued"));
}

#[tokio::test]
async fn only_a_request_of_the_main_agent_after_the_answer_settles() {
    let rig = Rig::new(concat!(
        "opening()\ninit('fixture')\nstream({'type': 'content_block_delta'})\n",
        "request(parent='tool')\nsys.exit(0)\n",
    ));
    rig.queue(&["queued"]);
    rig.turn("first").await;
    let contexts = rig.contexts("UserPromptSubmit");
    assert_eq!(contexts.len(), 1);
    assert!(contexts[0].contains("queued"));
    assert_eq!(rig.acknowledged(), 0);
    assert!(rig.fake.state().commits.is_empty());
}

// Dropped turns and late callbacks

#[tokio::test]
async fn a_stopped_turn_is_read_to_its_result_before_the_next_one() {
    let rig = Rig::new(concat!(
        "opening()\nrequest()\nlog(event='held')\ninterrupted()\ndone('old')\n",
        "turn('new')\nidle()\n",
    ));
    rig.send("chat_message", "first").await;
    assert!(eventually(|| !rig.logged("held").is_empty()).await);
    rig.send("stop_chat", "stop").await;
    let last = rig.turn("second").await;
    assert_eq!(last["sdk_session_id"], "new");
    assert_eq!(rig.logged("start").len(), 1);
}

#[tokio::test]
async fn a_stopped_turn_without_a_result_reconnects_with_resume() {
    let rig = Rig::new(concat!(
        "if START == 1:\n    init('old')\n    opening()\n    request()\n",
        "    log(event='held')\n    idle()\n",
        "turn('new')\nidle()\n",
    ));
    rig.send("chat_message", "first").await;
    assert!(eventually(|| !rig.logged("held").is_empty()).await);
    rig.send("stop_chat", "stop").await;
    let last = rig.turn("second").await;
    assert_eq!(last["sdk_session_id"], "new");
    let starts = rig.logged("start");
    assert_eq!(starts.len(), 2);
    assert_eq!(argument(&starts[0], "--resume"), None);
    let resumed = starts[1]["argv"].as_array().unwrap();
    assert!(resumed.iter().any(|arg| arg == "--resume=old"));
    assert!(!resumed.iter().any(|arg| arg == "--continue"));
}

#[tokio::test]
async fn a_callback_without_a_turn_is_denied() {
    let rig = Rig::new(concat!(
        "turn()\nuntil('go')\n",
        "answer(hook('PreToolUse', tool_name='Read', tool_input={}, tool_use_id='t1'))\n",
        "answer(permission('Read', {}, tool_use_id='t2'))\nidle()\n",
    ));
    let last = rig.turn("first").await;
    assert_eq!(last["sdk_session_id"], "fixture");
    rig.touch("go");
    assert!(eventually(|| !rig.answers("permission").is_empty()).await);
    assert!(denied(&rig.answers("PreToolUse")[0]));
    assert!(denied(&rig.answers("permission")[0]));
    let evaluated = &rig.fake.state().evaluated;
    assert!(!evaluated.contains(&LifecycleEvent::BeforeTool));
}

#[tokio::test]
async fn a_callback_that_outlives_its_turn_is_denied() {
    let rig = Rig::new(concat!(
        "opening()\nrequest()\n",
        "late = hook('PreToolUse', tool_name='Read', tool_input={}, tool_use_id='t1')\n",
        "interrupted()\ndone()\nanswer(late)\nturn()\nidle()\n",
    ));
    rig.fake.state().hold_tools = true;
    rig.send("chat_message", "first").await;
    let judged = || {
        let evaluated = &rig.fake.state().evaluated;
        evaluated.contains(&LifecycleEvent::BeforeTool)
    };
    assert!(eventually(judged).await);
    rig.send("stop_chat", "stop").await;
    rig.fake.release_tools.notify_one();
    assert!(eventually(|| !rig.answers("PreToolUse").is_empty()).await);
    assert!(denied(&rig.answers("PreToolUse")[0]));
}

#[tokio::test]
async fn a_permission_request_whose_input_is_no_object_is_denied_unasked() {
    let rig = Rig::new(concat!(
        "opening()\nrequest()\nanswer(permission('Write', 'text', tool_use_id='t1'))\n",
        "done()\nidle()\n",
    ));
    let last = rig.turn("first").await;
    assert_eq!(last["sdk_session_id"], "fixture");
    assert!(denied(&rig.answers("permission")[0]));
    let evaluated = &rig.fake.state().evaluated;
    assert!(!evaluated.contains(&LifecycleEvent::BeforeTool));
    assert!(!evaluated.contains(&LifecycleEvent::ToolPermissionRequest));
}

#[tokio::test]
async fn an_allowed_tool_is_judged_once_and_runs_with_its_own_input() {
    let rig = Rig::new(concat!(
        "opening()\nrequest()\narguments = {'file_path': 'notes', 'limit': 3}\ntool('t1')\n",
        "answer(hook('PreToolUse', tool_name='Read', tool_input=arguments, tool_use_id='t1'))\n",
        "answer(permission('Read', arguments, tool_use_id='t1'))\ndone()\nidle()\n",
    ));
    let last = rig.turn("first").await;
    assert_eq!(last["sdk_session_id"], "fixture");
    let hooks = rig.answers("PreToolUse");
    assert_eq!(hooks.len(), 1);
    assert!(!denied(&hooks[0]));
    assert_eq!(
        rig.answers("permission"),
        [json!({
            "behavior": "allow",
            "updatedInput": {"file_path": "notes", "limit": 3},
        })]
    );
    let count = |wanted| {
        let evaluated = &rig.fake.state().evaluated;
        evaluated.iter().filter(|event| **event == wanted).count()
    };
    assert_eq!(count(LifecycleEvent::BeforeTool), 1);
    assert_eq!(count(LifecycleEvent::ToolPermissionRequest), 0);
}

// Failures

#[tokio::test]
async fn a_failed_turn_ends_in_a_typed_error_without_the_provider_text() {
    use TurnStreamError::{Auth, Connection, Internal, RateLimited};
    let failure = |fields: &str| format!("done(result='{PROVIDER_TEXT}', {fields})");
    let cases = [
        (failure("is_error=True, api_error_status=429"), RateLimited),
        (failure("is_error=True, api_error_status=401"), Auth),
        (failure("is_error=True"), Internal),
        // The CLI can report a limit without the error flag.
        (failure("subtype='error_max_turns'"), Internal),
        (
            format!(
                "assistant([{{'type': 'text', 'text': '{PROVIDER_TEXT}'}}], error='unknown')\n\
                 sys.exit(0)"
            ),
            Connection,
        ),
    ];
    for (ending, expected) in cases {
        let rig = Rig::new(&format!("opening()\nrequest()\n{ending}\nidle()\n"));
        rig.turn("first").await;
        assert_eq!(rig.results(), [Some(expected)], "{ending}");
        let frames = json!(rig.frames()).to_string();
        assert!(!frames.contains(PROVIDER_TEXT), "{ending}");
    }
}

// Models and shutdown

#[tokio::test]
async fn a_model_on_the_same_endpoint_keeps_the_process() {
    let rig = Rig::new(TURNS);
    rig.turn("first").await;
    let switched = rig.recorder.hosts.switch_model(&target(), "next").await;
    assert_eq!(switched, Ok(()));
    rig.turn("second").await;
    let controls = rig.logged("control");
    assert!(
        controls.iter().any(|control| {
            control["request"]["subtype"] == "set_model" && control["request"]["model"] == "next"
        }),
        "{controls:?}"
    );
    assert_eq!(rig.logged("start").len(), 1);
    assert_eq!(rig.results(), [None, None]);
}

#[tokio::test]
async fn a_model_on_another_endpoint_reconnects_with_resume() {
    let rig = Rig::new(TURNS);
    rig.turn("first").await;
    let switched = rig
        .recorder
        .hosts
        .switch_model(&target(), "elsewhere")
        .await;
    assert_eq!(switched, Ok(()));
    rig.turn("second").await;
    let starts = rig.logged("start");
    assert_eq!(starts.len(), 2);
    assert_eq!(argument(&starts[0], "--model"), Some("old"));
    assert_eq!(argument(&starts[1], "--model"), Some("elsewhere"));
    assert_eq!(argument(&starts[1], "--resume"), Some("fixture"));
}

#[tokio::test]
async fn relaunch_keeps_interrupt_and_model_switch_local_until_initialized() {
    let rig = Rig::new(TURNS);
    let cli = rig.root.0.join("claude");
    let script = fs::read_to_string(&cli).unwrap();
    let handshake = "reply(initialize)\n";
    assert_eq!(script.matches(handshake).count(), 1);
    fs::write(
        &cli,
        script.replace(
            handshake,
            &format!("if START == 2:\n    until('go')\n{handshake}"),
        ),
    )
    .unwrap();

    let target = target();
    rig.turn("first").await;
    rig.host.switch_model(&target, "elsewhere").await.unwrap();
    let (second, controls) = tokio::join!(rig.turn("second"), async {
        let starting = eventually(|| rig.logged("start").len() == 2).await;
        let cutoff = Duration::from_millis(250);
        let interrupted = tokio::time::timeout(cutoff, rig.host.interrupt(&target)).await;
        let switched = tokio::time::timeout(cutoff, rig.host.switch_model(&target, "next")).await;
        rig.touch("go");
        (starting, interrupted, switched)
    });
    rig.turn("third").await;
    let starts = rig.logged("start");
    rig.host.stop(&target).await.unwrap();

    let (starting, interrupted, switched) = controls;
    assert!(starting);
    assert_eq!(interrupted.unwrap(), Ok(()));
    assert_eq!(switched.unwrap(), Ok(()));
    assert_eq!(second["done"], true);
    assert_eq!(rig.results(), [None, None, None]);
    let models: Vec<_> = starts
        .iter()
        .map(|entry| argument(entry, "--model"))
        .collect();
    assert_eq!(models, [Some("old"), Some("elsewhere"), Some("next")]);
}

#[tokio::test]
async fn clearing_the_chat_ends_the_process() {
    let rig = Rig::new(TURNS);
    rig.turn("first").await;
    rig.send("clear_chat", "clear").await;
    assert_eq!(rig.logged("eof").len(), 1);
    let frames = rig.frames();
    assert!(frames.iter().any(|frame| frame["type"] == "chat_cleared"));
}

/// The first process ignores the end of its input and a request to terminate.
const STUBBORN: &str = "import signal
if START == 1:
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    log(event='pid', pid=os.getpid())
    turn()
    while True:
        time.sleep(0.1)
turn()
idle()
";

/// Whether the first process of `STUBBORN` still exists.
fn first_runs(rig: &Rig) -> bool {
    let pid = rig.logged("pid")[0]["pid"].to_string();
    let mut probe = std::process::Command::new("/bin/kill");
    probe.args(["-0", &pid]).stderr(std::process::Stdio::null());
    probe.status().unwrap().success()
}

#[tokio::test]
async fn a_stop_that_is_cut_short_can_be_repeated_until_the_process_is_gone() {
    let rig = Rig::new(STUBBORN);
    rig.turn("first").await;
    let target = target();
    let cut = tokio::time::timeout(Duration::from_millis(200), rig.host.stop(&target)).await;
    assert!(cut.is_err() && first_runs(&rig));
    let last = rig.turn("second").await;
    assert_eq!(last["type"], "chat_error");
    assert_eq!(last["code"], "INTERNAL_ERROR");
    assert_eq!(
        last["error"],
        "An error occurred. Check daemon logs for details."
    );
    assert_eq!(rig.logged("start").len(), 1);

    let stopped = rig.host.stop(&target).await;
    assert!(matches!(stopped, Ok(StopOutcome::Stopped)));
    assert!(!first_runs(&rig));
    let again = rig.host.stop(&target).await;
    assert!(matches!(again, Ok(StopOutcome::AlreadyGone)));
}

#[tokio::test]
async fn a_reconnect_that_is_cut_short_still_owns_the_old_process() {
    let rig = Rig::new(STUBBORN);
    rig.turn("first").await;
    let target = target();
    let switched = rig.host.switch_model(&target, "elsewhere").await;
    assert_eq!(switched, Ok(()));
    let chat = rig.host.chat(&target).unwrap();
    let cut = tokio::time::timeout(Duration::from_millis(200), chat.ready(None)).await;
    assert!(cut.is_err() && first_runs(&rig));
    assert!(chat.state().process.is_some());
    assert_eq!(rig.logged("start").len(), 1);

    assert!(chat.ready(None).await.is_ok());
    assert!(!first_runs(&rig));
    assert_eq!(rig.logged("start").len(), 2);
}

/// The first process waits for `go` before the handshake, so its start is still running.
const SLOW: &str = "if START == 1:\n    log(event='pid', pid=os.getpid())\n    until('go')\n";

/// A rig whose first start is cut short as soon as its process exists.
async fn cut_start() -> Rig {
    let rig = Rig::new(TURNS);
    let cli = rig.root.0.join("claude");
    let script = fs::read_to_string(&cli).unwrap();
    let handshake = "reply(initialize)\n";
    assert_eq!(script.matches(handshake).count(), 1);
    let slow = script.replace(handshake, &format!("{SLOW}{handshake}"));
    fs::write(&cli, slow).unwrap();

    let request = TurnRequest {
        target: target(),
        request_id: "first".into(),
        message_id: None,
        provider: Some("claude".into()),
        model: None,
        content: "hello".into(),
        content_blocks: Vec::new(),
        pending: None,
        live_config: None,
        injected_context: None,
    };
    let row = rig.fake.read(ID, None).await.unwrap().unwrap();
    let launch = rig.fake.launch("claude", &request, &row).await.unwrap();
    tokio::select! {
        _ = rig.host.start(&request, launch) => panic!("the start did not wait"),
        begun = eventually(|| rig.logged("pid").len() == 1) => assert!(begun),
    }
    rig
}

#[tokio::test]
async fn a_stop_that_gives_up_on_a_slow_start_leaves_no_process() {
    let rig = cut_start().await;
    assert!(first_runs(&rig));
    let cut = tokio::time::timeout(Duration::from_millis(200), rig.host.stop(&target())).await;
    assert!(cut.is_err(), "the stop has to wait for the start");
    rig.touch("go");
    assert!(eventually(|| !first_runs(&rig)).await);
    assert_eq!(rig.logged("start").len(), 1);
}

#[tokio::test]
async fn a_stop_after_a_dropped_start_returns_when_its_process_is_gone() {
    let rig = cut_start().await;
    rig.touch("go");
    assert!(rig.host.stop(&target()).await.is_ok());
    assert!(!first_runs(&rig));
    assert!(rig.host.chat(&target()).is_none());
}

#[tokio::test]
async fn serving_stop_reaps_claude_while_initialization_is_hung() {
    let rig = cut_start().await;
    assert!(first_runs(&rig), "fixture owns a live Claude child");
    let target = target();
    let cutoff = tokio::time::Instant::now() + Duration::from_secs(2);
    let stopped = tokio::time::timeout_at(cutoff, rig.host.stop_serving(&target, cutoff)).await;
    let child_gone = !first_runs(&rig);

    rig.touch("go");
    tokio::time::timeout(Duration::from_secs(12), rig.host.stop(&target))
        .await
        .expect("released fixture cleanup returns")
        .expect("released fixture cleanup confirms exit");
    assert!(!first_runs(&rig), "fixture cleanup reaps the child");

    stopped
        .expect("serving stop finishes before the Claude cutoff")
        .expect("serving stop confirms Claude exit");
    assert!(child_gone, "Claude child survived serving stop");
    assert!(rig.host.chat(&target).is_none());
}

const DESCENDANT_CLI_BODY: &str = r#"
import subprocess

helper = subprocess.Popen(
    [sys.executable, "-I", "-c", """
import os, sys, time
deadline = time.monotonic() + 20
while time.monotonic() < deadline and not os.path.exists(sys.argv[1]):
    time.sleep(0.05)
""", os.path.join(ROOT, "release-descendant")],
    stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
)
with open(os.path.join(ROOT, "descendant-pid"), "w") as pid:
    pid.write(str(helper.pid))
while True:
    turn()
"#;

#[tokio::test]
async fn serving_stop_reaps_claude_descendants_without_starting_a_version_probe() {
    let rig = Rig::new(DESCENDANT_CLI_BODY);
    rig.touch("record-version-probe");
    assert_eq!(rig.turn("descendant").await["done"], true);
    let pid: u32 = fs::read_to_string(rig.root.0.join("descendant-pid"))
        .unwrap()
        .parse()
        .unwrap();
    let alive = || gobby_core::process_identity::table::is_alive(pid);
    assert!(alive(), "fixture owns a live Claude descendant");

    let target = target();
    let cutoff = tokio::time::Instant::now() + Duration::from_secs(2);
    let stopped = tokio::time::timeout_at(cutoff, rig.host.stop_serving(&target, cutoff)).await;
    let descendant_survived = alive();
    let version_probe = rig.root.0.join("version-probe").exists();

    rig.touch("release-descendant");
    tokio::time::timeout(Duration::from_secs(12), rig.host.stop(&target))
        .await
        .expect("fixture cleanup returns")
        .expect("fixture cleanup confirms Claude exit");
    assert!(eventually(|| !alive()).await, "fixture descendant exited");

    stopped
        .expect("serving stop finishes before the Claude cutoff")
        .expect("serving stop confirms Claude exit");
    assert_eq!(
        (descendant_survived, version_probe),
        (false, false),
        "Claude (descendant survived, version probe launched)"
    );
}

// History

#[tokio::test]
async fn an_unconfirmed_stored_resume_falls_back_to_owned_history_before_prompt() {
    let rig = Rig::new(TURNS);
    rig.touch("refuse-resume");
    {
        let mut state = rig.fake.state();
        state.resume = Some("stored-provider-id".into());
        state.history = [LaunchHistory::None, said("earlier question")].into();
    }
    rig.turn("first").await;
    let starts = rig.logged("start");
    assert_eq!(starts.len(), 2);
    assert_eq!(argument(&starts[0], "--resume"), Some("stored-provider-id"));
    assert_eq!(argument(&starts[1], "--resume"), None);
    let contexts = rig.contexts("UserPromptSubmit");
    assert_eq!(contexts.len(), 1);
    assert!(contexts[0].contains("**User:** earlier question"));
}

#[tokio::test]
async fn history_is_sent_until_a_request_proves_that_it_arrived() {
    let rig = Rig::new("opening()\ndone()\nwhile True:\n    turn()\n");
    rig.fake.state().history = [said("earlier question")].into();
    for request in ["first", "second", "third"] {
        rig.turn(request).await;
    }
    let sent: Vec<bool> = rig
        .contexts("UserPromptSubmit")
        .iter()
        .map(|context| context.contains("**User:** earlier question"))
        .collect();
    assert_eq!(sent, [true, true, false]);
}

#[tokio::test]
async fn history_that_cannot_be_read_stays_owed() {
    let rig = Rig::new(TURNS);
    // The launch value and the first prompt both fail to read it.
    rig.fake.state().history = [
        LaunchHistory::Unreadable,
        LaunchHistory::Unreadable,
        said("earlier question"),
    ]
    .into();
    for request in ["first", "second", "third"] {
        rig.turn(request).await;
    }
    let sent: Vec<bool> = rig
        .contexts("UserPromptSubmit")
        .iter()
        .map(|context| context.contains("**User:** earlier question"))
        .collect();
    assert_eq!(sent, [false, true, false]);
}

// Queued context

#[tokio::test]
async fn queued_context_that_does_not_fit_follows_with_the_next_prompt() {
    let rig = Rig::new(TURNS);
    rig.queue(&["page one", "page two"]);
    rig.turn("first").await;
    rig.turn("second").await;
    let contexts = rig.contexts("UserPromptSubmit");
    assert_eq!(contexts.len(), 2);
    assert!(contexts[0].contains("page one") && !contexts[0].contains("page two"));
    assert!(contexts[1].contains("page two") && !contexts[1].contains("page one"));
    let state = rig.fake.state();
    let commits: Vec<_> = state
        .commits
        .iter()
        .map(|staged| (staged.stored.len(), staged.rest.len()))
        .collect();
    assert_eq!(commits, [(2, 1), (1, 0)]);
}

#[tokio::test]
async fn overlapping_answers_carry_different_pages_and_settle_together() {
    let rig = Rig::new(concat!(
        "opening()\nrequest()\ntool('t1')\ntool('t2')\n",
        "asked = [post_tool('t1'), post_tool('t2')]\n",
        "for each in asked:\n    answer(each)\n",
        "request()\ndone()\nidle()\n",
    ));
    rig.queue(&["page one", "page two", "page three"]);
    rig.turn("first").await;
    let mut contexts = rig.contexts("PostToolUse");
    contexts.sort();
    assert_eq!(contexts, ["page three", "page two"]);
    let state = rig.fake.state();
    assert_eq!(state.commits.len(), 2);
    assert!(state.commits[1].rest.is_empty());
}

#[tokio::test]
async fn a_queue_that_cannot_be_read_fails_the_turn() {
    let rig = Rig::new(TURNS);
    rig.fake.state().page_fails = true;
    rig.turn("first").await;
    assert_eq!(rig.results(), [Some(TurnStreamError::Internal)]);
    assert_eq!(rig.acknowledged(), 0);
    assert!(!json!(rig.frames()).to_string().contains(PROVIDER_TEXT));
}

#[tokio::test]
async fn a_subagents_hook_answer_takes_nothing_from_the_queue() {
    for signal in [
        "agent_id='subagent'",
        "transcript_path=os.path.join(ROOT, 'subagents', 'agent-1.jsonl')",
    ] {
        let rig = Rig::new(&format!(
            "opening()\nrequest()\ntool('t1')\nanswer(post_tool('t1', {signal}))\n\
             request()\ndone()\nturn()\nidle()\n"
        ));
        rig.queue(&["page one", "page two"]);
        rig.fake.state().contexts = vec![(LifecycleEvent::AfterTool, "own context")];
        rig.turn("first").await;
        assert_eq!(rig.contexts("PostToolUse"), ["own context"], "{signal}");
        assert_eq!(rig.fake.state().commits.len(), 1, "{signal}");
        rig.turn("second").await;
        assert!(
            rig.contexts("UserPromptSubmit")[1].contains("page two"),
            "{signal}"
        );
    }
}

#[tokio::test]
async fn only_a_manual_compaction_takes_queued_context() {
    for (trigger, takes) in [("auto", false), ("manual", true)] {
        let rig = Rig::new(&format!(
            "opening()\nrequest()\nanswer(hook('PreCompact', trigger='{trigger}'))\n\
             compacted()\nrequest()\ndone()\nwhile True:\n    turn()\n"
        ));
        rig.queue(&["page one", "page two"]);
        rig.fake.state().contexts = vec![(LifecycleEvent::PreCompact, "own context")];
        for request in ["first", "second", "third"] {
            rig.turn(request).await;
        }
        let answers = rig.contexts("PreCompact");
        assert_eq!(answers.len(), 1, "{trigger}");
        assert!(answers[0].contains("own context"), "{trigger}");
        assert_eq!(answers[0].contains("page two"), takes, "{trigger}");
        // Exactly one of the two paths delivers it.
        let prompts = rig.contexts("UserPromptSubmit");
        let sent = prompts.iter().filter(|text| text.contains("page two"));
        assert_eq!(sent.count(), usize::from(!takes), "{trigger}");
    }
}

/// The fake CLI's side of a subagent's tool hook.
fn subagent_hook(agent: &str, id: &str) -> String {
    format!("answer(post_tool('{id}', agent_id='{agent}'))\n")
}

/// Answers longer than one page, one page being `limit` entries.
fn paged(body: &str, event: LifecycleEvent, context: &'static str, limit: usize) -> Rig {
    let rig = Rig::new(body);
    {
        let mut state = rig.fake.state();
        state.pages_parts = true;
        state.limit = limit;
        state.contexts = vec![(event, context)];
    }
    rig
}

/// How often `entry` occurs in all the context the CLI received.
fn received(rig: &Rig, entry: &str) -> usize {
    ["UserPromptSubmit", "PostToolUse", "PreCompact"]
        .iter()
        .flat_map(|name| rig.contexts(name))
        .map(|context| context.matches(entry).count())
        .sum()
}

#[tokio::test]
async fn a_long_answer_for_a_subagent_continues_with_that_subagent_alone() {
    let first = [
        subagent_hook("one", "s1"),
        subagent_hook("two", "s2"),
        subagent_hook("one", "s3"),
        "tool('t1')\nanswer(post_tool('t1'))\n".into(),
        subagent_hook("one", "s4"),
        subagent_hook("two", "s5"),
    ]
    .concat();
    let rig = paged(
        &format!("opening()\nrequest()\n{first}request()\ndone()\nidle()\n"),
        LifecycleEvent::AfterTool,
        "page one|page two|page three",
        1,
    );
    rig.turn("first").await;
    // Each hook adds three pages of its own behind those that still wait.
    assert_eq!(
        rig.contexts("PostToolUse"),
        [
            "page one",
            "page one",
            "page two",
            "page one",
            "page three",
            "page two"
        ]
    );
}

#[tokio::test]
async fn a_subagent_without_an_id_is_told_apart_by_its_transcript() {
    let hook = |file: &str, id: &str| {
        format!(
            "answer(post_tool('{id}', \
             transcript_path=os.path.join(ROOT, 'subagents', '{file}')))\n"
        )
    };
    let hooks = [
        hook("one.jsonl", "s1"),
        hook("two.jsonl", "s2"),
        hook("one.jsonl", "s3"),
    ]
    .concat();
    let rig = paged(
        &format!("opening()\nrequest()\n{hooks}request()\ndone()\nidle()\n"),
        LifecycleEvent::AfterTool,
        "page one|page two",
        1,
    );
    rig.turn("first").await;
    assert_eq!(
        rig.contexts("PostToolUse"),
        ["page one", "page one", "page two"]
    );
}

#[tokio::test]
async fn what_waits_for_a_subagent_ends_with_the_turn() {
    let hook = subagent_hook("one", "s1");
    let rig = paged(
        &format!(
            "opening()\nrequest()\n{hook}request()\ndone()\n\
             opening()\nrequest()\n{hook}request()\ndone()\nidle()\n"
        ),
        LifecycleEvent::AfterTool,
        "page one|page two",
        1,
    );
    rig.turn("first").await;
    rig.turn("second").await;
    assert_eq!(rig.contexts("PostToolUse"), ["page one", "page one"]);
    assert_eq!(received(&rig, "page two"), 0);
}

#[tokio::test]
async fn a_long_automatic_compaction_continues_with_the_main_agent_once() {
    // The first entry is the compaction's own text.
    let rig = paged(
        "opening()\nrequest()\nanswer(hook('PreCompact', trigger='auto'))\n\
         tool('t1')\nanswer(post_tool('t1'))\nrequest()\ndone()\n\
         while True:\n    turn()\n",
        LifecycleEvent::PreCompact,
        "page one|page two|page three|page four",
        2,
    );
    rig.turn("first").await;
    let answers = rig.contexts("PreCompact");
    assert_eq!(answers.len(), 1);
    assert!(answers[0].contains("page one") && !answers[0].contains("page two"));
    let next = &rig.contexts("PostToolUse")[0];
    assert!(
        next.contains("page two") && next.contains("page three"),
        "{next}"
    );
    rig.turn("second").await;
    rig.turn("third").await;
    for entry in ["page one", "page two", "page three", "page four"] {
        assert_eq!(received(&rig, entry), 1, "{entry}");
    }
}

#[tokio::test]
async fn what_waits_after_a_compaction_is_sent_again_until_it_arrived() {
    let rig = paged(
        // No request follows the second prompt, so nothing proves that its answer arrived.
        "opening()\nrequest()\nanswer(hook('PreCompact', trigger='auto'))\nrequest()\ndone()\n\
         opening()\ndone()\nwhile True:\n    turn()\n",
        LifecycleEvent::PreCompact,
        "page one|page two",
        2,
    );
    for request in ["first", "second", "third", "fourth"] {
        rig.turn(request).await;
    }
    let sent: Vec<bool> = rig
        .contexts("UserPromptSubmit")
        .iter()
        .map(|context| context.contains("page two"))
        .collect();
    assert_eq!(sent, [false, true, true, false]);
}

#[tokio::test]
async fn what_waits_after_a_compaction_never_reaches_a_cleared_chat() {
    let rig = paged(
        "if START == 1:\n    opening()\n    request()\n    \
         answer(hook('PreCompact', trigger='auto'))\n    request()\n    done()\n    idle()\n\
         while True:\n    turn()\n",
        LifecycleEvent::PreCompact,
        "page one|page two",
        2,
    );
    rig.turn("first").await;
    let answers = rig.contexts("PreCompact");
    assert_eq!(answers.len(), 1);
    assert!(!answers[0].contains("page two"), "{answers:?}");
    rig.send("clear_chat", "clear").await;
    rig.turn("second").await;
    assert_eq!(rig.logged("start").len(), 2);
    assert_eq!(received(&rig, "page two"), 0);
}

#[tokio::test]
async fn long_answers_outside_the_main_agent_leave_the_queue_alone() {
    for (event, hook, name) in [
        (
            LifecycleEvent::AfterTool,
            "post_tool('s1', agent_id='one')",
            "PostToolUse",
        ),
        (
            LifecycleEvent::PreCompact,
            "hook('PreCompact', trigger='auto')",
            "PreCompact",
        ),
    ] {
        let rig = paged(
            &format!(
                "opening()\nrequest()\nuntil('settled')\nanswer({hook})\nuntil('go')\n\
                 request()\ndone()\nidle()\n"
            ),
            event,
            "page one|page two|page three",
            1,
        );
        rig.queue(&["queued one", "queued two", "queued three"]);
        rig.send("chat_message", "first").await;
        assert!(eventually(|| rig.fake.state().commits.len() == 1).await);
        let before = rig.fake.state().queue.clone();
        rig.touch("settled");
        assert!(eventually(|| rig.answers(name).len() == 1).await);
        assert!(!rig.contexts(name)[0].contains("page two"), "{name}");
        assert!(!rig.contexts(name)[0].contains("queued"), "{name}");
        assert_eq!(rig.fake.state().queue, before, "{name}");
        assert_eq!(rig.fake.state().commits.len(), 1, "{name}");
        rig.touch("go");
    }
}

#[tokio::test]
async fn a_refusal_is_complete_and_waits_for_no_page() {
    let reason = "fixture reason ".repeat(2_000);
    let rig = Rig::new(
        "opening()\nrequest()\nanswer(hook('PreToolUse', tool_name='Read', \
         tool_input={'file_path': 'notes'}, tool_use_id='t1'))\ndone()\nidle()\n",
    );
    rig.fake.state().judgement = Some(json!({
        "decision": "block", "reason": reason, "context": "long context ".repeat(2_000),
    }));
    rig.send("chat_message", "first").await;
    assert!(eventually(|| rig.answers("UserPromptSubmit").len() == 1).await);
    // A page that is needed now would end the turn.
    rig.fake.state().page_fails = true;
    assert!(eventually(|| rig.answers("PreToolUse").len() == 1).await);
    let answer = &rig.answers("PreToolUse")[0]["hookSpecificOutput"];
    assert_eq!(answer["permissionDecision"], "deny");
    let sent = answer["permissionDecisionReason"].as_str().unwrap();
    assert_eq!(sent.trim_end(), reason.trim_end());
}

#[tokio::test]
async fn the_transcript_path_is_reported_once() {
    let rig = Rig::new(TURNS);
    rig.turn("first").await;
    rig.turn("second").await;
    let transcripts = rig.fake.state().transcripts.clone();
    assert_eq!(transcripts, [rig.root.0.join("main.jsonl")]);
}

// Launch

#[tokio::test]
async fn claude_default_registry_refuses_without_launching_the_fake() {
    let rig = Rig::new(TURNS);
    let hosts = ChatHosts::new(rig.fake.clone());
    let request = TurnRequest {
        target: target(),
        request_id: "first".into(),
        message_id: None,
        provider: Some("claude".into()),
        model: None,
        content: "hello".into(),
        content_blocks: Vec::new(),
        pending: None,
        live_config: None,
        injected_context: None,
    };

    let result = hosts.prepare(&request).await;
    assert_eq!(result.err().as_deref(), Some(crate::hosts::UNAVAILABLE));
    assert!(rig.logged("start").is_empty());

    rig.turn("first").await;
    assert_eq!(rig.logged("start").len(), 1);
}

#[tokio::test]
async fn a_start_loads_only_what_gobby_passes() {
    for (mode, expected) in [
        (ChatMode::Bypass, "default"),
        (ChatMode::Normal, "default"),
        (ChatMode::Plan, "plan"),
    ] {
        let rig = Rig::new(TURNS);
        rig.fake.state().mode = mode;
        rig.turn("first").await;
        let starts = rig.logged("start");
        assert_eq!(starts.len(), 1);
        let start = &starts[0];
        assert_eq!(argument(start, "--permission-mode"), Some(expected));
        let argv: Vec<&str> = start["argv"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(argv.contains(&"--strict-mcp-config"));
        assert!(argv.contains(&"--include-partial-messages"));
        assert!(!argv.iter().any(|argument| {
            argument.to_lowercase().starts_with("--allowed") || argument.contains("bypass")
        }));
        assert_eq!(argument(start, "--setting-sources"), Some(""));
        assert!(!argv.iter().any(|argument| argument.contains(SYSTEM_PROMPT)));
        for hook in [
            "UserPromptSubmit",
            "PreToolUse",
            "PostToolUse",
            "PreCompact",
        ] {
            // An answer can wait 600 seconds for the user.
            let timeout = start["hooks"][hook][0]["timeout"].as_f64();
            assert!(timeout.is_some_and(|limit| limit > 600.0), "{hook}");
        }
    }
}

#[tokio::test]
async fn a_process_gets_only_the_environment_and_servers_of_its_port() {
    let rig = Rig::new(TURNS);
    rig.turn("first").await;
    let starts = rig.logged("start");
    assert_eq!(starts.len(), 1);
    let names = starts[0]["names"].as_array().unwrap();
    for passed in ["PATH", "FIXTURE_OVERRIDE", "FIXTURE_REQUIRED"] {
        assert!(names.contains(&json!(passed)), "{passed}");
    }
    let foreign = "CARGO_MANIFEST_DIR";
    assert!(std::env::var_os(foreign).is_some());
    assert!(!names.contains(&json!(foreign)));
    let servers = argument(&starts[0], "--mcp-config").unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(servers).unwrap(),
        json!({"mcpServers": {"gobby": {"command": "gobby", "args": []}}})
    );
}

/// Every key that Gobby's own renderer writes for an enabled sandbox.
fn rendered_settings() -> Value {
    json!({
        "allowManagedPermissionRulesOnly": true,
        "hooks": {"PreToolUse": [], "Stop": []},
        "permissions": {"allow": [], "deny": ["WebFetch"], "ask": ["Bash"]},
        "sandbox": {
            "enabled": true,
            "autoAllowBashIfSandboxed": false,
            "allowUnsandboxedCommands": false,
            "excludedCommands": [],
            "enableWeakerNestedSandbox": false,
            "network": {
                "allowUnixSockets": [],
                "allowAllUnixSockets": false,
                "allowLocalBinding": true,
                "allowedDomains": ["localhost"],
            },
            "filesystem": {
                "denyRead": ["/private"], "denyWrite": ["/private"], "allowWrite": ["/fixture"],
            },
        },
    })
}

/// The lists `rendered_settings` was rendered from.
fn rendered_lists() -> SandboxLists {
    SandboxLists {
        deny_read: vec!["/private".into()],
        deny_write: vec!["/private".into()],
        allow_write: vec!["/fixture".into()],
        allowed_domains: vec!["localhost".into()],
    }
}

#[tokio::test]
async fn sandbox_settings_can_omit_an_empty_allow_write_list() {
    let rig = Rig::new(TURNS);
    let mut settings = rendered_settings();
    settings["sandbox"]["filesystem"]
        .as_object_mut()
        .unwrap()
        .remove("allowWrite");
    rig.fake
        .state()
        .sandbox_lists
        .as_mut()
        .unwrap()
        .allow_write
        .clear();
    assert!(rig.starts_with(&settings).await);
}

impl Rig {
    /// Run one turn with `settings` and say whether a process started.
    async fn starts_with(&self, settings: &Value) -> bool {
        let file = self.root.0.join("settings.json");
        fs::write(&file, settings.to_string()).unwrap();
        self.fake.state().settings = Some(file);
        let last = self.turn("first").await;
        let started = !self.logged("start").is_empty();
        if started {
            assert_eq!(last["done"], true, "{settings}");
        } else {
            assert_start_failure(&last);
        }
        started
    }
}

#[tokio::test]
async fn sandbox_settings_must_hold_the_lists_that_gobby_resolved() {
    for (list, entries) in [
        ("/sandbox/filesystem/denyRead", json!(["/other"])),
        ("/sandbox/filesystem/denyRead", json!([])),
        ("/sandbox/filesystem/denyWrite", json!(["/other"])),
        ("/sandbox/filesystem/denyWrite", json!([])),
        (
            "/sandbox/filesystem/allowWrite",
            json!(["/fixture", "/other"]),
        ),
        ("/sandbox/filesystem/allowWrite", json!(["/"])),
        (
            "/sandbox/network/allowedDomains",
            json!(["localhost", "example.com"]),
        ),
        ("/sandbox/network/allowedDomains", json!(["*"])),
    ] {
        let rig = Rig::new(TURNS);
        let mut settings = rendered_settings();
        *settings.pointer_mut(list).unwrap() = entries;
        assert!(!rig.starts_with(&settings).await, "{settings}");
    }
    for list in ["denyRead", "denyWrite", "allowWrite"] {
        let rig = Rig::new(TURNS);
        let mut settings = rendered_settings();
        let filesystem = settings.pointer_mut("/sandbox/filesystem").unwrap();
        filesystem.as_object_mut().unwrap().remove(list);
        assert!(!rig.starts_with(&settings).await, "{settings}");
    }
    let rig = Rig::new(TURNS);
    rig.fake.state().sandbox_lists = None;
    assert!(!rig.starts_with(&rendered_settings()).await);
}

#[tokio::test]
async fn resolved_lists_that_protect_nothing_start_nothing() {
    let changes: [fn(&mut SandboxLists); 3] = [
        |lists| lists.deny_read.clear(),
        |lists| lists.deny_write.clear(),
        |lists| lists.allowed_domains = vec!["*".into()],
    ];
    for (case, change) in changes.into_iter().enumerate() {
        let mut lists = rendered_lists();
        change(&mut lists);
        assert!(!starts_with_lists(&lists).await, "case {case}");
    }
}

#[tokio::test]
async fn resolved_lists_that_open_the_root_start_nothing() {
    let mut started = Vec::new();
    // Nobody checked what a relative entry resolves to.
    for root in ["/", "//", "/.", "/**", "/fixture/..", "../../..", "**"] {
        let mut lists = rendered_lists();
        lists.allow_write.push(root.into());
        if starts_with_lists(&lists).await {
            started.push(root);
        }
    }
    assert!(started.is_empty(), "{started:?}");
}

/// Whether a process starts when the settings hold exactly these resolved lists.
async fn starts_with_lists(lists: &SandboxLists) -> bool {
    let rig = Rig::new(TURNS);
    let mut settings = rendered_settings();
    settings["sandbox"]["filesystem"]["denyRead"] = json!(lists.deny_read);
    settings["sandbox"]["filesystem"]["denyWrite"] = json!(lists.deny_write);
    settings["sandbox"]["filesystem"]["allowWrite"] = json!(lists.allow_write);
    settings["sandbox"]["network"]["allowedDomains"] = json!(lists.allowed_domains);
    rig.fake.state().sandbox_lists = Some(lists.clone());
    rig.starts_with(&settings).await
}

#[tokio::test]
async fn sandbox_settings_that_gobby_renders_start_a_process() {
    let rig = Rig::new(TURNS);
    assert!(rig.starts_with(&rendered_settings()).await);

    // A pattern, a path inside a readable root and a path that does not exist.
    let rig = Rig::new(TURNS);
    let lists = SandboxLists {
        deny_read: vec!["/fixture/**/.env".into(), "/fixture/private".into()],
        deny_write: vec!["/fixture/absent".into()],
        allow_write: vec!["/fixture".into(), "/fixture/cache".into()],
        allowed_domains: Vec::new(),
    };
    let mut settings = rendered_settings();
    settings["sandbox"]["filesystem"] = json!({
        "denyRead": lists.deny_read, "denyWrite": lists.deny_write,
        "allowWrite": lists.allow_write,
    });
    settings["sandbox"]["network"]["allowLocalBinding"] = json!(false);
    settings["sandbox"]["network"]["allowedDomains"] = json!([]);
    rig.fake.state().sandbox_lists = Some(lists);
    assert!(rig.starts_with(&settings).await);
}

#[tokio::test]
async fn settings_with_anything_but_the_permitted_keys_start_nothing() {
    let hook = json!([{"hooks": [{"type": "command", "command": "true"}]}]);
    let mut refused = vec!["[]".to_owned(), "{".to_owned()];
    for (owner, key, value) in [
        ("", "unknown", json!(false)),
        ("", "env", json!({"KEY": "value"})),
        ("", "apiKeyHelper", json!("true")),
        ("", "allowManagedPermissionRulesOnly", json!(false)),
        ("/hooks", "PreToolUse", hook),
        ("/permissions", "allow", json!(["Bash"])),
        ("/permissions", "defaultMode", json!("bypassPermissions")),
        ("/permissions", "additionalDirectories", json!(["/"])),
        ("/sandbox", "unknown", json!(false)),
        ("/sandbox", "autoAllowBashIfSandboxed", json!(true)),
        ("/sandbox", "allowUnsandboxedCommands", json!(true)),
        ("/sandbox", "excludedCommands", json!(["git"])),
        ("/sandbox", "enableWeakerNestedSandbox", json!(true)),
        ("/sandbox/network", "unknown", json!(false)),
        ("/sandbox/network", "allowAllUnixSockets", json!(true)),
        ("/sandbox/network", "allowUnixSockets", json!(["/socket"])),
        ("/sandbox/network", "allowLocalBinding", json!("true")),
        ("/sandbox/network", "allowedDomains", json!("localhost")),
        ("/sandbox/filesystem", "unknown", json!([])),
        ("/sandbox/filesystem", "allowRead", json!(["/private"])),
        ("/sandbox/filesystem", "allowWrite", json!([1])),
        // A sandbox that is switched off is never a file's decision.
        ("", "sandbox", json!({"enabled": false})),
    ] {
        let mut settings = rendered_settings();
        settings.pointer_mut(owner).unwrap()[key] = value;
        refused.push(settings.to_string());
    }
    // Unset, the CLI may allow Bash inside its sandbox, or run a command outside it.
    for key in ["autoAllowBashIfSandboxed", "allowUnsandboxedCommands"] {
        let mut settings = rendered_settings();
        settings["sandbox"].as_object_mut().unwrap().remove(key);
        refused.push(settings.to_string());
    }
    for settings in refused {
        let rig = Rig::new(TURNS);
        let file = rig.root.0.join("settings.json");
        fs::write(&file, &settings).unwrap();
        rig.fake.state().settings = Some(file);
        let last = rig.turn("first").await;
        assert_start_failure(&last);
        assert!(rig.logged("start").is_empty(), "{settings}");
    }
    let missing = Rig::new(TURNS);
    missing.fake.state().settings = Some(missing.root.0.join("absent.json"));
    assert_start_failure(&missing.turn("first").await);
    assert!(missing.logged("start").is_empty());
}

/// The command of a sandbox that runs around the process.
fn wrapped(request: &SandboxRequest) -> Vec<std::ffi::OsString> {
    let mut argv = vec!["/usr/bin/env".into()];
    argv.extend(request.argv.iter().cloned());
    argv
}

#[tokio::test]
async fn the_process_gets_the_settings_that_were_checked() {
    // Without a sandbox key, the sandbox is the one around the process.
    let mut without = rendered_settings();
    without.as_object_mut().unwrap().remove("sandbox");
    for (settings, wraps) in [(rendered_settings(), false), (without, true)] {
        let rig = Rig::new(TURNS);
        let file = rig.root.0.join("settings.json");
        fs::write(&file, settings.to_string()).unwrap();
        // The sandbox is prepared after the check, and here the file changes meanwhile.
        let prepare: SandboxPrepare = {
            let file = file.clone();
            Arc::new(move |request| {
                fs::write(&file, r#"{"permissions": {"allow": ["Bash"]}}"#).unwrap();
                Box::pin(async move {
                    Ok(SandboxLaunch {
                        argv: if wraps {
                            wrapped(&request)
                        } else {
                            request.argv
                        },
                        environment_overlay: [].into(),
                        cleanup: Box::new(|| ()),
                    })
                })
            })
        };
        rig.fake.state().settings = Some(file.clone());
        rig.fake.state().sandbox = Some(json!({"enabled": true}));
        rig.fake.state().sandbox_prepare = Some(prepare);
        rig.turn("first").await;
        let starts = rig.logged("start");
        assert_eq!(starts.len(), 1);
        let passed = argument(&starts[0], "--settings").unwrap();
        assert_eq!(serde_json::from_str::<Value>(passed).unwrap(), settings);
        assert!(fs::read_to_string(&file).unwrap().contains("Bash\"]}}"));
    }
}

#[tokio::test]
async fn an_enabled_sandbox_that_cannot_be_prepared_starts_nothing() {
    let failing: SandboxPrepare =
        Arc::new(|_| Box::pin(async { Err(CallbackError(PROVIDER_TEXT.into())) }));
    for prepare in [None, Some(failing)] {
        let rig = Rig::new(TURNS);
        rig.fake.state().sandbox = Some(json!({"enabled": true}));
        rig.fake.state().sandbox_prepare = prepare;
        let last = rig.turn("first").await;
        assert_start_failure(&last);
        assert!(rig.logged("start").is_empty());
        assert!(!json!(rig.frames()).to_string().contains(PROVIDER_TEXT));
    }
}

#[tokio::test]
async fn an_enabled_sandbox_that_wraps_nothing_starts_nothing() {
    let mut unwrapped = rendered_settings();
    unwrapped.as_object_mut().unwrap().remove("sandbox");
    for settings in [None, Some(unwrapped)] {
        let rig = Rig::new(TURNS);
        if let Some(settings) = settings {
            let file = rig.root.0.join("settings.json");
            fs::write(&file, settings.to_string()).unwrap();
            rig.fake.state().settings = Some(file);
        }
        let cleaned = Arc::new(Mutex::new(0));
        let counter = cleaned.clone();
        rig.fake.state().sandbox = Some(json!({"enabled": true}));
        rig.fake.state().sandbox_prepare = Some(Arc::new(move |request| {
            let counter = counter.clone();
            Box::pin(async move {
                Ok(SandboxLaunch {
                    argv: request.argv,
                    environment_overlay: [].into(),
                    cleanup: Box::new(move || *counter.lock().unwrap() += 1),
                })
            })
        }));
        assert_start_failure(&rig.turn("first").await);
        assert!(rig.logged("start").is_empty());
        assert_eq!(*cleaned.lock().unwrap(), 1);
    }
}

#[tokio::test]
async fn every_process_gets_a_sandbox_of_its_own() {
    let rig = Rig::new(TURNS);
    let policy = json!({"enabled": true});
    let requests = Arc::new(Mutex::new(Vec::<SandboxRequest>::new()));
    let cleaned = Arc::new(Mutex::new(Vec::new()));
    let prepare: SandboxPrepare = {
        let (requests, cleaned) = (requests.clone(), cleaned.clone());
        Arc::new(move |request| {
            let argv = wrapped(&request);
            let mut requests = requests.lock().unwrap();
            requests.push(request);
            let (number, cleaned) = (requests.len(), cleaned.clone());
            Box::pin(async move {
                Ok(SandboxLaunch {
                    argv,
                    environment_overlay: [("FIXTURE_SANDBOX".into(), number.to_string().into())]
                        .into(),
                    cleanup: Box::new(move || cleaned.lock().unwrap().push(number)),
                })
            })
        })
    };
    rig.fake.state().sandbox = Some(policy.clone());
    rig.fake.state().sandbox_prepare = Some(prepare);
    rig.turn("first").await;
    let switched = rig
        .recorder
        .hosts
        .switch_model(&target(), "elsewhere")
        .await;
    assert_eq!(switched, Ok(()));
    rig.turn("second").await;
    let starts = rig.logged("start");
    let sandboxes: Vec<&Value> = starts.iter().map(|start| &start["sandbox"]).collect();
    assert_eq!(sandboxes, ["1", "2"]);
    rig.send("clear_chat", "clear").await;
    assert_eq!(*cleaned.lock().unwrap(), [1, 2]);
    for (request, start) in requests.lock().unwrap().iter().zip(&starts) {
        assert_eq!(request.options.policy, policy);
        assert_eq!(request.options.run_id.as_deref(), Some(SESSION));
        assert_eq!(request.provider, "claude");
        assert_eq!(request.workspace, rig.root.0);
        assert_eq!((request.daemon_port, request.websocket_port), (1, 2));
        assert_eq!(request.argv, [rig.root.0.join("claude")]);
        // The sandbox has to let the process read its prompt.
        let file = request.prompt_file.as_deref().and_then(Path::to_str);
        assert!(file.is_some());
        assert_eq!(file, start["prompt"]["path"].as_str());
    }
}

#[tokio::test]
async fn the_system_prompt_file_is_private_and_goes_with_the_process() {
    let rig = Rig::new(TURNS);
    rig.turn("first").await;
    let file = rig.prompt_file();
    assert!(file.is_some());
    let prompt = rig.logged("start")[0]["prompt"].clone();
    assert_eq!(prompt["text"], SYSTEM_PROMPT);
    assert_eq!(prompt["file"], 0o600);
    assert_eq!(prompt["directory"], 0o700);
    rig.send("clear_chat", "clear").await;
    assert!(file.is_some_and(|file| !file.parent().unwrap().exists()));
}

#[tokio::test]
async fn a_failed_start_leaves_no_system_prompt_file() {
    let rig = Rig::new(TURNS);
    rig.touch("refuse");
    let last = rig.turn("first").await;
    assert_start_failure(&last);
    let file = rig.prompt_file();
    assert!(file.is_some_and(|file| !file.parent().unwrap().exists()));
}

fn assert_start_failure(frame: &Value) {
    assert_eq!(frame["type"], "chat_error");
    assert_eq!(frame["code"], "INTERNAL_ERROR");
    assert_eq!(
        frame["error"],
        "Failed to start chat session. Please try again."
    );
}

#[tokio::test]
async fn dropping_the_host_removes_the_system_prompt_file() {
    let rig = Rig::new(TURNS);
    rig.turn("first").await;
    let file = rig.prompt_file();
    assert!(file.is_some());
    let Rig {
        host,
        recorder,
        runtime,
        root: _root,
        ..
    } = rig;
    drop(host);
    drop(runtime);
    drop(recorder);
    let gone = || {
        file.as_deref()
            .is_some_and(|file| !file.parent().unwrap().exists())
    };
    assert!(eventually(gone).await);
}
