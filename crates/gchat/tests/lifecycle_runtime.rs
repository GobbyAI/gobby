//! T3 (#26901 wave B): the chat runtime evaluates the hook pipeline's lifecycle port at each
//! web-chat lifecycle moment Python fires through `_fire_lifecycle`. Every row uses fixture hosts,
//! as the ws_turn and ws_decisions rows do, and a recording port that logs each evaluation in one
//! ordered log shared with the turn host and the socket.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::Utc;
use gobby_chat::lifecycle::{
    LifecycleDecision, LifecycleError, LifecycleEvent, LifecycleFuture, LifecyclePass,
    LifecyclePort, LifecycleSession, PromptDelivery,
};
use gobby_chat::turn_output::TurnStreamError;
use gobby_chat::ws_config::{ChatMode, LiveConfig};
use gobby_chat::ws_decisions::{
    ChatDecision, DecisionError, DecisionHost, DecisionOutcome, DecisionRequest,
};
use gobby_chat::ws_heartbeat::{ChatRuntime, LiveConversation};
use gobby_chat::ws_turn::{
    TurnChunk, TurnCompletion, TurnEnd, TurnHost, TurnIdentity, TurnOutput, TurnRequest,
    TurnSession,
};
use gobby_core::admission::{Caller, Confinement};
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

const SESSION: &str = "22222222-0000-4000-8000-000000000001";
const OTHER_SESSION: &str = "22222222-0000-4000-8000-000000000003";
const PROJECT: &str = "fixture-project";
const SHARED: &str = "shared";
const OTHER: &str = "other";
const BLOCK_REASON: &str = "blocked by a fixture lifecycle rule";
const PENDING_MESSAGE: &str = "fixture-pending-message";

/// One step of a turn, in the order the runtime, its hosts and the port took them.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Step {
    Prepared(String),
    Streamed(String),
    Done(String),
    Ended(String, TurnEnd),
    Lifecycle(LifecycleEvent, Uuid),
    Acknowledged(Uuid),
}

type Log = Arc<LogState>;

#[derive(Default)]
struct LogState {
    steps: Mutex<Vec<Step>>,
    stopped: Notify,
}

fn push(log: &Log, step: Step) {
    let stopped = matches!(step, Step::Lifecycle(LifecycleEvent::Stop, _));
    log.steps.lock().expect("log").push(step);
    if stopped {
        log.stopped.notify_one();
    }
}

fn steps(log: &Log) -> Vec<Step> {
    log.steps.lock().expect("log").clone()
}

/// The lifecycle evaluations in `log`, in order.
fn lifecycle(log: &Log) -> Vec<(LifecycleEvent, Uuid)> {
    steps(log)
        .into_iter()
        .filter_map(|step| match step {
            Step::Lifecycle(event, session) => Some((event, session)),
            _ => None,
        })
        .collect()
}

fn id(session: &str) -> Uuid {
    Uuid::parse_str(session).expect("fixture session id")
}

/// The recording port. It answers `Blocked` for `block`, and reserves one prompt delivery for
/// each `BeforeAgent` it evaluates.
struct Port {
    log: Log,
    block: Option<LifecycleEvent>,
}

impl LifecyclePort for Port {
    fn evaluate<'a>(
        &'a self,
        session: &'a LifecycleSession,
        event: LifecycleEvent,
        _data: Map<String, Value>,
        _deadline: Instant,
    ) -> LifecycleFuture<'a, LifecyclePass> {
        Box::pin(async move {
            push(&self.log, Step::Lifecycle(event, session.session_id));
            let decision = if self.block == Some(event) {
                LifecycleDecision::Blocked {
                    reason: BLOCK_REASON,
                }
            } else {
                LifecycleDecision::NoDecision
            };
            let prompt_delivery = (event == LifecycleEvent::BeforeAgent).then(|| {
                PromptDelivery::new(
                    session.session_id,
                    Map::new(),
                    vec![PENDING_MESSAGE.to_owned()],
                )
            });
            LifecyclePass {
                decision,
                prompt_delivery,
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
                push(&self.log, Step::Acknowledged(pending.session_id));
            }
            delivery.mark_acknowledged();
            Ok(())
        })
    }
}

fn port(log: &Log, block: Option<LifecycleEvent>) -> Arc<dyn LifecyclePort> {
    Arc::new(Port {
        log: Arc::clone(log),
        block,
    })
}

/// The socket: it keeps every frame and logs each terminal stream frame.
struct Output {
    frames: Mutex<Vec<Value>>,
    notify: Notify,
    log: Log,
}

