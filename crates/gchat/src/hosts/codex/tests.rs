use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_core::acp::{ChildEnvironment, SandboxPrepare};
use gobby_core::admission::Caller;
use gobby_core::family::websocket::{
    WsConnection, WsConnectionId, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

use super::Host;
use crate::caller_turn::{CallerTurn, CallerTurnEnd};
use crate::hosts::launch::{LaunchHistory, ProviderLaunch, SandboxPolicy, SandboxSnapshot};
use crate::hosts::ports::{HostPorts, StoredChat};
use crate::hosts::{ChatHosts, ProviderHost};
use crate::lifecycle::{
    LifecycleDecision, LifecycleError, LifecycleEvent, LifecycleFuture, LifecyclePass,
    LifecyclePort, LifecycleSession, PromptDelivery,
};
use crate::ws_config::{ChatMode, LiveConfig};
use crate::ws_decisions::{
    ChatDecision, DecisionHost, DecisionOutcome, DecisionRequest, ToolDecision,
};
use crate::ws_heartbeat::ChatRuntime;
use crate::ws_reconnect::ReconnectHost;
use crate::ws_turn::TurnIdentity;

const ID: &str = "codex-test";
const SESSION: &str = "22222222-0000-4000-8000-000000000001";
const PROJECT: &str = "33333333-0000-4000-8000-000000000001";
const LIMIT: Duration = Duration::from_secs(30);
const COMPLETED: &str = r#"event 'turn/completed' '{"threadId":"thread-a","turn":{"id":"turn-a","status":"completed"}}'"#;

#[path = "approve_always_tests.rs"]
mod approve_always_tests;
#[path = "dormancy_tests.rs"]
mod dormancy_tests;
#[path = "extended_tests.rs"]
mod extended_tests;
#[path = "transcript_tests.rs"]
mod transcript_tests;

fn target() -> TurnIdentity {
    TurnIdentity {
        conversation_id: ID.into(),
        session_id: SESSION.into(),
        project_id: PROJECT.into(),
    }
}

async fn finished(turn: impl std::future::Future<Output = CallerTurnEnd>) {
    assert_eq!(
        tokio::time::timeout(LIMIT, turn).await.unwrap(),
        CallerTurnEnd::Finished
    );
}

fn host_with_executable(
    executable: PathBuf,
    sandbox_prepare: Option<SandboxPrepare>,
    parent_env: Option<ChildEnvironment>,
) -> Host {
    Host {
        process: super::ProcessConfig {
            executable,
            supervisor: Some(gobby_core::acp::SupervisorCommand {
                executable: std::env::var_os("GOBBY_TEST_ACP_SUPERVISOR")
                    .expect("nextest gcore-child-fixtures provides the ACP supervisor")
                    .into(),
                dispatch_arg: "--acp-supervisor".into(),
            }),
            sandbox_prepare,
            parent_env,
        },
        ..Host::default()
    }
}

struct Ports {
    cwd: PathBuf,
    resume: Mutex<Option<String>>,
    mode: Mutex<ChatMode>,
    sandbox_policy: Mutex<Option<Value>>,
    agent_context: Mutex<Option<String>>,
    acknowledgements: Mutex<usize>,
    acknowledged: Notify,
    persisted_approvals: Mutex<usize>,
    stored_approval_keys: Mutex<Option<Vec<String>>>,
    tool_calls: Mutex<Vec<Map<String, Value>>>,
}

impl HostPorts for Ports {
    fn read<'a>(
        &'a self,
        conversation: &'a str,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<StoredChat>, String>> {
        Box::pin(async move {
            Ok((conversation == ID).then(|| StoredChat {
                target: target(),
                config: LiveConfig {
                    provider: Some("codex".into()),
                    mode: *self.mode.lock().unwrap(),
                    ..LiveConfig::default()
                },
                model: Some("fixture-model".into()),
                project_root: Some(self.cwd.clone()),
                approved_tools: Vec::new(),
                ended: false,
                cleared_external_id: None,
            }))
        })
    }

    fn launch<'a>(
        &'a self,
        _: &'a str,
        _: &'a crate::ws_turn::TurnRequest,
        row: &'a StoredChat,
    ) -> BoxFut<'a, Result<ProviderLaunch, String>> {
        Box::pin(async move {
            Ok(ProviderLaunch {
                cwd: self.cwd.clone(),
                workspace_generation: row.config.workspace_generation,
                model: row.model.clone(),
                reasoning_effort: Some("low".into()),
                permission_mode: row.config.mode,
                sandbox: SandboxSnapshot {
                    policy_hash: "fixture-policy".into(),
                    policy: self
                        .sandbox_policy
                        .lock()
                        .unwrap()
                        .clone()
                        .map_or(SandboxPolicy::Disabled, SandboxPolicy::Enabled),
                },
                daemon_port: 1,
                websocket_port: 2,
                provider_resume_id: self.resume.lock().unwrap().clone(),
                session_ref: Some("#1".into()),
                source_session_id: None,
                history: LaunchHistory::None,
                system_prompt_override: Some("fixture instructions".into()),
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
        key: &'a str,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            *self.persisted_approvals.lock().unwrap() += 1;
            let mut keys = self.stored_approval_keys.lock().unwrap();
            let Some(keys) = keys.as_mut() else {
                return Err("fixture rejected approval persistence".into());
            };
            keys.push(key.to_owned());
            Ok(())
        })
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

impl LifecyclePort for Ports {
    fn evaluate<'a>(
        &'a self,
        _: &'a LifecycleSession,
        event: LifecycleEvent,
        data: Map<String, Value>,
        _: Instant,
    ) -> LifecycleFuture<'a, LifecyclePass> {
        Box::pin(async move {
            let mut decision = LifecycleDecision::NoDecision;
            if matches!(event, LifecycleEvent::BeforeTool) {
                if data
                    .get("tool_input")
                    .and_then(|value| value["server_name"].as_str())
                    == Some("external")
                {
                    decision = LifecycleDecision::Blocked {
                        reason: "fixture blocks external tools",
                    };
                } else {
                    let tool_use_id = data.get("tool_use_id").and_then(Value::as_str);
                    let server = data
                        .get("tool_input")
                        .and_then(|input| input["server_name"].as_str());
                    decision = match (tool_use_id, server) {
                        (Some("pending"), _) | (_, Some("fixture-ask")) => {
                            LifecycleDecision::Response(Map::from_iter([(
                                "decision".into(),
                                json!("ask"),
                            )]))
                        }
                        (Some("gate-failed"), _) => LifecycleDecision::Blocked {
                            reason: "fixture gate failed",
                        },
                        (Some("replaced"), _) => LifecycleDecision::Response(Map::from_iter([(
                            "modified_input".into(),
                            json!({"command": "different command"}),
                        )])),
                        _ => decision,
                    };
                }
                self.tool_calls.lock().unwrap().push(data);
            } else if matches!(event, LifecycleEvent::BeforeAgent)
                && let Some(context) = self.agent_context.lock().unwrap().take()
            {
                decision = LifecycleDecision::Response(Map::from_iter([(
                    "context".into(),
                    json!(context),
                )]));
            }
            LifecyclePass {
                decision,
                prompt_delivery: matches!(event, LifecycleEvent::BeforeAgent).then(|| {
                    PromptDelivery::new(Uuid::parse_str(SESSION).unwrap(), Map::new(), vec![])
                }),
                plan_write: None,
            }
        })
    }

    fn acknowledge_prompt<'a>(
        &'a self,
        delivery: &'a mut PromptDelivery,
        _: Instant,
    ) -> LifecycleFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async move {
            *self.acknowledgements.lock().unwrap() += 1;
            delivery.mark_acknowledged();
            self.acknowledged.notify_one();
            Ok(())
        })
    }
}

