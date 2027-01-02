//! #27265: the hook handle a turn's provider host owns.
//!
//! The fixture host hands its `TurnHooks` to the test and keeps the turn open until the test
//! finishes it, so each row calls the handle as a client callback would. The payloads in
//! `fixtures/turn_hooks.json` were captured from Python's `backends/base.py`, except the
//! compaction and permission events, which were read from `_stream_events.py`.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::fs;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_chat::lifecycle::{
    LifecycleDecision, LifecycleError, LifecycleEvent, LifecycleFuture, LifecyclePass,
    LifecyclePort, LifecycleSession, PromptDelivery,
};
use gobby_chat::turn_hooks::{
    GateAnswer, PendingAsk, ToolCall, ToolGate, ToolInput, ToolRefusal, ToolResult, TurnHooks,
    TurnPolicy,
};
use gobby_chat::turn_output::TurnStreamError;
use gobby_chat::ws_config::{
    AttachedConfig, ChatMode, ConfigEffect, ConfigError, ConfigHost, ConfigWorktree, LiveConfig,
    PersonaDelivery, WorktreeSelector,
};
use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_chat::ws_turn::{
    TurnCompletion, TurnEnd, TurnHost, TurnIdentity, TurnOutput, TurnRequest, TurnSession,
};
use gobby_core::admission::{Caller, Confinement};
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use gobby_sessions::approval_policy::AdmittedWrite;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;
use uuid::Uuid;

const CONVERSATION: &str = "conversation";
const SESSION: &str = "22222222-0000-4000-8000-000000000001";
const OTHER_SESSION: &str = "22222222-0000-4000-8000-000000000002";
const PROJECT: &str = "fixture-project";
const HOOK_REASON: &str = "refused by a fixture hook";
const BROKEN_METADATA: &str = "not JSON";

fn payloads() -> Value {
    serde_json::from_str(include_str!("fixtures/turn_hooks.json")).expect("payload fixture")
}

/// Bounds a wait, so a missing call fails its row instead of hanging it.
async fn soon<T>(what: &str, wait: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(5), wait)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

/// Holds one call of the fixture port until the test releases it.
#[derive(Default)]
struct Hold {
    entered: Notify,
    release: Notify,
}

impl Hold {
    async fn pass(&self) {
        self.entered.notify_one();
        self.release.notified().await;
    }

    async fn entered(&self) {
        soon("the held port call", self.entered.notified()).await;
    }
}

#[derive(Default)]
struct Port {
    seen: Mutex<Vec<(LifecycleEvent, Value)>>,
    /// The chat mode each evaluation carried.
    modes: Mutex<Vec<(LifecycleEvent, Option<String>)>>,
    /// Answers in order, per event. An event with none left gets no decision.
    answers: Mutex<Vec<(LifecycleEvent, LifecycleDecision)>>,
    /// What the rule engine let through in the next BeforeTool evaluation.
    plan_write: Mutex<Option<AdmittedWrite>>,
    hold: Mutex<Option<(LifecycleEvent, Arc<Hold>)>>,
    reserve: AtomicBool,
    /// One entry per acknowledgement call.
    acknowledged: Mutex<Vec<Uuid>>,
    acknowledgements: Mutex<VecDeque<LifecycleError>>,
    acknowledgement_hold: Mutex<Option<Arc<Hold>>>,
}

impl Port {
    fn answer(&self, event: LifecycleEvent, decision: LifecycleDecision) {
        self.answers
            .lock()
            .expect("answers")
            .push((event, decision));
    }

    fn respond(&self, event: LifecycleEvent, response: Value) {
        let Value::Object(response) = response else {
            panic!("a response is an object");
        };
        self.answer(event, LifecycleDecision::Response(response));
    }

    fn before_tool(&self, response: Value) {
        self.respond(LifecycleEvent::BeforeTool, response);
    }

    /// The next BeforeTool pass answers `response`, and a rule admits `targets`. They are no
    /// plan, because the gate runs every admitted write alike.
    fn admit(&self, response: Value, targets: &[PathBuf]) {
        self.before_tool(response);
        *self.plan_write.lock().expect("plan write") = Some(AdmittedWrite {
            targets: targets.to_vec(),
            is_plan: false,
        });
    }

    fn hold(&self, event: LifecycleEvent) -> Arc<Hold> {
        let hold = Arc::new(Hold::default());
        *self.hold.lock().expect("hold") = Some((event, Arc::clone(&hold)));
        hold
    }

    fn seen(&self, event: LifecycleEvent) -> Vec<Value> {
        self.seen
            .lock()
            .expect("seen")
            .iter()
            .filter(|(seen, _)| *seen == event)
            .map(|(_, data)| data.clone())
            .collect()
    }

    fn acknowledged(&self) -> usize {
        self.acknowledged.lock().expect("acknowledged").len()
    }
}

impl LifecyclePort for Port {
    fn evaluate<'a>(
        &'a self,
        session: &'a LifecycleSession,
        event: LifecycleEvent,
        data: Map<String, Value>,
        _deadline: Instant,
    ) -> LifecycleFuture<'a, LifecyclePass> {
        Box::pin(async move {
            self.seen
                .lock()
                .expect("seen")
                .push((event, Value::Object(data)));
            self.modes
                .lock()
                .expect("modes")
                .push((event, session.chat_mode.clone()));
            let decision = {
                let mut answers = self.answers.lock().expect("answers");
                match answers.iter().position(|(answered, _)| *answered == event) {
                    Some(index) => answers.remove(index).1,
                    None => LifecycleDecision::NoDecision,
                }
            };
            let plan_write = (event == LifecycleEvent::BeforeTool)
                .then(|| self.plan_write.lock().expect("plan write").take())
                .flatten();
            let hold = self
                .hold
                .lock()
                .expect("hold")
                .take_if(|(held, _)| *held == event);
            if let Some((_, hold)) = hold {
                hold.pass().await;
            }
            let reserved =
                event == LifecycleEvent::BeforeAgent && self.reserve.load(Ordering::SeqCst);
            LifecyclePass {
                decision,
                prompt_delivery: reserved.then(|| {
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
            if let Some(pending) = delivery.pending() {
                self.acknowledged
                    .lock()
                    .expect("acknowledged")
                    .push(pending.delivery_id);
            }
            let hold = self
                .acknowledgement_hold
                .lock()
                .expect("acknowledgement hold")
                .take();
            if let Some(hold) = hold {
                hold.pass().await;
            }
            let failure = self
                .acknowledgements
                .lock()
                .expect("acknowledgements")
                .pop_front();
            match failure {
                Some(error) => Err(error),
                None => {
                    delivery.mark_acknowledged();
                    Ok(())
                }
            }
        })
    }
}

/// One running turn, in the test's hands.
struct Live {
    hooks: TurnHooks,
    injected: Option<String>,
    content: String,
    finish: oneshot::Sender<Result<(), TurnStreamError>>,
}

struct Host {
    turns: UnboundedSender<Live>,
    session: Mutex<String>,
    policy: Mutex<TurnPolicy>,
    config: LiveConfig,
}

impl TurnHost for Host {
    fn resolve<'a>(
        &'a self,
        conversation: &'a str,
        _session_hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<TurnIdentity>, String>> {
        Box::pin(async move {
            Ok(Some(TurnIdentity {
                conversation_id: conversation.into(),
                project_id: PROJECT.into(),
                session_id: self.session.lock().expect("session").clone(),
            }))
        })
    }

    fn prepare<'a>(&'a self, request: &'a TurnRequest) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            Ok(TurnSession {
                config: self.config.clone(),
                message_id: format!("message-{}", request.request_id),
                session_ref: "fixture-project#1".into(),
                current_branch: None,
                worktree_path: None,
                plan_auto_switch: false,
                available_commands: None,
            })
        })
    }

    fn stream<'a>(
        &'a self,
        request: &'a TurnRequest,
        output: &'a mut TurnOutput<'_>,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        Box::pin(async move {
            let (finish, finished) = oneshot::channel();
            let _ = self.turns.send(Live {
                hooks: output.hooks(),
                injected: request.injected_context.clone(),
                content: request.content.clone(),
                finish,
            });
            finished.await.map_err(|_| TurnStreamError::Internal)??;
            Ok(TurnCompletion {
                sdk_session_id: "fixture-sdk-session".into(),
                tool_calls_count: 0,
                usage: None,
                context_window: None,
                duration_ms: None,
            })
        })
    }

    fn end<'a>(
        &'a self,
        _target: &'a TurnIdentity,
        _reason: TurnEnd,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move { Ok(()) })
    }

    fn tool_policy(&self, _target: &TurnIdentity) -> TurnPolicy {
        self.policy.lock().expect("policy").clone()
    }
}

/// Applies mode changes, or fails them, which leaves the mode unsettled.
#[derive(Default)]
struct Config {
    fails: AtomicBool,
}

impl ConfigHost for Config {
    fn attached<'a>(
        &'a self,
        _caller: &'a Caller,
        _session_id: &'a str,
    ) -> BoxFut<'a, Result<Option<AttachedConfig>, ConfigError>> {
        Box::pin(async { Ok(None) })
    }

    fn worktree<'a>(
        &'a self,
        _caller: &'a Caller,
        _project_id: Option<&'a str>,
        _selector: WorktreeSelector<'a>,
    ) -> BoxFut<'a, Result<ConfigWorktree, ConfigError>> {
        Box::pin(async { panic!("no row selects a worktree") })
    }

    fn validate_agent<'a>(
        &'a self,
        _caller: &'a Caller,
        _project_id: Option<&'a str>,
        _provider: Option<&'a str>,
        _name: &'a str,
    ) -> BoxFut<'a, Result<(), ConfigError>> {
        Box::pin(async { Ok(()) })
    }

    fn apply<'a>(
        &'a self,
        _caller: &'a Caller,
        _effect: ConfigEffect<'a>,
    ) -> BoxFut<'a, Result<(), ConfigError>> {
        Box::pin(async {
            if self.fails.load(Ordering::SeqCst) {
                return Err(ConfigError {
                    code: "ERROR",
                    message: "fixture mode change failed".into(),
                });
            }
            Ok(())
        })
    }

    fn dispatch_persona<'a>(
        &'a self,
        _caller: &'a Caller,
        _session_id: &'a str,
        _terminal_id: &'a str,
        _name: &'a str,
    ) -> BoxFut<'a, PersonaDelivery> {
        Box::pin(async { panic!("no row dispatches a persona") })
    }
}