impl WsSender for Output {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async move {
            if let WsFrame::Text(text) = frame {
                let value: Value = serde_json::from_str(&text).expect("JSON reply");
                if value["done"] == true {
                    let request = value["request_id"].as_str().unwrap_or_default();
                    push(&self.log, Step::Done(request.to_owned()));
                }
                self.frames.lock().expect("frames").push(value);
                self.notify.notify_one();
            }
            Ok(())
        })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

impl Output {
    fn frames(&self) -> Vec<Value> {
        self.frames.lock().expect("frames").clone()
    }

    /// Waits until a frame matches `ended`.
    async fn wait_for(&self, ended: impl Fn(&Value) -> bool) {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if self.frames.lock().expect("frames").iter().any(&ended) {
                    return;
                }
                self.notify.notified().await;
            }
        })
        .await
        .expect("terminal frame");
    }

    async fn wait_for_done(&self, request: &str) {
        self.wait_for(|frame| frame["done"] == true && frame["request_id"] == request)
            .await;
    }
}

/// The turn host: conversation `other` runs `OTHER_SESSION`, every other one runs `SESSION`.
/// A turn whose content is `block` streams until it is dropped.
struct Host {
    log: Log,
    started: Notify,
}

impl TurnHost for Host {
    fn resolve<'a>(
        &'a self,
        conversation: &'a str,
        _session_hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<TurnIdentity>, String>> {
        Box::pin(async move { Ok(Some(target(conversation))) })
    }

    fn prepare<'a>(&'a self, request: &'a TurnRequest) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            push(&self.log, Step::Prepared(request.request_id.clone()));
            Ok(TurnSession {
                config: LiveConfig {
                    mode: ChatMode::Normal,
                    provider: Some("claude".into()),
                    ..LiveConfig::default()
                },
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
            push(&self.log, Step::Streamed(request.request_id.clone()));
            if request.content == "block" {
                self.started.notify_one();
                std::future::pending::<()>().await;
            }
            output
                .chunk(TurnChunk {
                    content: "hello from the fixture agent".into(),
                    content_blocks: Vec::new(),
                })
                .await
                .map_err(|_| TurnStreamError::OutputClosed)?;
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
        target: &'a TurnIdentity,
        reason: TurnEnd,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            push(&self.log, Step::Ended(target.session_id.clone(), reason));
            Ok(())
        })
    }
}

fn target(conversation: &str) -> TurnIdentity {
    let session = if conversation == OTHER {
        OTHER_SESSION
    } else {
        SESSION
    };
    TurnIdentity {
        conversation_id: conversation.into(),
        project_id: PROJECT.into(),
        session_id: session.into(),
    }
}

struct Fixture {
    log: Log,
    host: Arc<Host>,
    runtime: ChatRuntime,
    connection: WsConnection,
    output: Arc<Output>,
}

/// A runtime over the fixture turn host, with the recording port when `port` is set.
fn fixture(port_block: Option<Option<LifecycleEvent>>) -> Fixture {
    let log = Log::default();
    let host = Arc::new(Host {
        log: Arc::clone(&log),
        started: Notify::new(),
    });
    let mut runtime = ChatRuntime::default().with_turn_host(host.clone());
    if let Some(block) = port_block {
        runtime = runtime.with_lifecycle(port(&log, block));
    }
    let output = Arc::new(Output {
        frames: Mutex::default(),
        notify: Notify::new(),
        log: Arc::clone(&log),
    });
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
    Fixture {
        log,
        host,
        runtime,
        connection,
        output,
    }
}

async fn dispatch(runtime: &ChatRuntime, connection: &WsConnection, frame: Value) {
    let claim = runtime
        .claims()
        .iter()
        .find(|claim| frame["type"] == claim.message_type)
        .expect("claim");
    runtime
        .handle(connection, claim.message_type, frame)
        .await
        .expect("dispatch");
}

fn turn(conversation: &str, request: &str, content: &str) -> Value {
    json!({
        "type": "chat_message", "conversation_id": conversation,
        "request_id": request, "content": content,
    })
}

impl Fixture {
    /// Runs one turn on `conversation` to its done frame.
    async fn finished_turn(&self, conversation: &str, request: &str) {
        dispatch(
            &self.runtime,
            &self.connection,
            turn(conversation, request, "hello"),
        )
        .await;
        self.output.wait_for_done(request).await;
    }

    /// Starts a turn on `conversation` that streams until it is stopped.
    async fn running_turn(&self, conversation: &str, request: &str) {
        dispatch(
            &self.runtime,
            &self.connection,
            turn(conversation, request, "block"),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(2), self.host.started.notified())
            .await
            .expect("stream running");
    }