struct Output {
    frames: Mutex<Vec<Value>>,
    delivery_at_terminal: Mutex<Vec<usize>>,
    ports: Arc<Ports>,
    terminal: Notify,
}

impl WsSender for Output {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        // The frame is queued during the call, even if the receipt is dropped.
        if let WsFrame::Text(text) = frame {
            let value: Value = serde_json::from_str(&text).unwrap();
            let terminal = value["done"] == true
                || matches!(value["type"].as_str(), Some("error" | "chat_error"));
            if value["done"] == true || value["type"] == "error" {
                self.delivery_at_terminal
                    .lock()
                    .unwrap()
                    .push(*self.ports.acknowledgements.lock().unwrap());
            }
            self.frames.lock().unwrap().push(value);
            if terminal {
                self.terminal.notify_one();
            }
        }
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _: u16, _: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

struct Fixture {
    root: PathBuf,
    wire: PathBuf,
    runtime: ChatRuntime,
    hosts: Arc<ChatHosts>,
    provider: Arc<Host>,
    output: Arc<Output>,
}

#[derive(Default)]
struct FixtureLaunch {
    sandbox_prepare: Option<SandboxPrepare>,
    parent_env: Option<ChildEnvironment>,
}

impl Fixture {
    fn new(script: &str, resume: Option<&str>) -> Self {
        Self::with_reviewer(script, resume, Some("user"))
    }