#[derive(Default)]
struct Output {
    frames: Mutex<Vec<Value>>,
    notify: Notify,
}

impl WsSender for Output {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        if let WsFrame::Text(text) = frame {
            let value = serde_json::from_str(&text).expect("JSON reply");
            self.frames.lock().expect("frames").push(value);
            self.notify.notify_one();
        }
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

impl Output {
    /// Waits for the request's last frame.
    async fn ended(&self, request: &str) {
        soon("the turn's last frame", async {
            loop {
                let ended = self.frames.lock().expect("frames").iter().any(|frame| {
                    frame["request_id"] == request
                        && (frame["done"] == true
                            || matches!(frame["type"].as_str(), Some("error" | "chat_error")))
                });
                if ended {
                    return;
                }
                self.notify.notified().await;
            }
        })
        .await;
    }
}

/// A temporary folder that holds a repository and a folder outside it.
struct Project {
    base: PathBuf,
}

impl Project {
    fn new(metadata: &str) -> Self {
        let base = std::env::temp_dir().join(format!("turn-hooks-{}", Uuid::new_v4()));
        for directory in ["root/.gobby/plans", "root/src", "outside"] {
            fs::create_dir_all(base.join(directory)).expect("create project");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(base.join("outside"), base.join("root/linked"))
            .expect("create link");
        fs::write(base.join("root/.gobby/project.json"), metadata).expect("write metadata");
        Self { base }
    }

    fn root(&self) -> PathBuf {
        self.base.join("root")
    }

    fn outside(&self, name: &str) -> String {
        let path = self.base.join("outside").join(name);
        path.to_str().expect("UTF-8 path").to_owned()
    }

    /// Where the fixture's file `name` really is, as the rule engine reports a target.
    fn resolved(&self, name: &str) -> PathBuf {
        self.base.canonicalize().expect("fixture").join(name)
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

/// Project metadata that allows these approval keys.
fn allowing(rules: &[&str]) -> String {
    json!({"name": "fixture", "tool_approvals": {"allow": rules}}).to_string()
}

struct Setup {
    provider: &'static str,
    mode: ChatMode,
    session: &'static str,
    port: bool,
    metadata: String,
}

impl Default for Setup {
    fn default() -> Self {
        Self {
            provider: "claude",
            mode: ChatMode::Normal,
            session: SESSION,
            port: true,
            metadata: allowing(&[]),
        }
    }
}

struct Chat {
    runtime: ChatRuntime,
    connection: WsConnection,
    output: Arc<Output>,
    host: Arc<Host>,
    port: Arc<Port>,
    config: Arc<Config>,
    turns: UnboundedReceiver<Live>,
    project: Project,
}

impl Chat {
    fn new(setup: Setup) -> Self {
        let project = Project::new(&setup.metadata);
        let (sender, turns) = unbounded_channel();
        let host = Arc::new(Host {
            turns: sender,
            session: Mutex::new(setup.session.into()),
            policy: Mutex::new(TurnPolicy {
                project_root: Some(project.root()),
                ..TurnPolicy::default()
            }),
            config: LiveConfig {
                mode: setup.mode,
                provider: Some(setup.provider.into()),
                ..LiveConfig::default()
            },
        });
        let port = Arc::new(Port::default());
        let config = Arc::new(Config::default());
        let mut runtime =
            ChatRuntime::with_config_host(config.clone()).with_turn_host(host.clone());
        if setup.port {
            runtime = runtime.with_lifecycle(port.clone());
        }
        let output = Arc::new(Output::default());
        let connection = WsConnection {
            id: WsConnectionId::new(1),
            caller: Caller::BrowserConfined(Confinement {
                user_id: "fixture-user".into(),
                project_id: PROJECT.into(),
                session_id: None,
                run_id: None,
                expires_at: i64::MAX,
            }),
            sender: output.clone(),
        };
        Self {
            runtime,
            connection,
            output,
            host,
            port,
            config,
            turns,
            project,
        }
    }

    async fn dispatch(&self, frame: Value) {
        let claim = self
            .runtime
            .claims()
            .iter()
            .find(|claim| frame["type"] == claim.message_type)
            .expect("claim");
        self.runtime
            .handle(&self.connection, claim.message_type, frame)
            .await
            .expect("dispatch");
    }

    /// Starts a turn and waits until its host streams.
    async fn turn(&mut self, request: &str) -> Live {
        self.dispatch(json!({
            "type": "chat_message", "conversation_id": CONVERSATION,
            "request_id": request, "content": "hello",
        }))
        .await;
        soon("the turn's stream", self.turns.recv())
            .await
            .expect("a live turn")
    }

    async fn finish(&self, request: &str, live: Live) {
        live.finish.send(Ok(())).expect("the turn runs");
        self.output.ended(request).await;
    }

    async fn stop(&self) {
        self.dispatch(json!({"type": "stop_chat", "conversation_id": CONVERSATION}))
            .await;
    }

    async fn set_mode(&self, mode: &str) {
        self.dispatch(json!({
            "type": "set_mode", "conversation_id": CONVERSATION, "mode": mode,
        }))
        .await;
    }

    /// The hook evaluations a tool call caused.
    fn evaluations(&self) -> usize {
        self.port.seen(LifecycleEvent::BeforeTool).len()
    }

    /// Queues one tool context through a finished `after_tool`.
    async fn queue(&self, hooks: &TurnHooks, context: &str) {
        self.port.respond(
            LifecycleEvent::AfterTool,
            json!({"decision": "allow", "context": context}),
        );
        drop(soon("after_tool", hooks.after_tool(result("Read"))).await);
    }
}

fn call(name: &str, input: Value) -> ToolCall {
    ToolCall {
        name: name.into(),
        input,
        tool_use_id: None,
    }
}

fn call_with_id(id: &str, name: &str, input: Value) -> ToolCall {
    ToolCall {
        tool_use_id: Some(id.into()),
        ..call(name, input)
    }
}

fn bash(command: &str) -> ToolCall {
    call("Bash", json!({"command": command}))
}

fn write(path: &str) -> ToolCall {
    call("Write", json!({"file_path": path, "content": "text"}))
}

/// A tool no built-in rule allows.
fn fetch() -> ToolCall {
    call("WebFetch", json!({"url": "fixture"}))
}

fn result(name: &str) -> ToolResult {
    ToolResult {
        name: name.into(),
        input: json!({"file_path": "a"}),
        response: "text".into(),
        is_error: None,
        tool_use_id: None,
        pending: false,
        mcp_server: None,
        mcp_tool: None,
    }
}

fn kind(gate: &ToolGate) -> String {
    match gate {
        ToolGate::Allow(ToolInput::Unchanged(_)) => "allow".into(),
        ToolGate::Allow(ToolInput::Replaced(_)) => "allow replaced".into(),
        ToolGate::Ask(_) => "ask".into(),
        ToolGate::Refuse(refusal) => format!("refuse {refusal:?}"),
    }
}

async fn gate(hooks: &TurnHooks, call: ToolCall) -> GateAnswer {
    soon("before_tool", hooks.before_tool(call)).await
}

async fn judge(hooks: &TurnHooks, call: ToolCall) -> String {
    kind(&gate(hooks, call).await.gate)
}

async fn ask(hooks: &TurnHooks, call: ToolCall) -> PendingAsk {
    match gate(hooks, call).await.gate {
        ToolGate::Ask(ask) => ask,
        other => panic!("expected a question, got {}", kind(&other)),
    }
}

/// Starts the call on its own task and lets it run until it waits.
async fn start_call(hooks: &TurnHooks, call: ToolCall) -> JoinHandle<GateAnswer> {
    let hooks = hooks.clone();
    let task = tokio::spawn(async move { hooks.before_tool(call).await });
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    task
}

async fn joined<T>(task: JoinHandle<T>) -> T {
    soon("the spawned call", task).await.expect("call task")
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(object) => object,
        other => panic!("expected an object, got {other}"),
    }
}

// a. Each hook evaluates its event once with the captured payload.

#[tokio::test]
async fn a_tool_call_evaluates_before_tool_once_with_pythons_payload() {
    let mut chat = Chat::new(Setup::default());
    let live = chat.turn("turn").await;
    let cases = payloads()["before_tool"].as_array().expect("cases").clone();
    for case in &cases {
        let call = ToolCall {
            name: case["call"]["name"].as_str().expect("name").into(),
            input: case["call"]["input"].clone(),
            tool_use_id: case["call"]["tool_use_id"].as_str().map(str::to_owned),
        };
        drop(gate(&live.hooks, call).await);
    }
    let expected: Vec<Value> = cases.iter().map(|case| case["data"].clone()).collect();
    assert_eq!(chat.port.seen(LifecycleEvent::BeforeTool), expected);
}

#[tokio::test]
async fn a_tool_result_evaluates_after_tool_once_with_pythons_payload() {
    let mut chat = Chat::new(Setup::default());
    let live = chat.turn("turn").await;
    let mcp = ToolResult {
        name: "mcp__gobby__call_tool".into(),
        input: json!({"server_name": "fixture", "tool_name": "list_rows", "arguments": {"limit": 1}}),
        response: json!({"rows": []}),
        is_error: Some(false),
        tool_use_id: Some("tool-2".into()),
        pending: true,
        mcp_server: Some("fixture".into()),
        mcp_tool: Some("list_rows".into()),
    };
    // Spawned, because a host's callbacks must be `Send`.
    let hooks = live.hooks.clone();
    drop(joined(tokio::spawn(async move { hooks.after_tool(mcp).await })).await);
    drop(soon("after_tool", live.hooks.after_tool(result("Read"))).await);
    let payloads = payloads();
    assert_eq!(
        chat.port.seen(LifecycleEvent::AfterTool),
        [
            payloads["after_tool"].clone(),
            payloads["after_tool_without_optional_fields"].clone(),
        ]
    );
}

#[tokio::test]
async fn compaction_and_permission_events_evaluate_once_with_pythons_payload() {
    let mut chat = Chat::new(Setup::default());
    let live = chat.turn("turn").await;
    // Spawned, because a host's callbacks must be `Send`.
    let hooks = live.hooks.clone();
    let answers = joined(tokio::spawn(async move {
        drop(hooks.pre_compact("auto").await);
        (
            hooks.plan_permission("plan-1").await,
            hooks.tool_permission("tool-3", "Edit").await,
        )
    }))
    .await;
    assert_eq!(answers, (Ok(()), Ok(())));
    let payloads = payloads();
    for (event, name) in [
        (LifecycleEvent::PreCompact, "pre_compact"),
        (LifecycleEvent::PlanPermissionRequest, "plan_permission"),
        (LifecycleEvent::ToolPermissionRequest, "tool_permission"),
    ] {
        assert_eq!(chat.port.seen(event), [payloads[name].clone()], "{name}");
    }
}

// b. A block refuses, and the approval decision is not consulted.

#[tokio::test]
async fn a_blocked_tool_is_refused_before_the_approval_decision() {
    // Unreadable metadata would refuse as `Metadata` if the decision were consulted.
    let mut chat = Chat::new(Setup {
        provider: "codex",
        metadata: BROKEN_METADATA.into(),
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    for decision in ["block", "deny"] {
        chat.port
            .before_tool(json!({"decision": decision, "reason": HOOK_REASON}));
        let answer = gate(&live.hooks, fetch()).await;
        assert!(
            matches!(&answer.gate, ToolGate::Refuse(ToolRefusal::Hook(reason)) if reason == HOOK_REASON),
            "{decision}: {}",
            kind(&answer.gate)
        );
    }
}

// c. K1 to K4 and malformed MCP arguments.

/// A display normalizer with the shape of the real one: it reads `toolArgs` into `tool_input`, or
/// marks why it could not.
fn display(data: &mut Map<String, Value>) -> Result<(), Infallible> {
    if data.get("tool_input").is_some_and(Value::is_object) {
        return Ok(());
    }
    let arguments = match data.get("toolArgs") {
        None => return Ok(()),
        Some(Value::String(text)) => serde_json::from_str(text).unwrap_or(Value::Null),
        Some(arguments) => arguments.clone(),
    };
    if arguments.is_object() {
        data.insert("tool_input".into(), arguments);
    } else {
        data.insert("tool_input_error".into(), "toolArgs".into());
    }
    Ok(())
}

fn input_error(data: &Map<String, Value>) -> Option<String> {
    data.get("tool_input_error")?.as_str().map(str::to_owned)
}

fn codex_item(item: Value) -> Result<ToolCall, ToolRefusal> {
    let params = object(json!({"item": item}));
    ToolCall::from_codex_item(&params, &[], display, input_error, Some("tool-1".into()))
}

#[tokio::test]
async fn k1_a_call_without_a_tool_name_is_refused_for_every_provider() {
    for provider in ["claude", "codex", "grok", "droid", "agy"] {
        let mut chat = Chat::new(Setup {
            provider,
            mode: ChatMode::Bypass,
            ..Setup::default()
        });
        let live = chat.turn("turn").await;
        assert_eq!(
            judge(&live.hooks, call("", json!({}))).await,
            "refuse Item",
            "{provider}"
        );
        assert_eq!(chat.evaluations(), 0, "{provider}");
        assert_eq!(judge(&live.hooks, fetch()).await, "allow", "{provider}");
    }
}

#[test]
fn k1_a_codex_item_without_a_payload_or_a_name_is_refused() {
    let item = json!({"type": "mcpToolCall", "id": "1", "server": "fixture", "tool": "list_rows", "arguments": {"limit": 1}});
    let named = codex_item(item).expect("a named item");
    assert_eq!(named.name, "mcp__fixture__list_rows");
    assert_eq!(named.input, json!({"limit": 1}));
    assert_eq!(named.tool_use_id.as_deref(), Some("tool-1"));
    for item in [
        json!({"type": "contextCompaction", "tool": "Read"}),
        json!({"type": "agentMessage", "id": "1"}),
        json!({"type": "mcpToolCall", "id": "1", "arguments": {}}),
        json!({"type": "dynamicToolCall", "id": "1", "tool": "", "arguments": {}}),
    ] {
        assert_eq!(
            codex_item(item.clone()).err(),
            Some(ToolRefusal::Item),
            "{item}"
        );
    }
}

#[tokio::test]
async fn k2_bash_without_a_readable_command_is_refused() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Bypass,
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    for name in ["Bash", "shell"] {
        for input in [json!("ls"), json!({}), json!({"command": 5}), Value::Null] {
            assert_eq!(
                judge(&live.hooks, call(name, input.clone())).await,
                "refuse Item",
                "{name} {input}"
            );
        }
    }
    // A hook's replacement is checked as the original was.
    chat.port
        .before_tool(json!({"decision": "modify", "modified_input": {}}));
    assert_eq!(judge(&live.hooks, bash("ls")).await, "refuse Item");
    assert_eq!(judge(&live.hooks, bash("ls")).await, "allow");
}

/// The hook sees the raw value, but no write guard or MCP rule can judge it.
#[tokio::test]
async fn a_write_or_mcp_call_whose_input_is_not_an_object_is_refused() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Bypass,
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    for name in ["Write", "Edit", "NotebookEdit", "mcp__gobby__call_tool"] {
        assert_eq!(
            judge(&live.hooks, call(name, json!("raw text"))).await,
            "refuse Item",
            "{name}"
        );
    }
    assert_eq!(
        judge(&live.hooks, call("WebFetch", json!("raw text"))).await,
        "allow"
    );
}

/// Stricter than Python, which skips a target it cannot read.
#[tokio::test]
async fn a_write_whose_targets_cannot_all_be_read_is_refused() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Bypass,
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    for (name, input) in [
        ("Write", json!({})),
        ("Write", json!({"file_path": 5})),
        ("Edit", json!({"file_paths": ["src/a.rs", 5]})),
        ("Write", json!({"changes": [{"path": "src/a.rs"}, 3]})),
        ("Write", json!({"changes": {"path": "src/a.rs"}})),
        ("Write", json!({"changes": []})),
        (
            "Write",
            json!({"changes": [{"path": "src/a.rs", "kind": {"type": "update", "move_path": 5}}]}),
        ),
    ] {
        let label = format!("{name} {input}");
        assert_eq!(
            judge(&live.hooks, call(name, input.clone())).await,
            "refuse Item",
            "{label}"
        );
        // The replaced input is what would run.
        let readable = call(name, json!({"file_path": "src/a.rs"}));
        assert_eq!(
            judge(&live.hooks, readable.clone()).await,
            "allow",
            "{label}"
        );
        chat.port
            .before_tool(json!({"decision": "modify", "modified_input": input}));
        assert_eq!(
            judge(&live.hooks, readable).await,
            "refuse Item",
            "replaced {label}"
        );
    }
}

/// Stricter than Python, which does not read `move_path`.
#[tokio::test]
async fn the_new_place_of_a_moved_file_is_judged() {
    let moves = |from: &str, to: Value| {
        [
            json!({"path": from, "kind": {"type": "update", "move_path": to}, "diff": ""}),
            json!({"path": from, "move_path": to, "diff": ""}),
        ]
        .map(|change| call("Write", json!({"changes": [change]})))
    };
    for (mode, from, inside, refused) in [
        (
            ChatMode::Bypass,
            "src/a.rs",
            "src/b.rs",
            "refuse OutsideProject",
        ),
        (
            ChatMode::Plan,
            ".gobby/plans/a.md",
            ".gobby/plans/b.md",
            "refuse PlanMode",
        ),
    ] {
        let mut chat = Chat::new(Setup {
            provider: "codex",
            mode,
            ..Setup::default()
        });
        let live = chat.turn("turn").await;
        let elsewhere = match mode {
            ChatMode::Plan => "src/a.md".into(),
            _ => chat.project.outside("new.rs"),
        };
        // A tool may trim the new name, so the guard cannot tell where this one lands.
        let spaced = format!(" {}", chat.project.outside("new.rs"));
        let plans = [from, inside].map(|name| chat.project.resolved(&format!("root/{name}")));
        for (to, expected) in [
            (json!(inside), "allow"),
            (Value::Null, "allow"),
            (json!(elsewhere), refused),
            (json!(spaced), "refuse OutsideProject"),
        ] {
            for call in moves(from, to) {
                if mode == ChatMode::Plan {
                    chat.port.admit(plain_allow(), &plans);
                }
                let label = format!("{mode:?} {}", call.input);
                assert_eq!(judge(&live.hooks, call).await, expected, "{label}");
            }
        }
    }
}

/// Codex sends a file change with its `changes` beside the item's type.
#[test]
fn a_codex_file_change_keeps_its_changes_in_the_input() {
    let changes = json!([
        {"path": "src/a.rs", "kind": {"type": "update", "move_path": "src/b.rs"}, "diff": ""},
        {"path": "src/c.rs", "kind": {"type": "add"}, "diff": ""},
    ]);
    let call = codex_item(json!({
        "type": "fileChange", "id": "1", "changes": changes, "status": "inProgress",
    }))
    .expect("a readable file change");
    assert_eq!(call.name, "Write");
    assert_eq!(call.input["changes"], changes);
}

#[test]
fn k3_a_display_normalizer_error_refuses_the_item() {
    let item = json!({"type": "dynamicToolCall", "id": "1", "tool": "Read", "arguments": {"file_path": "a"}});
    let accepted = codex_item(item.clone()).expect("a readable item");
    assert_eq!(accepted.name, "Read");
    let params = object(json!({"item": item}));
    let refused =
        ToolCall::from_codex_item(&params, &[], |_| Err("display failed"), input_error, None);
    assert_eq!(refused.err(), Some(ToolRefusal::Item));
}

#[test]
fn k4_an_exec_tool_gets_the_shell_rules_whatever_its_tool_name_says() {
    let exec = |tool: &str, arguments: Value| {
        codex_item(json!({
            "type": "dynamicToolCall", "id": "1", "tool": tool, "tool_name": "Read",
            "arguments": arguments,
        }))
    };
    for tool in ["exec_command", "functions.exec_command"] {
        for arguments in [json!({"cmd": "rm data"}), json!(r#"{"cmd":"rm data"}"#)] {
            let call = exec(tool, arguments).expect("a readable command");
            assert_eq!(call.name, "Bash", "{tool}");
            assert_eq!(call.input["command"], "rm data", "{tool}");
        }
    }
    for tool in [
        "exec_command",
        "functions.exec_command",
        "exec",
        "functions.exec",
    ] {
        for arguments in [json!({}), json!("not a command"), json!({"cmd": 5})] {
            assert_eq!(
                exec(tool, arguments.clone()).err(),
                Some(ToolRefusal::Item),
                "{tool} {arguments}"
            );
        }
    }
}

#[test]
fn k4_arguments_python_reads_and_native_code_cannot_are_refused() {
    let exec = |arguments: &str| {
        codex_item(json!({
            "type": "dynamicToolCall", "id": "1", "tool": "exec_command", "arguments": arguments,
        }))
    };
    let read = exec(r#"{"cmd":"rm data","limit":1}"#).expect("a readable command");
    assert_eq!(read.name, "Bash");
    for arguments in [
        r#"{"cmd":"rm data","limit":NaN}"#,
        r#"{"cmd":"rm data","limit":Infinity}"#,
        r#"{"cmd":"rm data","limit":-Infinity}"#,
        r#"{"cmd":"rm data \ud800"}"#,
    ] {
        assert_eq!(
            exec(arguments).err(),
            Some(ToolRefusal::Item),
            "{arguments}"
        );
    }
}

#[test]
fn malformed_mcp_arguments_are_refused() {
    let mcp = |arguments: Value| {
        codex_item(json!({
            "type": "mcpToolCall", "id": "1", "server": "fixture", "tool": "create_row",
            "arguments": arguments,
        }))
    };
    let read = mcp(json!(r#"{"row":1}"#)).expect("readable arguments");
    assert_eq!(read.input, json!({"row": 1}));
    for arguments in [json!("not JSON"), json!("[1]"), json!([1]), json!(5)] {
        assert_eq!(
            mcp(arguments.clone()).err(),
            Some(ToolRefusal::Item),
            "{arguments}"
        );
    }
}

// d. A metadata refusal refuses a provider permission and asks in normal chat.

#[tokio::test]
async fn a_metadata_refusal_refuses_a_provider_and_asks_in_normal_chat() {
    for (provider, metadata, expected) in [
        ("codex", allowing(&[]), "allow"),
        ("claude", allowing(&[]), "allow"),
        ("codex", BROKEN_METADATA.into(), "refuse Metadata"),
        ("claude", BROKEN_METADATA.into(), "ask"),
    ] {
        let mut chat = Chat::new(Setup {
            provider,
            metadata,
            ..Setup::default()
        });
        chat.host.policy.lock().expect("policy").global_rules = vec!["tool:WebFetch".into()];
        let live = chat.turn("turn").await;
        assert_eq!(judge(&live.hooks, fetch()).await, expected, "{provider}");
    }
}

// e. BeforeAgent context reaches the host, and the stored message is unchanged.

#[tokio::test]
async fn before_agent_context_reaches_the_host_beside_the_unchanged_message() {
    let mut chat = Chat::new(Setup::default());
    chat.port.respond(
        LifecycleEvent::BeforeAgent,
        json!({"decision": "allow", "context": "agent context"}),
    );
    let live = chat.turn("turn").await;
    assert_eq!(live.content, "hello");
    assert_eq!(live.injected.as_deref(), Some("agent context"));
}

// f. Tool context reaches the next prompt once.

#[tokio::test]
async fn tool_context_reaches_the_next_prompt_once() {
    for reserved in [true, false] {
        let mut chat = Chat::new(Setup::default());
        chat.port.reserve.store(reserved, Ordering::SeqCst);
        let first = chat.turn("first").await;
        assert_eq!(first.injected, None);
        for context in ["  one  ", "   ", "two"] {
            chat.queue(&first.hooks, context).await;
        }
        chat.finish("first", first).await;

        // A prompt the provider never got does not settle what it carried.
        let undelivered = chat.turn("undelivered").await;
        assert_eq!(undelivered.injected.as_deref(), Some("one\n\ntwo"));
        chat.finish("undelivered", undelivered).await;

        let delivered = chat.turn("delivered").await;
        assert_eq!(delivered.injected.as_deref(), Some("one\n\ntwo"));
        let settled = soon("prompt_delivered", delivered.hooks.prompt_delivered()).await;
        assert_eq!(settled, Ok(()));
        chat.finish("delivered", delivered).await;

        let last = chat.turn("last").await;
        assert_eq!(last.injected, None, "reserved: {reserved}");
    }
}

#[tokio::test]
async fn a_delivery_report_settles_only_what_its_prompt_carried() {
    let mut chat = Chat::new(Setup::default());
    let first = chat.turn("first").await;
    chat.queue(&first.hooks, "one").await;
    chat.finish("first", first).await;

    let second = chat.turn("second").await;
    assert_eq!(second.injected.as_deref(), Some("one"));
    chat.queue(&second.hooks, "two").await;
    let settled = soon("prompt_delivered", second.hooks.prompt_delivered()).await;
    assert_eq!(settled, Ok(()));
    chat.finish("second", second).await;

    let third = chat.turn("third").await;
    assert_eq!(third.injected.as_deref(), Some("two"));
}

#[tokio::test]
async fn a_delivered_prompt_settles_without_a_port() {
    let mut chat = Chat::new(Setup {
        port: false,
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    let settled = soon("prompt_delivered", live.hooks.prompt_delivered()).await;
    assert_eq!(settled, Ok(()));
    chat.finish("turn", live).await;
    assert_eq!(chat.turn("next").await.injected, None);
}

// g. The delivery is acknowledged only after `prompt_delivered`.

#[tokio::test]
async fn a_prompt_is_acknowledged_only_after_the_host_reports_it_delivered() {
    let mut chat = Chat::new(Setup::default());
    chat.port.reserve.store(true, Ordering::SeqCst);

    let silent = chat.turn("silent").await;
    chat.finish("silent", silent).await;
    assert_eq!(chat.port.acknowledged(), 0, "never reported");

    let failed = chat.turn("failed").await;
    failed
        .finish
        .send(Err(TurnStreamError::Internal))
        .expect("the turn runs");
    chat.output.ended("failed").await;
    assert!(
        chat.output
            .frames
            .lock()
            .expect("frames")
            .iter()
            .any(|frame| {
                frame["request_id"] == "failed"
                    && frame["type"] == "chat_error"
                    && frame["code"] == "INTERNAL_ERROR"
                    && frame["error"] == "An error occurred. Check daemon logs for details."
            })
    );
    assert_eq!(chat.port.acknowledged(), 0, "the host failed first");

    let live = chat.turn("delivered").await;
    assert_eq!(chat.port.acknowledged(), 0, "not reported yet");
    let settled = soon("prompt_delivered", live.hooks.prompt_delivered()).await;
    assert_eq!(settled, Ok(()));
    assert_eq!(chat.port.acknowledged(), 1);
}

// h. A failed acknowledgement stays owed, and the retry settles it once.

#[tokio::test]
async fn a_failed_acknowledgement_stays_owed_until_a_retry_settles_it() {
    let mut chat = Chat::new(Setup::default());
    chat.port.reserve.store(true, Ordering::SeqCst);
    let first = chat.turn("first").await;
    chat.queue(&first.hooks, "tool context").await;
    chat.finish("first", first).await;

    let fail_once = || {
        chat.port
            .acknowledgements
            .lock()
            .expect("acknowledgements")
            .push_back(LifecycleError::Unavailable);
    };
    fail_once();
    fail_once();
    let failed = chat.turn("failed").await;
    let answer = soon("prompt_delivered", failed.hooks.prompt_delivered()).await;
    assert_eq!(answer, Err(LifecycleError::Unavailable));
    chat.finish("failed", failed).await;

    let retried = chat.turn("retried").await;
    assert_eq!(
        retried.injected.as_deref(),
        Some("tool context"),
        "a failed acknowledgement keeps the carried context owed"
    );
    for expected in [Err(LifecycleError::Unavailable), Ok(()), Ok(())] {
        let answer = soon("prompt_delivered", retried.hooks.prompt_delivered()).await;
        assert_eq!(answer, expected);
    }
    let acknowledged = chat.port.acknowledged.lock().expect("acknowledged").clone();
    assert_eq!(acknowledged.len(), 3, "one failure, one failure, one retry");
    assert_eq!(acknowledged[1], acknowledged[2], "the same delivery");
    chat.finish("retried", retried).await;
    assert_eq!(chat.turn("last").await.injected, None);
}

// i. A callback after the turn ends is refused and evaluates nothing.

/// Every method of a stopped handle refuses, and none reaches the port.
async fn assert_stopped(chat: &Chat, hooks: &TurnHooks) {
    let seen = chat.port.seen.lock().expect("seen").len();
    let acknowledged = chat.port.acknowledged();
    assert_eq!(judge(hooks, fetch()).await, "refuse Stopped");
    let after = soon("after_tool", hooks.after_tool(result("Read"))).await;
    assert_eq!(after.take(), None);
    let compact = soon("pre_compact", hooks.pre_compact("auto")).await;
    assert_eq!(compact.take(), None);
    let plan = soon("plan_permission", hooks.plan_permission("plan-1")).await;
    assert_eq!(plan, Err(ToolRefusal::Stopped));
    let tool = soon("tool_permission", hooks.tool_permission("tool-1", "Edit")).await;
    assert_eq!(tool, Err(ToolRefusal::Stopped));
    let delivered = soon("prompt_delivered", hooks.prompt_delivered()).await;
    assert!(
        delivered.is_err(),
        "a stopped turn leaves its delivery owed"
    );
    assert_eq!(chat.port.seen.lock().expect("seen").len(), seen);
    assert_eq!(chat.port.acknowledged(), acknowledged);
}

#[tokio::test]
async fn a_callback_after_the_turn_is_refused_and_evaluates_nothing() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Bypass,
        ..Setup::default()
    });
    chat.port.reserve.store(true, Ordering::SeqCst);

    let cancelled = chat.turn("cancelled").await;
    assert_eq!(judge(&cancelled.hooks, fetch()).await, "allow");
    let hooks = cancelled.hooks.clone();
    chat.stop().await;
    assert_stopped(&chat, &hooks).await;

    let ended = chat.turn("ended").await;
    assert_eq!(judge(&ended.hooks, fetch()).await, "allow");
    let hooks = ended.hooks.clone();
    let stop = chat.port.hold(LifecycleEvent::Stop);
    chat.finish("ended", ended).await;
    stop.entered().await;
    assert_stopped(&chat, &hooks).await;
    stop.release.notify_one();
}

// j. No port: the approval decision still applies.

#[tokio::test]
async fn without_a_port_the_approval_decision_still_applies() {
    for provider in ["claude", "codex"] {
        let mut chat = Chat::new(Setup {
            provider,
            port: false,
            metadata: allowing(&["tool:Edit"]),
            ..Setup::default()
        });
        let live = chat.turn("turn").await;
        assert_eq!(judge(&live.hooks, fetch()).await, "ask", "{provider}");
        let edit = call("Edit", json!({"file_path": "src/a.rs"}));
        assert_eq!(judge(&live.hooks, edit).await, "allow", "{provider}");
    }
}

// k. A failed or late BeforeTool refuses, whatever the rules say.

#[tokio::test]
async fn a_failed_before_tool_refuses_an_otherwise_allowed_tool() {
    for mode in [ChatMode::Normal, ChatMode::Bypass] {
        let mut chat = Chat::new(Setup {
            mode,
            metadata: allowing(&["tool:WebFetch"]),
            ..Setup::default()
        });
        let live = chat.turn("turn").await;
        let same = || call_with_id("tool-1", "WebFetch", json!({"url": "fixture"}));
        for reason in ["the hook failed", "the hook was late"] {
            chat.port.answer(
                LifecycleEvent::BeforeTool,
                LifecycleDecision::Blocked { reason },
            );
            assert_eq!(
                judge(&live.hooks, same()).await,
                "refuse HookFailed",
                "{mode:?}: {reason}"
            );
        }
        let other = call_with_id("tool-2", "WebFetch", json!({"url": "fixture"}));
        assert_eq!(judge(&live.hooks, other).await, "allow", "{mode:?}");
    }
}

// l. A port that cannot name the session refuses.

#[tokio::test]
async fn a_port_without_a_usable_session_id_refuses() {
    for mode in [ChatMode::Normal, ChatMode::Bypass] {
        let mut chat = Chat::new(Setup {
            mode,
            session: "not-a-uuid",
            metadata: allowing(&["tool:WebFetch"]),
            ..Setup::default()
        });
        let live = chat.turn("turn").await;
        assert_eq!(
            judge(&live.hooks, fetch()).await,
            "refuse HookSession",
            "{mode:?}"
        );
    }
}

/// Guarded AGY chat evaluates each tool through web lifecycle and reuses its approval.
#[tokio::test]
async fn agy_evaluates_each_tool_once_and_reuses_the_approval_decision() {
    let mut chat = Chat::new(Setup {
        provider: "agy",
        metadata: allowing(&["tool:Edit"]),
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    let input = json!({"url": "fixture"});
    let fetch = call_with_id("tool-1", "WebFetch", input.clone());
    let pending = ask(&live.hooks, fetch).await;
    assert_eq!(chat.evaluations(), 1);
    let edit = call_with_id("tool-2", "Edit", json!({"file_path": "src/a.rs"}));
    assert_eq!(judge(&live.hooks, edit).await, "allow");
    assert_eq!(chat.evaluations(), 2);
    assert_eq!(
        soon("confirm", pending.confirm()).await,
        Ok(ToolInput::Unchanged(input))
    );
    assert_eq!(chat.evaluations(), 2);
    let permissions = chat.port.seen(LifecycleEvent::ToolPermissionRequest);
    assert_eq!(permissions, Vec::<Value>::new());
}

// m. BeforeTool answers.

#[tokio::test]
async fn a_hook_that_asks_is_never_an_allow() {
    for (mode, metadata, call) in [
        (ChatMode::Normal, allowing(&["tool:WebFetch"]), fetch()),
        (ChatMode::Bypass, allowing(&[]), fetch()),
        (ChatMode::Plan, allowing(&[]), write(".gobby/plans/new.md")),
    ] {
        let mut chat = Chat::new(Setup {
            mode,
            metadata,
            ..Setup::default()
        });
        let live = chat.turn("turn").await;
        let plan = [chat.project.resolved("root/.gobby/plans/new.md")];
        chat.port.admit(json!({"decision": "allow"}), &plan);
        assert_eq!(judge(&live.hooks, call.clone()).await, "allow", "{mode:?}");
        chat.port.admit(json!({"decision": "ask"}), &plan);
        assert_eq!(judge(&live.hooks, call).await, "ask", "{mode:?}");
    }
}

#[tokio::test]
async fn a_decision_outside_the_known_five_refuses() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Bypass,
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    for response in [
        json!({"decision": "maybe"}),
        json!({"decision": "Allow"}),
        json!({"decision": 1}),
    ] {
        chat.port.before_tool(response.clone());
        assert_eq!(
            judge(&live.hooks, fetch()).await,
            "refuse HookFailed",
            "{response}"
        );
    }
}

#[tokio::test]
async fn a_replaced_input_is_judged_and_carried() {
    let mut chat = Chat::new(Setup {
        metadata: allowing(&["tool:Edit", "tool:Bash"]),
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    let edit = || call("Edit", json!({"file_path": "src/a.rs"}));
    let replaced = json!({"file_path": "src/b.rs"});
    for decision in ["modify", "allow"] {
        chat.port
            .before_tool(json!({"decision": decision, "modified_input": replaced}));
        let answer = gate(&live.hooks, edit()).await;
        assert!(
            matches!(&answer.gate, ToolGate::Allow(ToolInput::Replaced(input)) if *input == replaced),
            "{decision}: {}",
            kind(&answer.gate)
        );
    }
    // The write guard judges what will run.
    let outside = json!({"file_path": chat.project.outside("new.rs")});
    chat.port
        .before_tool(json!({"decision": "modify", "modified_input": outside}));
    assert_eq!(judge(&live.hooks, edit()).await, "refuse OutsideProject");
    // So does the approval decision: only the original target has a rule.
    let mcp = |tool: &str| json!({"server_name": "fixture", "tool_name": tool, "arguments": {}});
    fs::write(
        chat.project.root().join(".gobby/project.json"),
        allowing(&["mcp:fixture:list_rows"]),
    )
    .expect("write metadata");
    let list = call("mcp__gobby__call_tool", mcp("list_rows"));
    assert_eq!(judge(&live.hooks, list.clone()).await, "allow");
    chat.port
        .before_tool(json!({"decision": "modify", "modified_input": mcp("create_row")}));
    assert_eq!(judge(&live.hooks, list).await, "ask");
}

#[tokio::test]
async fn auto_approve_skips_only_the_question() {
    let approve = || json!({"decision": "allow", "auto_approve": true, "modified_input": {"url": "replaced"}});
    for (provider, metadata, expected) in [
        ("claude", allowing(&[]), "allow replaced"),
        ("codex", allowing(&[]), "allow replaced"),
        ("claude", BROKEN_METADATA.into(), "ask"),
        ("codex", BROKEN_METADATA.into(), "refuse Metadata"),
    ] {
        let mut chat = Chat::new(Setup {
            provider,
            metadata,
            ..Setup::default()
        });
        let live = chat.turn("turn").await;
        chat.port.before_tool(approve());
        assert_eq!(judge(&live.hooks, fetch()).await, expected, "{provider}");

        let outside = json!({"file_path": chat.project.outside("new.rs")});
        chat.port.before_tool(
            json!({"decision": "allow", "auto_approve": true, "modified_input": outside}),
        );
        assert_eq!(
            judge(&live.hooks, write("src/a.rs")).await,
            "refuse OutsideProject",
            "{provider}"
        );
    }
}

#[tokio::test]
async fn an_auto_approve_other_than_true_still_asks() {
    for value in [json!("true"), json!(1), json!({"approve": true})] {
        let mut chat = Chat::new(Setup::default());
        let live = chat.turn("turn").await;
        chat.port.before_tool(json!({
            "decision": "allow", "auto_approve": value, "modified_input": {"url": "replaced"},
        }));
        assert_eq!(judge(&live.hooks, fetch()).await, "ask", "{value}");
    }
}

#[tokio::test]
async fn auto_approve_does_not_answer_a_hook_that_asks() {
    for mode in [ChatMode::Normal, ChatMode::Bypass] {
        let mut chat = Chat::new(Setup {
            mode,
            ..Setup::default()
        });
        let live = chat.turn("turn").await;
        chat.port.before_tool(json!({
            "decision": "ask", "auto_approve": true, "modified_input": {"url": "replaced"},
        }));
        assert_eq!(judge(&live.hooks, fetch()).await, "ask", "{mode:?}");
    }
}

#[tokio::test]
async fn auto_approve_without_a_replaced_input_still_asks() {
    let mut chat = Chat::new(Setup::default());
    let live = chat.turn("turn").await;
    chat.port
        .before_tool(json!({"decision": "allow", "auto_approve": true}));
    assert_eq!(judge(&live.hooks, fetch()).await, "ask");
}

#[tokio::test]
async fn auto_approve_does_not_pass_the_plan_guards() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Plan,
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    let write_row = call(
        "mcp__gobby__call_tool",
        json!({"server_name": "fixture", "tool_name": "create_row"}),
    );
    // Without the plan write rule's word a person decides about the write.
    for (call, expected) in [(write("src/new.rs"), "ask"), (write_row, "refuse PlanMode")] {
        let name = call.name.clone();
        chat.port.before_tool(json!({
            "decision": "allow", "auto_approve": true, "modified_input": call.input,
        }));
        assert_eq!(judge(&live.hooks, call).await, expected, "{name}");
    }
}

// n. Write guards.

#[tokio::test]
async fn a_write_outside_the_repository_is_refused_in_normal_and_bypass_mode() {
    for mode in [ChatMode::Normal, ChatMode::Bypass] {
        for provider in ["claude", "codex", "grok", "droid"] {
            let mut chat = Chat::new(Setup {
                provider,
                mode,
                metadata: allowing(&["tool:Write"]),
                ..Setup::default()
            });
            let live = chat.turn("turn").await;
            let outside = chat.project.outside("new.rs");
            assert_eq!(
                judge(&live.hooks, write(&outside)).await,
                "refuse OutsideProject",
                "{provider} {mode:?}"
            );
            assert_eq!(
                judge(&live.hooks, write("src/new.rs")).await,
                "allow",
                "{provider} {mode:?}"
            );
        }
    }
}

#[tokio::test]
async fn without_a_decision_plan_mode_admits_gcode_only() {
    for (provider, port) in [
        ("claude", true),
        ("codex", true),
        ("grok", true),
        ("droid", true),
        ("claude", false),
    ] {
        let mut chat = Chat::new(Setup {
            provider,
            mode: ChatMode::Plan,
            port,
            ..Setup::default()
        });
        let live = chat.turn("turn").await;
        for (call, expected) in [
            (write("src/new.rs"), "refuse PlanMode"),
            (write(".gobby/plans/new.md"), "refuse PlanMode"),
            (bash("rm data"), "refuse PlanMode"),
            (bash("gcode search-symbol name"), "allow"),
        ] {
            let input = call.input.to_string();
            assert_eq!(
                judge(&live.hooks, call).await,
                expected,
                "{provider} {input}"
            );
        }
    }
}

/// An edit of two files in one call.
fn write_both(first: &str, second: &str) -> ToolCall {
    call("Write", json!({"file_paths": [first, second]}))
}

fn planning(provider: &'static str) -> Setup {
    Setup {
        provider,
        mode: ChatMode::Plan,
        ..Setup::default()
    }
}

fn plain_allow() -> Value {
    json!({"decision": "allow"})
}

#[tokio::test]
async fn a_plan_write_the_rule_admitted_runs_unasked() {
    for provider in ["claude", "codex", "grok", "droid"] {
        let mut chat = Chat::new(planning(provider));
        let live = chat.turn("turn").await;
        // The gate keeps no list of its own, so a place outside the project counts too.
        let workspace = chat.project.outside("notes.txt");
        for (call, targets) in [
            (
                write(".gobby/plans/new.md"),
                vec!["root/.gobby/plans/new.md"],
            ),
            (write(&workspace), vec!["outside/notes.txt"]),
            (
                write_both(".gobby/plans/new.md", &workspace),
                vec!["root/.gobby/plans/new.md", "outside/notes.txt"],
            ),
        ] {
            let targets: Vec<PathBuf> = targets
                .into_iter()
                .map(|name| chat.project.resolved(name))
                .collect();
            chat.port.admit(plain_allow(), &targets);
            let input = call.input.to_string();
            let judged = judge(&live.hooks, call).await;
            assert_eq!(judged, "allow", "{provider} {input}");
        }
    }
}

#[tokio::test]
async fn an_admission_covers_only_the_resolved_targets_it_names() {
    let mut chat = Chat::new(planning("claude"));
    let live = chat.turn("turn").await;
    let plan = chat.project.resolved("root/.gobby/plans/new.md");
    #[cfg(unix)]
    let through_link = chat.project.resolved("root/linked/new.md");
    for (call, target) in [
        (write("src/new.rs"), &plan),
        (write_both(".gobby/plans/new.md", "src/new.rs"), &plan),
        // The link leads out of the project, so its own name is no resolved target.
        #[cfg(unix)]
        (write("linked/new.md"), &through_link),
    ] {
        chat.port.admit(plain_allow(), std::slice::from_ref(target));
        let input = call.input.to_string();
        let judged = judge(&live.hooks, call).await;
        assert!(judged.starts_with("refuse "), "{input}: {judged}");
    }
    // The rules saw the first input. Another one runs.
    chat.port.admit(
        json!({"decision": "allow", "modified_input": {"file_path": "src/new.rs"}}),
        &[plan],
    );
    let judged = judge(&live.hooks, write(".gobby/plans/new.md")).await;
    assert_eq!(judged, "refuse PlanMode");
}

#[tokio::test]
async fn with_the_rule_off_a_person_decides_about_every_plan_write() {
    for provider in ["claude", "codex", "grok", "droid"] {
        let mut chat = Chat::new(Setup {
            metadata: allowing(&["tool:Write"]),
            ..planning(provider)
        });
        {
            let mut policy = chat.host.policy.lock().expect("policy");
            policy.approved_tools = vec!["tool:Write".into(), "Write".into()];
            policy.global_rules = vec!["tool:Write".into()];
        }
        let live = chat.turn("turn").await;
        for path in ["src/new.rs", ".gobby/plans/new.md"] {
            for response in [
                plain_allow(),
                json!({
                    "decision": "allow", "auto_approve": true,
                    "modified_input": {"file_path": path},
                }),
            ] {
                chat.port.before_tool(response);
                let asked = ask(&live.hooks, write(path)).await;
                let confirmed = soon("confirm", asked.confirm()).await;
                assert!(confirmed.is_ok(), "{provider} {path}: {confirmed:?}");
            }
        }
        // The answer to one call says nothing about the next.
        chat.port.before_tool(plain_allow());
        let judged = judge(&live.hooks, write("src/new.rs")).await;
        assert_eq!(judged, "ask", "{provider}");
    }
}

#[tokio::test]
async fn a_failed_or_missing_answer_refuses_a_plan_write() {
    let mut chat = Chat::new(planning("claude"));
    let live = chat.turn("turn").await;
    let path = || write(".gobby/plans/new.md");
    chat.port.answer(
        LifecycleEvent::BeforeTool,
        LifecycleDecision::Blocked { reason: "failed" },
    );
    assert_eq!(judge(&live.hooks, path()).await, "refuse HookFailed");
    assert_eq!(judge(&live.hooks, path()).await, "refuse PlanMode");
}

#[tokio::test]
async fn an_admission_is_not_read_from_the_call_or_the_answer_and_ends_with_its_call() {
    let mut chat = Chat::new(planning("claude"));
    let live = chat.turn("turn").await;
    let plan = chat.project.resolved("root/.gobby/plans/new.md");
    let forged = call(
        "Write",
        json!({"file_path": ".gobby/plans/new.md", "plan_write": [plan]}),
    );
    chat.port.before_tool(json!({
        "decision": "allow", "plan_write": [plan], "metadata": {"plan_write": [plan]},
    }));
    assert_eq!(judge(&live.hooks, forged).await, "ask");

    chat.port.admit(plain_allow(), std::slice::from_ref(&plan));
    let first = call_with_id("first", "Write", json!({"file_path": plan}));
    assert_eq!(judge(&live.hooks, first).await, "allow");
    chat.port.before_tool(plain_allow());
    let second = call_with_id("second", "Write", json!({"file_path": plan}));
    assert_eq!(judge(&live.hooks, second).await, "ask");
}

// o. Stopping during a call.

#[tokio::test]
async fn a_cancel_during_before_tool_refuses_the_call() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Bypass,
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    let hold = chat.port.hold(LifecycleEvent::BeforeTool);
    let running = start_call(&live.hooks, fetch()).await;
    hold.entered().await;
    chat.stop().await;
    hold.release.notify_one();
    assert_eq!(kind(&joined(running).await.gate), "refuse Stopped");
}

#[tokio::test]
async fn a_cancel_while_asking_refuses_the_confirmed_call() {
    let mut chat = Chat::new(Setup::default());
    let live = chat.turn("turn").await;
    let kept = ask(&live.hooks, fetch()).await;
    // Spawned, because a host's callbacks must be `Send`.
    let confirmed = joined(tokio::spawn(kept.confirm())).await;
    assert_eq!(
        confirmed,
        Ok(ToolInput::Unchanged(json!({"url": "fixture"})))
    );
    let stopped = ask(&live.hooks, fetch()).await;
    chat.stop().await;
    let answer = soon("confirm", stopped.confirm()).await;
    assert_eq!(answer, Err(ToolRefusal::Stopped));
}

#[tokio::test]
async fn a_new_turn_does_not_revive_an_old_handle() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Bypass,
        ..Setup::default()
    });
    let old = chat.turn("old").await;
    chat.port.before_tool(json!({"decision": "ask"}));
    let asked = ask(&old.hooks, fetch()).await;
    let new = chat.turn("new").await;
    assert_eq!(judge(&new.hooks, fetch()).await, "allow");
    let evaluations = chat.evaluations();
    assert_eq!(judge(&old.hooks, fetch()).await, "refuse Stopped");
    let answer = soon("confirm", asked.confirm()).await;
    assert_eq!(answer, Err(ToolRefusal::Stopped));
    assert_eq!(chat.evaluations(), evaluations);
}

// p. One evaluation per tool id, name and input.

#[tokio::test]
async fn an_unchanged_repeat_is_not_evaluated_again() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Bypass,
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    let same = |command: &str| call_with_id("tool-1", "Bash", json!({"command": command}));
    let placeholder = |id: &str| call_with_id(id, "Bash", json!({"command": "ls a"}));
    for (call, evaluations) in [
        (same("ls a"), 1),
        (same("ls a"), 1),
        (same("ls b"), 2),
        (
            call_with_id("tool-1", "Read", json!({"command": "ls b"})),
            3,
        ),
        (
            call_with_id("tool-2", "Bash", json!({"command": "ls a"})),
            4,
        ),
        (bash("ls a"), 5),
        (bash("ls a"), 6),
        // Python's placeholder and an empty id name no call either.
        (placeholder("unknown"), 7),
        (placeholder("unknown"), 8),
        (placeholder(""), 9),
        (placeholder(""), 10),
    ] {
        assert_eq!(judge(&live.hooks, call).await, "allow", "{evaluations}");
        assert_eq!(chat.evaluations(), evaluations);
    }
    // A block is reused.
    chat.port
        .before_tool(json!({"decision": "block", "reason": HOOK_REASON}));
    for _ in 0..2 {
        assert_eq!(judge(&live.hooks, same("ls c")).await, "refuse Hook");
    }
    assert_eq!(chat.evaluations(), 11);
}

#[tokio::test]
async fn a_repeat_gets_the_whole_stored_answer() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Bypass,
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    let same = |id: &str| call_with_id(id, "WebFetch", json!({"url": "fixture"}));
    let replaced = json!({"url": "replaced"});