    /// The steps after `Prepared(request)` and before `Streamed(request)`.
    fn before_stream(&self, request: &str) -> Vec<Step> {
        let all = steps(&self.log);
        let start = all
            .iter()
            .position(|step| *step == Step::Prepared(request.to_owned()))
            .expect("prepared");
        let end = all
            .iter()
            .position(|step| *step == Step::Streamed(request.to_owned()))
            .expect("streamed");
        all[start + 1..end].to_vec()
    }
}

/// C1 (FAIL at RED: the port is never called). A launched turn evaluates SessionStart and then
/// BeforeAgent before it streams; a turn on the reused session evaluates BeforeAgent only.
/// Python: _session_launch.py:310 (SessionStart), :121 (BeforeAgent). Rust: launch_turn
/// ws_turn.rs:330 after `host.prepare`; run_turn before `host.stream` (ws_turn.rs:643).
/// The `PromptDelivery` BeforeAgent reserves reaches the turn and is never acknowledged, until
/// CHAT-2's prompt-delivered contract exists (G-b).
#[tokio::test]
async fn a_launched_turn_evaluates_session_start_then_before_agent_before_it_streams() {
    let fixture = fixture(Some(None));

    // [new launch]
    fixture.finished_turn(SHARED, "first").await;
    assert_eq!(
        fixture.before_stream("first"),
        [
            Step::Lifecycle(LifecycleEvent::SessionStart, id(SESSION)),
            Step::Lifecycle(LifecycleEvent::BeforeAgent, id(SESSION)),
        ],
        "new launch"
    );

    // [reused session]
    fixture.finished_turn(SHARED, "second").await;
    assert_eq!(
        fixture.before_stream("second"),
        [Step::Lifecycle(LifecycleEvent::BeforeAgent, id(SESSION))],
        "reused session"
    );

    assert!(
        !steps(&fixture.log)
            .iter()
            .any(|step| matches!(step, Step::Acknowledged(_))),
        "the reserved delivery is never acknowledged: {:?}",
        steps(&fixture.log)
    );
}

/// C2 (FAIL at RED). A BeforeAgent the port blocks ends the turn without streaming.
/// Python: _lifecycle.py block path (the managed session's `_on_before_agent`). Rust: run_turn
/// before `host.stream` (ws_turn.rs:643).
#[tokio::test]
async fn a_blocked_before_agent_ends_the_turn_without_streaming() {
    let fixture = fixture(Some(Some(LifecycleEvent::BeforeAgent)));

    dispatch(
        &fixture.runtime,
        &fixture.connection,
        turn(SHARED, "blocked", "hello"),
    )
    .await;
    fixture
        .output
        .wait_for(|frame| {
            frame["request_id"] == "blocked"
                && (frame["done"] == true
                    || matches!(frame["type"].as_str(), Some("error" | "chat_error")))
        })
        .await;

    let all = steps(&fixture.log);
    assert!(
        all.contains(&Step::Lifecycle(LifecycleEvent::BeforeAgent, id(SESSION))),
        "BeforeAgent was evaluated: {all:?}"
    );
    assert!(
        !all.contains(&Step::Streamed("blocked".into())),
        "the blocked turn never streams: {all:?}"
    );
    assert!(
        !fixture
            .output
            .frames()
            .iter()
            .any(|frame| frame["type"] == "chat_stream" && frame["done"] == false),
        "no content reaches the socket: {:?}",
        fixture.output.frames()
    );
    assert!(fixture.output.frames().iter().any(|frame| {
        frame["type"] == "chat_error"
            && frame["code"] == "INTERNAL_ERROR"
            && frame["request_id"] == "blocked"
            && frame["error"] == BLOCK_REASON
    }));
}

/// C3 (FAIL at RED). A completed turn evaluates Stop after its done frame.
/// Python: _stream_events.py:458. Rust: run_turn after `output.done` (ws_turn.rs:656).
#[tokio::test]
async fn a_completed_turn_evaluates_stop_completed_after_done() {
    let fixture = fixture(Some(None));

    fixture.finished_turn(SHARED, "turn").await;
    let stop = Step::Lifecycle(LifecycleEvent::Stop, id(SESSION));
    let evaluated =
        tokio::time::timeout(Duration::from_secs(2), fixture.log.stopped.notified()).await;

    let all = steps(&fixture.log);
    assert!(evaluated.is_ok(), "Stop was never evaluated: {all:?}");
    let done = all
        .iter()
        .position(|step| *step == Step::Done("turn".into()))
        .expect("done frame");
    let stopped = all.iter().position(|step| *step == stop).expect("stop");
    assert!(done < stopped, "Stop follows the done frame: {all:?}");
}