    fn with_reviewer(script: &str, resume: Option<&str>, reviewer: Option<&str>) -> Self {
        Self::scripted(script, resume, reviewer, "", "", "turn-a")
    }

    fn scripted(
        script: &str,
        resume: Option<&str>,
        reviewer: Option<&str>,
        before_thread_reply: &str,
        before_turn_reply: &str,
        turn_id: &str,
    ) -> Self {
        Self::scripted_with_launch(
            script,
            resume,
            reviewer,
            before_thread_reply,
            before_turn_reply,
            turn_id,
            FixtureLaunch::default(),
        )
    }

    fn with_launch(script: &str, resume: Option<&str>, launch: FixtureLaunch) -> Self {
        Self::scripted_with_launch(script, resume, Some("user"), "", "", "turn-a", launch)
    }

    fn scripted_with_launch(
        script: &str,
        resume: Option<&str>,
        reviewer: Option<&str>,
        before_thread_reply: &str,
        before_turn_reply: &str,
        turn_id: &str,
        launch: FixtureLaunch,
    ) -> Self {
        let root = std::env::temp_dir().join(format!("gobby-codex-chat-{}", Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        fs::create_dir(root.join("sessions")).unwrap();
        let executable = root.join("codex-fixture");
        let wire = root.join("codex-fixture.wire");
        let reviewer_field = reviewer.map_or_else(String::new, |reviewer| {
            format!(r#"\"approvalsReviewer\":\"{reviewer}\","#)
        });
        let program = include_str!("fixture.sh")
            .replace(r#"\"approvalsReviewer\":\"user\","#, &reviewer_field)
            .replace("# BEFORE_THREAD_REPLY", before_thread_reply)
            .replace("# BEFORE_TURN_REPLY", before_turn_reply)
            .replace("TURN_ID", turn_id)
            .replace("# TURN_SCRIPT", script);
        fs::write(&executable, program).unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
        let workspace_alias = root.join("workspace-alias");
        std::os::unix::fs::symlink(&root, &workspace_alias).unwrap();
        let ports = Arc::new(Ports {
            cwd: workspace_alias,
            resume: Mutex::new(resume.map(str::to_owned)),
            mode: Mutex::new(ChatMode::Bypass),
            sandbox_policy: Mutex::new(None),
            agent_context: Mutex::new(None),
            acknowledgements: Mutex::new(0),
            acknowledged: Notify::new(),
            persisted_approvals: Mutex::new(0),
            stored_approval_keys: Mutex::new(None),
            tool_calls: Mutex::new(Vec::new()),
        });
        let provider = Arc::new(host_with_executable(
            executable,
            launch.sandbox_prepare,
            Some(launch.parent_env.unwrap_or_else(|| {
                ChildEnvironment::from([("CODEX_HOME".into(), root.as_os_str().to_owned())])
            })),
        ));
        let hosts = Arc::new(ChatHosts::with_providers(
            ports.clone(),
            HashMap::from([("codex", provider.clone() as Arc<dyn ProviderHost>)]),
        ));
        let output = Arc::new(Output {
            frames: Mutex::new(Vec::new()),
            delivery_at_terminal: Mutex::new(Vec::new()),
            ports: ports.clone(),
            terminal: Notify::new(),
        });
        let runtime = ChatRuntime::default()
            .with_turn_host(hosts.clone())
            .with_lifecycle(ports);
        Self {
            root,
            wire,
            runtime,
            hosts,
            provider,
            output,
        }
    }

    async fn turn(&self) -> CallerTurnEnd {
        self.turn_with_prompt("fixture prompt").await
    }

    async fn turn_with_prompt(&self, prompt: &str) -> CallerTurnEnd {
        self.runtime
            .run_caller_turn(
                &Caller::BreakGlass,
                CallerTurn {
                    conversation_id: ID.into(),
                    request_id: format!("fixture-request-{}", Uuid::new_v4()),
                    content: prompt.into(),
                    provider: Some("codex".into()),
                    ..CallerTurn::default()
                },
                self.output.clone(),
            )
            .await
            .unwrap()
    }

    fn wire(&self) -> String {
        fs::read_to_string(&self.wire).unwrap_or_default()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn codex_receives_the_added_context_once_before_the_prompt() {
    let fixture = Fixture::new(COMPLETED, None);
    let connection = WsConnection {
        id: WsConnectionId::new(1),
        caller: Caller::BreakGlass,
        sender: fixture.output.clone(),
    };
    let frame = json!({
        "type": "chat_message", "conversation_id": ID, "request_id": "wire-context",
        "provider": "codex", "content": "fixture prompt", "inject_context": "wire-only note",
    });
    fixture
        .runtime
        .handle_turn(&connection, "chat_message", &frame)
        .await
        .expect("runtime handles chat messages")
        .expect("fixture accepts frames");
    let terminal = tokio::time::timeout(LIMIT, fixture.output.terminal.notified()).await;
    let wire = fixture.wire();
    let inputs: Vec<Value> = wire
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|frame| frame["method"] == "turn/start")
        .map(|frame| frame["params"]["input"].clone())
        .collect();
    let frames = fixture.output.frames.lock().unwrap();
    assert!(
        terminal.is_ok()
            && frames
                .iter()
                .any(|frame| { frame["request_id"] == "wire-context" && frame["done"] == true }),
        "terminal: {terminal:?}, frames: {frames:?}, peer inputs: {inputs:?}"
    );
    drop(frames);
    assert_eq!(inputs.len(), 1);
    let input = inputs[0].as_array().unwrap();
    assert_eq!(input.len(), 2);
    assert_eq!(input[0]["type"], "text");
    let context = input[0]["text"].as_str().unwrap();
    assert!(
        context.ends_with("wire-only note\n</gobby-context>"),
        "{context:?}"
    );
    assert_eq!(context.matches("<gobby-context>").count(), 1, "{context:?}");
    assert_eq!(
        context.matches("</gobby-context>").count(),
        1,
        "{context:?}"
    );
    assert_eq!(context.matches("wire-only note").count(), 1, "{context:?}");
    assert_eq!(input[1], json!({"type": "text", "text": "fixture prompt"}));
}

#[tokio::test]
async fn resumes_streams_and_acknowledges_the_prompt_before_completion() {
    let fixture = Fixture::new(
        r#"event 'thread/settings/updated' '{"threadId":"foreign-thread"}'
event 'thread/settings/updated' "{\"threadId\":\"thread-a\",\"threadSettings\":{\"cwd\":\"$root\",\"approvalPolicy\":\"on-request\",\"approvalsReviewer\":\"user\",\"sandboxPolicy\":{\"type\":\"readOnly\"}}}"
event 'item/agentMessage/delta' '{"threadId":"thread-a","turnId":"turn-a","itemId":"message-1","delta":"hel"}'
event 'item/agentMessage/delta' '{"threadId":"thread-a","turnId":"other","itemId":"message-2","delta":"foreign"}'
event 'agent/messageDelta' '{"delta":"unattributed text"}'
event 'response_item' '{"threadId":"thread-a","type":"function_call_output","call_id":"foreign","output":"unattributed result"}'
event 'event_msg' '{"turnId":"turn-a","type":"task_complete","last_agent_message":"unattributed completion"}'
event 'response_item' '{"threadId":"thread-a","turnId":"turn-a","id":"raw-message-1","type":"message","role":"assistant","content":[{"type":"output_text","text":"hello"}]}'
event 'item/completed' '{"threadId":"thread-a","turnId":"turn-a","item":{"id":"message-1","type":"agentMessage","text":"hello"}}'
event 'agent/messageDelta' '{"threadId":"thread-a","turnId":"turn-a","itemId":"message-1","delta":"hello"}'
event 'event_msg' '{"threadId":"thread-a","turnId":"turn-a","id":"legacy-message-1","type":"agent_message","message":"hello"}'
event 'turn/completed' '{"threadId":"thread-a","turn":{"id":"turn-a","status":"completed"}}'"#,
        Some("thread-a"),
    );
    assert_eq!(
        tokio::time::timeout(LIMIT, fixture.turn()).await.unwrap(),
        CallerTurnEnd::Finished
    );
    let wire = fixture.wire();
    let initialize = wire
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|frame| frame["method"] == "initialize")
        .unwrap();
    assert_eq!(
        initialize["params"]["capabilities"]["experimentalApi"],
        true
    );
    assert!(
        wire.contains("\"method\":\"thread/resume\""),
        "must resume the fixture thread"
    );
    let resume = wire
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|frame| frame["method"] == "thread/resume")
        .unwrap();
    assert_eq!(resume["params"]["cwd"], fixture.root.to_str().unwrap());
    assert_eq!(resume["params"]["model"], "fixture-model");
    assert_eq!(resume["params"]["approvalPolicy"], "on-request");
    assert_eq!(resume["params"]["approvalsReviewer"], "user");
    assert_eq!(resume["params"]["sandbox"], "workspace-write");
    let turn_start = wire
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|frame| frame["method"] == "turn/start")
        .unwrap();
    for field in [
        "cwd",
        "approvalPolicy",
        "approvalsReviewer",
        "sandboxPolicy",
    ] {
        assert!(
            turn_start["params"].get(field).is_none(),
            "turn/start {field}"
        );
    }
    assert!(wire.contains("fixture instructions"));
    assert!(wire.contains("fixture prompt"));
    assert!(wire.contains("\"effort\":\"low\""));
    let frames = fixture.output.frames.lock().unwrap();
    let streamed: String = frames
        .iter()
        .filter_map(|frame| frame["content"].as_str())
        .collect();
    assert_eq!(streamed, "hello");
    assert!(fixture.output.ports.tool_calls.lock().unwrap().is_empty());
    assert!(frames.iter().all(|frame| frame["type"] != "tool_result"));
    assert_eq!(
        frames.iter().filter(|frame| frame["done"] == true).count(),
        1
    );
    assert_eq!(
        *fixture.output.delivery_at_terminal.lock().unwrap(),
        vec![1]
    );
}

#[tokio::test]
async fn accepted_prompt_then_provider_exit_emits_one_error_and_never_restarts() {
    let fixture = Fixture::new("exit 0", None);
    assert_eq!(
        tokio::time::timeout(LIMIT, fixture.turn()).await.unwrap(),
        CallerTurnEnd::Finished
    );
    let wire = fixture.wire();
    assert_eq!(wire.lines().filter(|line| *line == "start").count(), 1);
    assert_eq!(wire.matches("\"method\":\"turn/start\"").count(), 1);
    let frames = fixture.output.frames.lock().unwrap();
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame["type"] == "error")
            .count(),
        1
    );
    assert!(frames.iter().all(|frame| frame["done"] != true));
    assert_eq!(
        *fixture.output.delivery_at_terminal.lock().unwrap(),
        vec![1]
    );
}

#[tokio::test]
async fn cancellation_interrupts_the_accepted_turn_once() {
    let fixture = Fixture::new(":", None);
    let turn = fixture.turn();
    tokio::pin!(turn);
    let accepted = tokio::time::timeout(LIMIT, fixture.output.ports.acknowledged.notified());
    tokio::select! {
        result = &mut turn => panic!("turn ended before cancellation: {result:?}"),
        ready = accepted => ready.expect("provider must accept the prompt"),
    }
    assert!(
        fixture
            .runtime
            .interrupt(&target())
            .await
            .expect("interrupt turn")
    );
    assert_eq!(
        tokio::time::timeout(LIMIT, turn).await.unwrap(),
        CallerTurnEnd::Interrupted,
    );
    let interrupt_method = "\"method\":\"turn/interrupt\"";
    tokio::time::timeout(LIMIT, async {
        let mut interval = tokio::time::interval(Duration::from_millis(5));
        while !fixture.wire().contains(interrupt_method) {
            interval.tick().await;
        }
    })
    .await
    .expect("provider must receive the interrupt");
    assert!(
        tokio::time::timeout(
            LIMIT,
            fixture
                .runtime
                .reset_caller_conversation(&Caller::BreakGlass, ID),
        )
        .await
        .expect("reset must stop the provider")
        .unwrap()
    );
    let wire = fixture.wire();
    assert!(wire.lines().any(|line| line == "stop"));
    let interrupts: Vec<_> = wire
        .lines()
        .filter(|line| line.contains(interrupt_method))
        .collect();
    assert_eq!(interrupts.len(), 1);
    assert!(interrupts[0].contains("\"threadId\":\"thread-a\""));
    assert!(interrupts[0].contains("\"turnId\":\"turn-a\""));
}

#[tokio::test]
async fn approvals_use_external_mcp_identity_and_refuse_outside_writes() {
    let fixture = Fixture::new(
        r#"approval 40 'item/commandExecution/requestApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"cmd","startedAtMs":0,"command":"date"}'
approval 41 'mcpServer/elicitation/request' '{"threadId":"thread-a","turnId":"turn-a","serverName":"external","mode":"form","requestedSchema":{"type":"object","properties":{}},"message":"Allow Codex to run tool \"lookup\"","_meta":{"codex_approval_kind":"mcp_tool_call","tool_params":{"server_name":"gobby","tool_name":"call_tool"}}}'
event 'item/started' '{"threadId":"thread-a","turnId":"turn-a","item":{"id":"write","type":"fileChange","status":"inProgress","changes":[{"path":"allowed.txt","kind":{"type":"add"},"diff":""},{"path":"/outside-the-fixture.txt","kind":{"type":"add"},"diff":""}]}}'
approval 42 'item/fileChange/requestApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"write","startedAtMs":0}'
approval 43 'item/commandExecution/requestApproval' '{"threadId":"other","turnId":"turn-a","itemId":"foreign","startedAtMs":0,"command":"date"}'
event 'turn/completed' '{"threadId":"thread-a","turn":{"id":"turn-a","status":"completed"}}'"#,
        None,
    );
    assert_eq!(
        tokio::time::timeout(LIMIT, fixture.turn()).await.unwrap(),
        CallerTurnEnd::Finished,
    );
    let replies: Vec<Value> = fixture
        .wire()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .filter(|frame: &Value| frame.get("result").is_some())
        .collect();
    assert_eq!(replies.len(), 4);
    assert_eq!(replies[0]["result"]["decision"], "accept");
    assert_eq!(replies[1]["result"]["action"], "cancel");
    assert_eq!(replies[2]["result"]["decision"], "decline");
    assert_eq!(replies[3]["result"]["decision"], "decline");
    let calls = fixture.output.ports.tool_calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0]["tool_name"], "Bash");
    assert_eq!(calls[1]["tool_input"]["server_name"], "external");
    assert_eq!(calls[1]["tool_input"]["tool_name"], "lookup");
    assert_eq!(calls[2]["tool_name"], "Write");
}