    chat.port
        .before_tool(json!({"decision": "modify", "modified_input": replaced}));
    for _ in 0..2 {
        let answer = gate(&live.hooks, same("tool-1")).await;
        assert!(
            matches!(&answer.gate, ToolGate::Allow(ToolInput::Replaced(input)) if *input == replaced),
            "{}",
            kind(&answer.gate)
        );
    }
    assert_eq!(chat.evaluations(), 1);

    chat.port.before_tool(json!({"decision": "ask"}));
    for _ in 0..2 {
        assert_eq!(judge(&live.hooks, same("tool-2")).await, "ask");
    }
    assert_eq!(chat.evaluations(), 2);

    // The context belongs to the first call only.
    chat.port
        .before_tool(json!({"decision": "allow", "context": "tool context"}));
    for expected in [Some("tool context"), None] {
        let answer = gate(&live.hooks, same("tool-3")).await;
        assert_eq!(kind(&answer.gate), "allow");
        assert_eq!(answer.context.take().as_deref(), expected);
    }
    assert_eq!(chat.evaluations(), 3);
}

#[tokio::test]
async fn two_equal_calls_at_once_share_a_replaced_input() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Bypass,
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    let same = || call_with_id("tool-1", "WebFetch", json!({"url": "fixture"}));
    let replaced = json!({"url": "replaced"});
    chat.port
        .before_tool(json!({"decision": "modify", "modified_input": replaced}));
    let hold = chat.port.hold(LifecycleEvent::BeforeTool);
    let first = start_call(&live.hooks, same()).await;
    hold.entered().await;
    let second = start_call(&live.hooks, same()).await;
    hold.release.notify_one();
    for answer in [joined(first).await, joined(second).await] {
        assert!(
            matches!(&answer.gate, ToolGate::Allow(ToolInput::Replaced(input)) if *input == replaced),
            "{}",
            kind(&answer.gate)
        );
    }
    assert_eq!(chat.evaluations(), 1);
}