/// C4 (FAIL at RED). stop_chat evaluates Interrupt (user stop) for each turn it stops: [one id]
/// the named conversation's turn only; [all] every turn the connection owns.
/// Python: session_lifecycle.py:59, :68. Rust: stop_turn ws_turn.rs:438-440.
#[tokio::test]
async fn stop_chat_evaluates_interrupt_user_stop_for_each_owned_turn() {
    let interrupts = |log: &Log| {
        let mut sessions: Vec<Uuid> = lifecycle(log)
            .into_iter()
            .filter(|(event, _)| *event == LifecycleEvent::Interrupt)
            .map(|(_, session)| session)
            .collect();
        sessions.sort();
        sessions
    };

    // [one id]
    let fixture = fixture(Some(None));
    fixture.running_turn(SHARED, "named").await;
    fixture.running_turn(OTHER, "kept").await;
    dispatch(
        &fixture.runtime,
        &fixture.connection,
        json!({"type": "stop_chat", "conversation_id": SHARED}),
    )
    .await;
    assert_eq!(interrupts(&fixture.log), [id(SESSION)], "one id");

    // [all]
    let fixture = self::fixture(Some(None));
    fixture.running_turn(SHARED, "first").await;
    fixture.running_turn(OTHER, "second").await;
    dispatch(
        &fixture.runtime,
        &fixture.connection,
        json!({"type": "stop_chat"}),
    )
    .await;
    let mut expected = vec![id(SESSION), id(OTHER_SESSION)];
    expected.sort();
    assert_eq!(interrupts(&fixture.log), expected, "all");
}

/// C5 (FAIL at RED). Clearing and deleting each evaluate SessionEnd for the conversation's live
/// session; a caller reset evaluates none. Python: _session.py:696, fired only from clear,
/// delete, idle cleanup and shutdown (session_lifecycle.py:134, :180, :241; server.py:768);
/// reset_chat_session (_streaming.py:442-448) only stops the runtime (chat_session.py:444),
/// lead 7775dccb. Rust: clean_turn ws_turn.rs:486 [clear, delete]; end_live_session
/// caller_turn.rs:226 [caller reset].
#[tokio::test]
async fn clear_and_delete_evaluate_session_end() {
    let session_ends = |log: &Log| -> Vec<Uuid> {
        lifecycle(log)
            .into_iter()
            .filter(|(event, _)| *event == LifecycleEvent::SessionEnd)
            .map(|(_, session)| session)
            .collect()
    };

    for kind in ["clear_chat", "delete_chat"] {
        let fixture = fixture(Some(None));
        fixture.finished_turn(SHARED, "turn").await;
        dispatch(
            &fixture.runtime,
            &fixture.connection,
            json!({"type": kind, "conversation_id": SHARED}),
        )
        .await;
        assert_eq!(session_ends(&fixture.log), [id(SESSION)], "{kind}");
    }

    // [caller reset]
    let fixture = fixture(Some(None));
    fixture.finished_turn(SHARED, "turn").await;
    assert_eq!(
        fixture
            .runtime
            .reset_caller_conversation(&Caller::BreakGlass, SHARED)
            .await,
        Ok(true)
    );
    assert_eq!(
        session_ends(&fixture.log),
        Vec::<Uuid>::new(),
        "caller reset"
    );
}

/// The decision host: a plan approval resolves the plan, every other decision is quiet.
struct Decisions;

struct NoPending;

impl DecisionHost for NoPending {
    fn resolve<'a>(
        &'a self,
        _: &'a Caller,
        _: DecisionRequest<'a>,
    ) -> BoxFut<'a, Result<DecisionOutcome, DecisionError>> {
        Box::pin(async { Ok(DecisionOutcome::NotPending) })
    }
}

#[tokio::test]
async fn late_decisions_send_no_notifications_or_mode_change() {
    let fixture = decisions("claude");
    let runtime = fixture.runtime.with_decision_host(Arc::new(NoPending));
    let mode = runtime.live_configuration(SHARED).unwrap().mode;
    for frame in [
        json!({"type":"ask_user_response", "conversation_id":SHARED,"tool_call_id":"q","answers":{}}),
        json!({"type":"tool_approval_response", "conversation_id":SHARED,"tool_call_id":"a","decision":"approve"}),
        json!({"type":"plan_approval_response", "conversation_id":SHARED,"tool_call_id":"p","decision":"approve"}),
    ] {
        dispatch(&runtime, &fixture.connection, frame).await;
    }
    assert!(lifecycle(&fixture.log).is_empty());
    assert_eq!(runtime.live_configuration(SHARED).unwrap().mode, mode);
}