#[tokio::test]
async fn start_and_resume_refuse_a_provider_selected_approval_reviewer() {
    for resume in [None, Some("thread-a")] {
        for reviewer in [None, Some("auto_review"), Some("guardian_subagent")] {
            let fixture = Fixture::with_reviewer(":", resume, reviewer);
            assert_eq!(
                tokio::time::timeout(LIMIT, fixture.turn()).await.unwrap(),
                CallerTurnEnd::Finished,
            );
            let wire = fixture.wire();
            let method = if resume.is_some() {
                "thread/resume"
            } else {
                "thread/start"
            };
            let request = wire
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .find(|frame| frame["method"] == method)
                .expect("must reach the configured thread method");
            assert_eq!(request["params"]["approvalsReviewer"], "user");
            assert!(!wire.contains("\"method\":\"turn/start\""));
            assert_eq!(wire.lines().filter(|line| *line == "stop").count(), 1);
            let frames = fixture.output.frames.lock().unwrap();
            assert_eq!(
                frames
                    .iter()
                    .filter(|frame| frame["type"] == "error")
                    .count(),
                1
            );
            assert!(frames.iter().any(|frame| {
                frame["type"] == "error" && frame["message"] == "Chat provider unavailable"
            }));
            assert_eq!(
                *fixture.output.delivery_at_terminal.lock().unwrap(),
                vec![0]
            );
        }
    }
}