#[tokio::test]
async fn two_equal_calls_at_once_share_one_evaluation_and_one_context() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Bypass,
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    let same = || call_with_id("tool-1", "WebFetch", json!({"url": "fixture"}));
    chat.port
        .before_tool(json!({"decision": "allow", "context": "tool context"}));
    let hold = chat.port.hold(LifecycleEvent::BeforeTool);
    let first = start_call(&live.hooks, same()).await;
    hold.entered().await;
    let second = start_call(&live.hooks, same()).await;
    hold.release.notify_one();
    let answers = [joined(first).await, joined(second).await];
    assert_eq!(
        answers.each_ref().map(|answer| kind(&answer.gate)),
        ["allow", "allow"]
    );
    assert_eq!(chat.evaluations(), 1);
    let contexts: Vec<String> = answers
        .into_iter()
        .filter_map(|answer| answer.context.take())
        .collect();
    assert_eq!(contexts, ["tool context"]);
}

/// T2: the waiting call evaluates again or refuses. It never hangs and never passes unevaluated.
#[tokio::test]
async fn dropping_a_shared_evaluation_never_lets_the_waiting_call_through() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Bypass,
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    let same = || call_with_id("tool-1", "WebFetch", json!({"url": "fixture"}));
    let hold = chat.port.hold(LifecycleEvent::BeforeTool);
    let first = start_call(&live.hooks, same()).await;
    hold.entered().await;
    let second = start_call(&live.hooks, same()).await;
    // A second evaluation would be refused, so an allow could only be an unevaluated pass.
    chat.port
        .before_tool(json!({"decision": "block", "reason": HOOK_REASON}));
    first.abort();
    assert!(first.await.expect_err("an aborted call").is_cancelled());
    let answer = kind(&joined(second).await.gate);
    assert!(answer.starts_with("refuse"), "{answer}");
}

