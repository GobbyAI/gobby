use std::sync::{Arc, Mutex};

use chrono::Utc;
use gobby_chat::ws_config::ChatMode;
use gobby_chat::ws_decisions::{
    ChatDecision, DecisionError, DecisionHost, DecisionOutcome, DecisionRequest, PlanDecision,
    ToolDecision,
};
use gobby_chat::ws_heartbeat::{ChatRuntime, LiveConversation};
use gobby_core::admission::{Caller, Confinement};
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};

const CONVERSATION: &str = "fixture-conversation";
const SESSION: &str = "fixture-session";
const PROJECT: &str = "fixture-project";

#[derive(Default)]
struct Output(Mutex<Vec<Value>>);

impl WsSender for Output {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async move {
            if let WsFrame::Text(text) = frame {
                self.0
                    .lock()
                    .expect("replies")
                    .push(serde_json::from_str(&text).expect("JSON reply"));
            }
            Ok(())
        })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

fn connection(id: u64, project: &str) -> (WsConnection, Arc<Output>) {
    let output = Arc::new(Output::default());
    let connection = WsConnection {
        id: WsConnectionId::new(id),
        caller: Caller::BrowserConfined(Confinement {
            user_id: "fixture-user".into(),
            project_id: project.into(),
            session_id: None,
            run_id: None,
            expires_at: i64::MAX,
        }),
        sender: output.clone(),
    };
    (connection, output)
}

fn replies(output: &Output) -> Vec<Value> {
    std::mem::take(&mut *output.0.lock().expect("replies"))
}

async fn dispatch(runtime: &ChatRuntime, connection: &WsConnection, frame: Value) {
    let claim = runtime
        .claims()
        .iter()
        .find(|claim| frame["type"] == claim.message_type)
        .expect("decision claim");
    runtime
        .handle(connection, claim.message_type, frame)
        .await
        .expect("decision dispatch");
}

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!(
            "../../../tests/contracts/v3/chat_ws_",
            $name,
            ".json"
        ))
    };
}

fn decode(frame: &Value) -> Value {
    serde_json::from_str(frame.as_str().expect("recorded frame")).expect("recorded JSON")
}

async fn replay(recording: &str) -> (Vec<Value>, Vec<Value>) {
    let recording: Value = serde_json::from_str(recording).expect("recording JSON");
    let runtime = ChatRuntime::default();
    let (connection, output) = connection(1, PROJECT);
    for frame in recording["invocation"]["frames"]
        .as_array()
        .expect("recorded requests")
    {
        dispatch(&runtime, &connection, decode(frame)).await;
    }
    let expected = recording["response"]
        .as_array()
        .expect("recorded responses")
        .iter()
        .skip(1)
        .map(decode)
        .collect();
    (replies(&output), expected)
}

#[tokio::test]
async fn recorded_idle_answer_is_quiet() {
    let (actual, expected) = replay(fixture!("ask_user_response")).await;
    assert_eq!(actual, expected, "recorded idle answer");
}

#[tokio::test]
async fn recorded_idle_tool_approval_is_quiet() {
    let (actual, expected) = replay(fixture!("tool_approval_response")).await;
    assert_eq!(actual, expected, "recorded idle approval");
}

#[tokio::test]
async fn recorded_absent_plan_is_quiet() {
    let (actual, expected) = replay(fixture!("plan_approval_response_no_plan")).await;
    assert_eq!(actual, expected, "recorded absent plan");
}

#[tokio::test]
async fn recorded_plan_refuses_non_string_target() {
    let (actual, expected) = replay(fixture!("plan_approval_response_bad_target")).await;
    assert_eq!(actual, expected, "recorded plan target validation");
}

#[derive(Debug, PartialEq, Eq)]
enum Resolution {
    Answer(Value),
    Tool(ToolDecision),
    Plan(Option<String>),
}

#[derive(Default)]
struct HostState {
    calls: usize,
    resolutions: Vec<Resolution>,
}

#[derive(Default)]
struct Host(Mutex<HostState>);