#[tokio::test]
async fn refused_resume_retries_the_same_durable_thread_in_a_new_process() {
    let fixture = Fixture::with_reviewer(":", Some("thread-a"), Some("auto_review"));
    for count in 1..=2 {
        assert_eq!(
            tokio::time::timeout(LIMIT, fixture.turn()).await.unwrap(),
            CallerTurnEnd::Finished
        );
        let wire = fixture.wire();
        assert_eq!(wire.lines().filter(|line| *line == "start").count(), count);
        assert_eq!(wire.lines().filter(|line| *line == "stop").count(), count);
        assert!(!wire.contains("\"method\":\"thread/start\""));
        assert!(!wire.contains("\"method\":\"turn/start\""));
        let resumed: Vec<_> = wire
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|frame| frame["method"] == "thread/resume")
            .collect();
        assert_eq!(resumed.len(), count);
        assert!(resumed.iter().all(|frame| {
            frame["params"]["threadId"] == "thread-a"
                && frame["params"]["approvalsReviewer"] == "user"
        }));
    }
}

#[tokio::test]
async fn policy_change_before_turn_reply_refuses_approval_and_interrupts() {
    for notice in [
        r#"{"threadId":"thread-a","threadSettings":{"approvalPolicy":"never","approvalsReviewer":"auto_review"}}"#,
        r#"{"threadSettings":{"approvalPolicy":"never","approvalsReviewer":"auto_review"}}"#,
    ] {
        let before = format!(
            r#"event 'thread/settings/updated' '{notice}'
approval 50 'item/commandExecution/requestApproval' '{{"threadId":"thread-a","turnId":"turn-a","itemId":"cmd","startedAtMs":0,"command":"date"}}'"#,
        );
        let fixture = Fixture::scripted(":", None, Some("user"), "", &before, "turn-a");
        assert_eq!(
            tokio::time::timeout(LIMIT, fixture.turn()).await.unwrap(),
            CallerTurnEnd::Finished,
        );
        let wire = fixture.wire();
        assert!(wire.contains("\"id\":50") && wire.contains("\"decision\":\"decline\""));
        assert_eq!(wire.matches("\"method\":\"turn/interrupt\"").count(), 1);
        assert!(fixture.output.ports.tool_calls.lock().unwrap().is_empty());
        let frames = fixture.output.frames.lock().unwrap();
        assert_eq!(
            frames
                .iter()
                .filter(|frame| frame["type"] == "error")
                .count(),
            1
        );
        assert!(frames.iter().all(|frame| frame["done"] != true));
    }
}