#[tokio::test]
async fn a_failed_shared_evaluation_refuses_every_call_that_shares_it() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Bypass,
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    let same = || call_with_id("tool-1", "WebFetch", json!({"url": "fixture"}));
    chat.port.answer(
        LifecycleEvent::BeforeTool,
        LifecycleDecision::Blocked {
            reason: "the hook failed",
        },
    );
    let hold = chat.port.hold(LifecycleEvent::BeforeTool);
    let first = start_call(&live.hooks, same()).await;
    hold.entered().await;
    let second = start_call(&live.hooks, same()).await;
    hold.release.notify_one();
    for call in [first, second] {
        assert_eq!(kind(&joined(call).await.gate), "refuse HookFailed");
    }
}

// q. Queued context never reaches a cleared conversation or another session.

#[tokio::test]
async fn a_cleared_conversation_drops_queued_context() {
    for (end, session) in [
        ("control", SESSION),
        ("clear_chat", SESSION),
        ("delete_chat", SESSION),
        ("reset", SESSION),
        ("set_provider", SESSION),
        ("clear_chat", OTHER_SESSION),
        ("reset", OTHER_SESSION),
    ] {
        let mut chat = Chat::new(Setup::default());
        let first = chat.turn("first").await;
        chat.queue(&first.hooks, "queued before").await;
        chat.port.respond(
            LifecycleEvent::AfterTool,
            json!({"decision": "allow", "context": "queued late"}),
        );
        let late = soon("after_tool", first.hooks.after_tool(result("Read"))).await;
        match end {
            "control" => {}
            "reset" => {
                let reset = chat
                    .runtime
                    .reset_caller_conversation(&Caller::BreakGlass, CONVERSATION)
                    .await;
                assert_eq!(reset, Ok(true));
            }
            "set_provider" => {
                chat.dispatch(json!({
                    "type": end, "conversation_id": CONVERSATION, "provider": "codex",
                }))
                .await;
            }
            kind => {
                chat.dispatch(json!({"type": kind, "conversation_id": CONVERSATION}))
                    .await;
            }
        }
        // The old turn's context is dropped only now, so it must not reach the new conversation.
        drop(late);
        *chat.host.session.lock().expect("session") = session.into();
        let expected = (end == "control").then_some("queued before\n\nqueued late");
        let next = chat.turn("next").await;
        assert_eq!(next.injected.as_deref(), expected, "{end} {session}");
    }
}