impl DecisionHost for Host {
    fn resolve<'a>(
        &'a self,
        _caller: &'a Caller,
        request: DecisionRequest<'a>,
    ) -> BoxFut<'a, Result<DecisionOutcome, DecisionError>> {
        Box::pin(async move {
            let mut state = self.0.lock().expect("host state");
            state.calls += 1;
            if request.project_id != PROJECT
                || request.session_id != SESSION
                || request.conversation_id != Some(CONVERSATION)
            {
                return Ok(DecisionOutcome::Quiet);
            }
            let (resolution, expected_count, outcome) = match request.decision {
                ChatDecision::Answer {
                    tool_call_id: "question",
                    answers,
                } => (
                    Resolution::Answer(Value::Object(answers.clone())),
                    0,
                    DecisionOutcome::Quiet,
                ),
                ChatDecision::Tool {
                    tool_call_id: "permission",
                    decision,
                } => (Resolution::Tool(decision), 1, DecisionOutcome::Quiet),
                ChatDecision::Plan {
                    tool_call_id: Some("exit-plan"),
                    decision: PlanDecision::RequestChanges { feedback },
                } => (
                    Resolution::Plan(feedback.map(str::to_owned)),
                    2,
                    DecisionOutcome::ModeChanged(ChatMode::Plan),
                ),
                _ => return Ok(DecisionOutcome::Quiet),
            };
            if state.resolutions.len() != expected_count {
                return Ok(DecisionOutcome::Quiet);
            }
            state.resolutions.push(resolution);
            Ok(outcome)
        })
    }
}

fn live_runtime(host: Arc<Host>) -> ChatRuntime {
    let runtime = ChatRuntime::default().with_decision_host(host);
    runtime.register_conversation(
        CONVERSATION.into(),
        LiveConversation {
            session_id: SESSION.into(),
            project_id: PROJECT.into(),
            last_activity: Utc::now(),
        },
    );
    runtime
}

#[tokio::test]
async fn decisions_resolve_only_their_matching_pending_interaction() {
    let host = Arc::new(Host::default());
    let runtime = live_runtime(host.clone());
    let (owner, output) = connection(1, PROJECT);
    for frame in [
        json!({"type":"ask_user_response","conversation_id":CONVERSATION,"tool_call_id":"question","answers":{"Which?":"The first."}}),
        json!({"type":"ask_user_response","conversation_id":CONVERSATION,"tool_call_id":"question","answers":{"Which?":"Replay."}}),
        json!({"type":"tool_approval_response","conversation_id":CONVERSATION,"tool_call_id":"question","decision":"approve"}),
        json!({"type":"tool_approval_response","conversation_id":CONVERSATION,"tool_call_id":"permission","decision":"unknown"}),
        json!({"type":"plan_approval_response","conversation_id":CONVERSATION,"tool_call_id":"permission","decision":"request_changes","feedback":"Wrong gate."}),
        json!({"type":"plan_approval_response","conversation_id":CONVERSATION,"tool_call_id":"exit-plan","decision":"request_changes","feedback":"Add a check."}),
    ] {
        dispatch(&runtime, &owner, frame).await;
    }
    assert_eq!(
        host.0.lock().expect("host state").resolutions,
        [
            Resolution::Answer(json!({"Which?":"The first."})),
            Resolution::Tool(ToolDecision::Reject),
            Resolution::Plan(Some("Add a check.".into())),
        ]
    );
    assert_eq!(
        replies(&output),
        [json!({
            "type":"mode_changed","conversation_id":CONVERSATION,"mode":"plan","reason":"plan_changes_requested",
        })]
    );
}

#[tokio::test]
async fn foreign_conversation_decisions_cannot_reach_the_host() {
    let host = Arc::new(Host::default());
    let runtime = live_runtime(host.clone());
    let (foreign, output) = connection(1, "foreign-project");
    dispatch(&runtime, &foreign, json!({
        "type":"ask_user_response","conversation_id":CONVERSATION,"tool_call_id":"question","answers":{},
    })).await;
    assert!(replies(&output).is_empty());
    assert_eq!(host.0.lock().expect("host state").calls, 0);
}