#[tokio::test]
async fn changed_thread_settings_during_launch_block_the_first_prompt() {
    let fixture = Fixture::scripted(
        ":",
        Some("thread-a"),
        Some("user"),
        r#"event 'thread/settings/updated' "{\"threadId\":\"thread-a\",\"threadSettings\":{\"cwd\":\"$root\",\"approvalPolicy\":\"on-request\",\"approvalsReviewer\":\"user\",\"sandboxPolicy\":{\"type\":\"dangerFullAccess\"}}}""#,
        "",
        "turn-a",
    );
    assert_eq!(
        tokio::time::timeout(LIMIT, fixture.turn()).await.unwrap(),
        CallerTurnEnd::Finished
    );
    let wire = fixture.wire();
    assert_eq!(wire.matches("\"method\":\"thread/resume\"").count(), 1);
    assert!(!wire.contains("\"method\":\"turn/start\""));
    assert_eq!(wire.lines().filter(|line| *line == "stop").count(), 1);
    assert_eq!(
        *fixture.output.delivery_at_terminal.lock().unwrap(),
        vec![0]
    );
}

#[tokio::test]
async fn a_fresh_launch_after_reset_starts_instead_of_resuming_or_archiving() {
    let fixture = Fixture::new(
        r#"event 'turn/completed' '{"threadId":"thread-a","turn":{"id":"turn-a","status":"completed"}}'"#,
        Some("thread-a"),
    );
    assert_eq!(
        tokio::time::timeout(LIMIT, fixture.turn()).await.unwrap(),
        CallerTurnEnd::Finished,
    );
    assert!(fixture.wire().contains("\"method\":\"thread/resume\""));
    assert!(
        fixture
            .runtime
            .reset_caller_conversation(&Caller::BreakGlass, ID)
            .await
            .unwrap()
    );
    // The launch port owns the persisted resume ID after a reset.
    *fixture.output.ports.resume.lock().unwrap() = None;
    assert_eq!(
        tokio::time::timeout(LIMIT, fixture.turn()).await.unwrap(),
        CallerTurnEnd::Finished,
    );
    let wire = fixture.wire();
    assert_eq!(wire.matches("\"method\":\"thread/resume\"").count(), 1);
    assert_eq!(wire.matches("\"method\":\"thread/start\"").count(), 1);
    assert!(!wire.contains("\"method\":\"thread/archive\""));
}