// r. Two concurrent reports settle once.

#[tokio::test]
async fn two_concurrent_delivery_reports_settle_once() {
    let mut chat = Chat::new(Setup::default());
    chat.port.reserve.store(true, Ordering::SeqCst);
    let hold = Arc::new(Hold::default());
    *chat
        .port
        .acknowledgement_hold
        .lock()
        .expect("acknowledgement hold") = Some(Arc::clone(&hold));
    let live = chat.turn("turn").await;
    let reports = [live.hooks.clone(), live.hooks.clone()]
        .map(|hooks| tokio::spawn(async move { hooks.prompt_delivered().await }));
    hold.entered().await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    hold.release.notify_one();
    for report in reports {
        assert_eq!(joined(report).await, Ok(()));
    }
    assert_eq!(chat.port.acknowledged(), 1);
}

// s. A permission event approves nothing.

#[tokio::test]
async fn a_permission_event_may_refuse_and_never_approves() {
    let mut chat = Chat::new(Setup::default());
    let live = chat.turn("turn").await;
    let edit = || call_with_id("tool-1", "Edit", json!({"file_path": "src/a.rs"}));
    let report = async || {
        [
            soon("plan_permission", live.hooks.plan_permission("plan-1")).await,
            soon(
                "tool_permission",
                live.hooks.tool_permission("tool-1", "Edit"),
            )
            .await,
        ]
    };
    let answer = |decision: fn() -> LifecycleDecision| {
        for event in [
            LifecycleEvent::PlanPermissionRequest,
            LifecycleEvent::ToolPermissionRequest,
        ] {
            chat.port.answer(event, decision());
        }
    };

    answer(|| LifecycleDecision::Response(object(json!({"decision": "allow"}))));
    assert_eq!(report().await, [Ok(()), Ok(())]);
    assert_eq!(judge(&live.hooks, edit()).await, "ask");

    answer(|| LifecycleDecision::Blocked {
        reason: "the hook failed",
    });
    assert_eq!(
        report().await,
        [Ok(()), Ok(())],
        "a failure changes nothing"
    );

    answer(|| {
        LifecycleDecision::Response(object(json!({"decision": "block", "reason": HOOK_REASON})))
    });
    let refused = || Err(ToolRefusal::Hook(HOOK_REASON.into()));
    assert_eq!(report().await, [refused(), refused()]);
}