impl DecisionHost for Decisions {
    fn resolve<'a>(
        &'a self,
        _caller: &'a Caller,
        request: DecisionRequest<'a>,
    ) -> BoxFut<'a, Result<DecisionOutcome, DecisionError>> {
        Box::pin(async move {
            Ok(match request.decision {
                ChatDecision::Plan { .. } => DecisionOutcome::PlanResolved {
                    mode: ChatMode::Normal,
                    notify_client: false,
                },
                _ => DecisionOutcome::Quiet,
            })
        })
    }
}

/// A runtime with one live `SHARED` conversation on `provider`, waiting on a plan.
fn decisions(provider: &str) -> Fixture {
    let fixture = fixture(None);
    let runtime = ChatRuntime::default()
        .with_decision_host(Arc::new(Decisions))
        .with_lifecycle(port(&fixture.log, None));
    runtime.register_configured_conversation(
        SHARED.into(),
        LiveConversation {
            project_id: PROJECT.into(),
            session_id: SESSION.into(),
            last_activity: Utc::now(),
        },
        LiveConfig {
            mode: ChatMode::Plan,
            provider: Some(provider.into()),
            ..LiveConfig::default()
        },
    );
    Fixture { runtime, ..fixture }
}

/// C6 (FAIL at RED). A resolved plan evaluates its resolution notification, except on AGY,
/// whose native hook ingress owns it. Python: plan_approval.py:88. Rust: resolve_decision
/// ws_decisions.rs ~190, after `PlanResolved`.
#[tokio::test]
async fn a_resolved_plan_evaluates_its_resolution_notification_except_for_agy() {
    let plan = json!({
        "type": "plan_approval_response", "conversation_id": SHARED,
        "tool_call_id": "exit-plan", "decision": "approve",
    });
    for (provider, expected) in [
        (
            "claude",
            vec![(LifecycleEvent::PlanResolutionNotification, id(SESSION))],
        ),
        ("agy", Vec::new()),
    ] {
        let fixture = decisions(provider);
        dispatch(&fixture.runtime, &fixture.connection, plan.clone()).await;
        assert_eq!(lifecycle(&fixture.log), expected, "{provider}");
    }
}

/// C7 (FAIL at RED). An ask-user answer and a tool approval answer each evaluate their
/// notification: [Answer] AskUserNotification, [Tool] ToolApprovalNotification.
/// Python: _interaction_responses.py:46, :72. Rust: resolve_decision ws_decisions.rs:175-189.
#[tokio::test]
async fn ask_user_and_tool_approval_answers_evaluate_their_notifications() {
    for (frame, event) in [
        (
            json!({
                "type": "ask_user_response", "conversation_id": SHARED,
                "tool_call_id": "question", "answers": {"choice": "yes"},
            }),
            LifecycleEvent::AskUserNotification,
        ),
        (
            json!({
                "type": "tool_approval_response", "conversation_id": SHARED,
                "tool_call_id": "permission", "decision": "approve",
            }),
            LifecycleEvent::ToolApprovalNotification,
        ),
    ] {
        let fixture = decisions("claude");
        dispatch(&fixture.runtime, &fixture.connection, frame).await;
        assert_eq!(lifecycle(&fixture.log), [(event, id(SESSION))], "{event:?}");
    }
}

/// C8 (PASS at RED and after). A runtime with no lifecycle port runs, completes and stops its
/// turns as it does today, and nothing is evaluated.
#[tokio::test]
async fn a_runtime_without_a_lifecycle_port_behaves_as_today() {
    let fixture = fixture(None);

    fixture.finished_turn(SHARED, "turn").await;
    fixture.running_turn(OTHER, "running").await;
    dispatch(
        &fixture.runtime,
        &fixture.connection,
        json!({"type": "stop_chat", "conversation_id": OTHER}),
    )
    .await;

    assert_eq!(
        steps(&fixture.log),
        [
            Step::Prepared("turn".into()),
            Step::Streamed("turn".into()),
            Step::Done("turn".into()),
            Step::Prepared("running".into()),
            Step::Streamed("running".into()),
            Step::Done("running".into()),
            Step::Ended(OTHER_SESSION.into(), TurnEnd::Stop),
        ]
    );
    assert!(fixture.output.frames().iter().any(|frame| {
        frame["request_id"] == "running" && frame["done"] == true && frame["interrupted"] == true
    }));
}