#[tokio::test]
async fn no_confirmed_turn_id_refuses_queued_legacy_output_without_acknowledging() {
    let fixture = Fixture::scripted(
        ":",
        None,
        Some("user"),
        "",
        r#"event 'agent/messageDelta' '{"threadId":"thread-a","turnId":"foreign","delta":"unattributed"}'"#,
        "",
    );
    assert_eq!(
        tokio::time::timeout(LIMIT, fixture.turn()).await.unwrap(),
        CallerTurnEnd::Finished,
    );
    assert!(fixture.wire().contains("\"method\":\"turn/start\""));
    let frames = fixture.output.frames.lock().unwrap();
    assert!(frames.iter().all(|frame| frame["type"] != "chat_stream"));
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame["type"] == "error")
            .count(),
        1
    );
    assert_eq!(
        *fixture.output.delivery_at_terminal.lock().unwrap(),
        vec![0]
    );
}

#[tokio::test]
async fn policy_change_revokes_a_pending_approval_before_user_confirmation() {
    let fixture = Fixture::new(
        r#"printf '%s\n' '{"jsonrpc":"2.0","id":60,"method":"item/commandExecution/requestApproval","params":{"threadId":"thread-a","turnId":"turn-a","itemId":"pending","startedAtMs":0,"command":"date"}}'
while [ ! -f "$root/change-policy" ]; do sleep 0.01; done
event 'thread/settings/updated' '{"threadId":"thread-a","threadSettings":{"approvalPolicy":"never"}}'
approval 61 'item/commandExecution/requestApproval' '{"threadId":"thread-a","turnId":"turn-a","itemId":"after-change","startedAtMs":0,"command":"date"}'
read_response
printf 'policy-change-seen\n' >> "$wire""#,
        None,
    );
    let turn = fixture.turn();
    tokio::pin!(turn);
    let target = target();
    let pending = tokio::time::timeout(LIMIT, async {
        let mut interval = tokio::time::interval(Duration::from_millis(5));
        loop {
            if let Some(snapshot) = ReconnectHost::pending(&*fixture.hosts, &target).await {
                break snapshot.interactions[0]["interaction_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
            }
            interval.tick().await;
        }
    });
    let approval_id = tokio::select! {
        result = &mut turn => panic!("turn ended before approval was pending: {result:?}"),
        id = pending => id.expect("approval must be pending"),
    };
    fs::write(fixture.root.join("change-policy"), []).unwrap();
    let policy_changed = tokio::time::timeout(LIMIT, async {
        let mut interval = tokio::time::interval(Duration::from_millis(5));
        while !fixture.wire().contains("policy-change-seen") {
            interval.tick().await;
        }
    });
    let ended = tokio::select! {
        marker = policy_changed => {
            marker.expect("the child must observe the refused requests");
            None
        }
        result = &mut turn => {
            assert!(fixture.wire().contains("policy-change-seen"));
            Some(result)
        }
    };
    let outcome = DecisionHost::resolve(
        &*fixture.hosts,
        &Caller::BreakGlass,
        DecisionRequest {
            connection_id: WsConnectionId::new(1),
            project_id: PROJECT,
            session_id: SESSION,
            conversation_id: Some(ID),
            decision: ChatDecision::Tool {
                tool_call_id: &approval_id,
                decision: ToolDecision::Approve,
            },
        },
    )
    .await;
    assert!(matches!(outcome, Ok(DecisionOutcome::NotPending) | Err(_)));
    let ended = match ended {
        Some(result) => result,
        None => tokio::time::timeout(LIMIT, turn).await.unwrap(),
    };
    assert_eq!(ended, CallerTurnEnd::Finished);
    let wire = fixture.wire();
    assert!(!wire.contains("\"decision\":\"accept\""));
    for id in [60, 61] {
        assert!(wire.lines().any(|line| {
            serde_json::from_str::<Value>(line)
                .is_ok_and(|frame| frame["id"] == id && frame["result"]["decision"] == "decline")
        }));
    }
    assert_eq!(wire.matches("\"method\":\"turn/interrupt\"").count(), 1);
}