// t. Errors and debug text hold no input, output, context or path. The write guards' TRACE
// capture is in gsessions, because this crate logs nothing.

#[tokio::test]
async fn refusals_and_debug_text_hold_no_input_output_context_or_path() {
    let mut chat = Chat::new(Setup::default());
    let live = chat.turn("turn").await;
    let outside = chat.project.outside("secret-path.rs");
    let secret = call_with_id(
        "tool-1",
        "Write",
        json!({"file_path": outside, "content": "secret-input"}),
    );
    let call_text = format!("{secret:?}");
    chat.port
        .before_tool(json!({"decision": "allow", "context": "secret-context"}));
    let refused = gate(&live.hooks, secret).await;
    assert_eq!(kind(&refused.gate), "refuse OutsideProject");
    let refused_text = format!("{refused:?}");
    assert_eq!(refused.context.take().as_deref(), Some("secret-context"));

    let asked = ask(
        &live.hooks,
        call("WebFetch", json!({"url": "secret-input"})),
    )
    .await;
    let asked_text = format!("{asked:?}");
    let confirmed = soon("confirm", asked.confirm()).await;
    let output = ToolResult {
        response: "secret-output".into(),
        ..result("Read")
    };
    for text in [
        call_text,
        refused_text,
        asked_text,
        format!("{confirmed:?}"),
        format!("{output:?}"),
        format!("{:?}", live.hooks),
    ] {
        assert!(!text.is_empty());
        assert!(!text.contains("secret"), "{text}");
    }
}

// u. Plan mode by provider.

#[tokio::test]
async fn plan_mode_binds_claudes_shell_and_mcp_calls() {
    let mcp = |inner: Value| call("mcp__gobby__call_tool", inner);
    let write_row = || mcp(json!({"server_name": "fixture", "tool_name": "create_row"}));
    let nameless = || mcp(json!({"server_name": "fixture"}));
    let read_rows = || mcp(json!({"server_name": "fixture", "tool_name": "list_rows"}));

    let mut claude = Chat::new(Setup {
        mode: ChatMode::Plan,
        ..Setup::default()
    });
    let live = claude.turn("turn").await;
    for (call, expected) in [
        (write_row(), "refuse PlanMode"),
        (nameless(), "refuse PlanMode"),
        (read_rows(), "allow"),
        (bash("ls"), "refuse PlanMode"),
        (call("shell", json!({"command": "ls"})), "refuse PlanMode"),
        (
            call("shell", json!({"command": "gcode search-symbol name"})),
            "allow",
        ),
    ] {
        let label = format!("{} {}", call.name, call.input);
        assert_eq!(judge(&live.hooks, call).await, expected, "{label}");
    }

    for provider in ["codex", "grok", "droid"] {
        let mut chat = Chat::new(Setup {
            provider,
            mode: ChatMode::Plan,
            ..Setup::default()
        });
        let live = chat.turn("turn").await;
        for call in [write_row(), bash("ls")] {
            let name = call.name.clone();
            assert_eq!(judge(&live.hooks, call).await, "ask", "{provider} {name}");
        }
    }
}

// v. Paths.

#[tokio::test]
async fn every_target_is_resolved_before_it_is_compared() {
    let mut chat = Chat::new(Setup {
        metadata: allowing(&["tool:Edit"]),
        ..Setup::default()
    });
    #[cfg(unix)]
    {
        let root = chat.project.root();
        std::os::unix::fs::symlink(root.join("loop-b"), root.join("loop-a")).expect("create link");
        std::os::unix::fs::symlink(root.join("loop-a"), root.join("loop-b")).expect("create link");
    }
    let live = chat.turn("turn").await;
    let outside = chat.project.outside("new.rs");
    for (input, expected) in [
        (json!({"file_path": "src/new.rs"}), "allow"),
        (json!({"file_path": "src/../src/new.rs"}), "allow"),
        (
            json!({"file_path": "src/../../outside/new.rs"}),
            "refuse OutsideProject",
        ),
        (
            json!({"file_path": "missing/../../outside/new.rs"}),
            "refuse OutsideProject",
        ),
        #[cfg(unix)]
        (
            json!({"file_path": "linked/new.rs"}),
            "refuse OutsideProject",
        ),
        #[cfg(unix)]
        (
            json!({"file_path": "loop-a/new.rs"}),
            "refuse OutsideProject",
        ),
        (
            json!({"file_paths": ["src/new.rs", outside]}),
            "refuse OutsideProject",
        ),
        (
            json!({"changes": [{"path": "src/new.rs"}, {"path": outside}]}),
            "refuse OutsideProject",
        ),
    ] {
        let label = input.to_string();
        assert_eq!(
            judge(&live.hooks, call("Edit", input)).await,
            expected,
            "{label}"
        );
    }
}

// w. A confirmed question returns the input that was shown.

#[tokio::test]
async fn a_confirmed_question_returns_the_replaced_input() {
    let mut chat = Chat::new(Setup::default());
    let live = chat.turn("turn").await;
    let replaced = json!({"url": "replaced"});
    chat.port
        .before_tool(json!({"decision": "modify", "modified_input": replaced}));
    let asked = ask(&live.hooks, fetch()).await;
    assert_eq!(*asked.input(), replaced);
    assert_eq!(
        soon("confirm", asked.confirm()).await,
        Ok(ToolInput::Replaced(replaced))
    );
}

// x. Context order and the live-or-queued choice.

#[tokio::test]
async fn queued_context_comes_first_and_live_context_is_not_queued() {
    let mut chat = Chat::new(Setup::default());
    let first = chat.turn("first").await;
    let context = |text: &str| json!({"decision": "allow", "context": text});
    chat.port
        .respond(LifecycleEvent::AfterTool, context("sent live"));
    let taken = soon("after_tool", first.hooks.after_tool(result("Read"))).await;
    assert_eq!(taken.take().as_deref(), Some("sent live"));
    chat.port.before_tool(context("from before"));
    drop(gate(&first.hooks, fetch()).await);
    chat.queue(&first.hooks, "from after").await;
    chat.port
        .respond(LifecycleEvent::PreCompact, context("from compact"));
    drop(soon("pre_compact", first.hooks.pre_compact("auto")).await);
    chat.finish("first", first).await;

    chat.port
        .respond(LifecycleEvent::BeforeAgent, context("agent context"));
    let next = chat.turn("next").await;
    assert_eq!(
        next.injected.as_deref(),
        Some("from before\n\nfrom after\n\nfrom compact\n\nagent context")
    );
}

// y. `modify` needs an object.

#[tokio::test]
async fn modify_runs_an_object_and_refuses_anything_else() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Bypass,
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    for (response, expected) in [
        (
            json!({"decision": "modify", "modified_input": {"url": "replaced"}}),
            "allow replaced",
        ),
        (json!({"decision": "modify"}), "refuse HookFailed"),
        (
            json!({"decision": "modify", "modified_input": null}),
            "refuse HookFailed",
        ),
        (
            json!({"decision": "modify", "modified_input": "text"}),
            "refuse HookFailed",
        ),
    ] {
        chat.port.before_tool(response.clone());
        assert_eq!(judge(&live.hooks, fetch()).await, expected, "{response}");
    }
}

// z. Policy and mode.

#[tokio::test]
async fn a_structured_write_without_a_repository_root_is_refused_in_every_mode() {
    for mode in [ChatMode::Normal, ChatMode::Bypass, ChatMode::Plan] {
        let mut chat = Chat::new(Setup {
            mode,
            ..Setup::default()
        });
        *chat.host.policy.lock().expect("policy") = TurnPolicy::default();
        let live = chat.turn("turn").await;
        assert_eq!(
            judge(&live.hooks, write("src/new.rs")).await,
            "refuse OutsideProject",
            "{mode:?}"
        );
    }
}

/// T3: an unknown policy has no global rules, not the default ones.
#[tokio::test]
async fn an_unknown_policy_does_not_fall_back_to_the_default_rules() {
    for provider in ["claude", "codex"] {
        let mut chat = Chat::new(Setup {
            provider,
            ..Setup::default()
        });
        *chat.host.policy.lock().expect("policy") = TurnPolicy::default();
        let live = chat.turn("turn").await;
        let read = call("Read", json!({"file_path": "src/a.rs"}));
        assert_eq!(judge(&live.hooks, read).await, "ask", "{provider}");
    }
}

#[tokio::test]
async fn a_tool_approved_during_the_turn_is_not_asked_about_again() {
    let mut chat = Chat::new(Setup::default());
    let live = chat.turn("turn").await;
    assert_eq!(judge(&live.hooks, fetch()).await, "ask");
    chat.host.policy.lock().expect("policy").approved_tools = vec!["tool:WebFetch".into()];
    assert_eq!(judge(&live.hooks, fetch()).await, "allow");
}

#[tokio::test]
async fn a_switch_to_plan_during_the_turn_refuses_the_next_write() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Bypass,
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    assert_eq!(judge(&live.hooks, write("src/new.rs")).await, "allow");
    chat.set_mode("plan").await;
    assert_eq!(
        judge(&live.hooks, write("src/new.rs")).await,
        "refuse PlanMode"
    );
}

#[tokio::test]
async fn tool_events_carry_the_mode_read_when_they_fire() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Bypass,
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    chat.port.modes.lock().expect("modes").clear();
    for (mode, path) in [("bypass", "a"), ("plan", "b")] {
        chat.set_mode(mode).await;
        judge(&live.hooks, call("Read", json!({"file_path": path}))).await;
        drop(soon("after_tool", live.hooks.after_tool(result("Read"))).await);
    }
    let modes = chat.port.modes.lock().expect("modes").clone();
    assert_eq!(
        modes,
        [
            (LifecycleEvent::BeforeTool, Some("bypass".to_owned())),
            (LifecycleEvent::AfterTool, Some("bypass".to_owned())),
            (LifecycleEvent::BeforeTool, Some("plan".to_owned())),
            (LifecycleEvent::AfterTool, Some("plan".to_owned())),
        ]
    );
}

/// U1: an answer counts only for the mode it was given in.
#[tokio::test]
async fn a_repeat_after_a_mode_switch_is_evaluated_again() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Bypass,
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    let same = || call_with_id("tool-1", "Read", json!({"file_path": "a"}));
    assert_eq!(judge(&live.hooks, same()).await, "allow");
    chat.set_mode("plan").await;
    chat.port
        .before_tool(json!({"decision": "block", "reason": HOOK_REASON}));
    assert_eq!(judge(&live.hooks, same()).await, "refuse Hook");
    assert_eq!(chat.evaluations(), 2);
}

/// T1: the mode is read after the hook answers.
#[tokio::test]
async fn a_switch_to_plan_while_the_hook_runs_refuses_the_write() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Bypass,
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    let hold = chat.port.hold(LifecycleEvent::BeforeTool);
    let running = start_call(&live.hooks, write("src/new.rs")).await;
    hold.entered().await;
    chat.set_mode("plan").await;
    hold.release.notify_one();
    assert_eq!(kind(&joined(running).await.gate), "refuse PlanMode");
}

/// A stored answer belongs to the mode its event carried, not the mode read after the hook.
#[tokio::test]
async fn an_answer_that_outlives_its_mode_is_not_reused() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Bypass,
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    let same = || call_with_id("tool-1", "Read", json!({"file_path": "a"}));
    let hold = chat.port.hold(LifecycleEvent::BeforeTool);
    let running = start_call(&live.hooks, same()).await;
    hold.entered().await;
    chat.set_mode("plan").await;
    hold.release.notify_one();
    drop(joined(running).await);
    let before = chat.evaluations();
    chat.port
        .before_tool(json!({"decision": "block", "reason": HOOK_REASON}));
    assert_eq!(judge(&live.hooks, same()).await, "refuse Hook");
    assert_eq!(chat.evaluations(), before + 1);
}

#[tokio::test]
async fn an_equal_call_after_a_mode_switch_does_not_share_the_running_evaluation() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Bypass,
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    let same = || call_with_id("tool-1", "Read", json!({"file_path": "a"}));
    let hold = chat.port.hold(LifecycleEvent::BeforeTool);
    let first = start_call(&live.hooks, same()).await;
    hold.entered().await;
    chat.set_mode("plan").await;
    chat.port
        .before_tool(json!({"decision": "block", "reason": HOOK_REASON}));
    let second = start_call(&live.hooks, same()).await;
    hold.release.notify_one();
    drop(joined(first).await);
    assert_eq!(kind(&joined(second).await.gate), "refuse Hook");
}

#[tokio::test]
async fn a_switch_to_plan_while_asking_refuses_the_confirmed_write() {
    let mut chat = Chat::new(Setup::default());
    let live = chat.turn("turn").await;
    let asked = ask(&live.hooks, write("src/new.rs")).await;
    chat.set_mode("plan").await;
    let answer = soon("confirm", asked.confirm()).await;
    assert_eq!(answer, Err(ToolRefusal::PlanMode));
}

#[tokio::test]
async fn an_unsettled_mode_change_applies_the_plan_guards_and_the_normal_question() {
    let mut chat = Chat::new(Setup {
        mode: ChatMode::Bypass,
        ..Setup::default()
    });
    let live = chat.turn("turn").await;
    let other_server = || call("mcp__fixture__list_rows", json!({}));
    assert_eq!(judge(&live.hooks, other_server()).await, "allow");
    chat.config.fails.store(true, Ordering::SeqCst);
    chat.set_mode("plan").await;
    chat.port.modes.lock().expect("modes").clear();
    for (call, admitted, expected) in [
        (write("src/new.rs"), None, "refuse PlanMode"),
        (
            write(".gobby/plans/new.md"),
            Some("root/.gobby/plans/new.md"),
            "ask",
        ),
        (other_server(), None, "ask"),
    ] {
        if let Some(name) = admitted {
            let targets = [chat.project.resolved(name)];
            chat.port.admit(json!({"decision": "allow"}), &targets);
        }
        let label = format!("{} {}", call.name, call.input);
        assert_eq!(judge(&live.hooks, call).await, expected, "{label}");
    }
    // The rules judge an unsettled mode as plan mode.
    let plan = (LifecycleEvent::BeforeTool, Some("plan".to_owned()));
    assert_eq!(*chat.port.modes.lock().expect("modes"), vec![plan; 3]);
}
