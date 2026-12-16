use std::sync::{Arc, Mutex};

use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_core::admission::Caller;
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::Value;

const CONVERSATION: &str = "chat-ws-idle";

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!(
            "../../../tests/contracts/v3/chat_ws_",
            $name,
            ".json"
        ))
    };
}

#[derive(Default)]
struct Output(Mutex<Vec<Value>>);

impl WsSender for Output {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        let WsFrame::Text(text) = frame else {
            panic!("expected a text reply");
        };
        let value = serde_json::from_str(&text).expect("JSON WebSocket reply");
        self.0.lock().expect("reply log").push(value);
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        panic!("configuration must not close the WebSocket");
    }
}

async fn dispatch(runtime: &ChatRuntime, connection: &WsConnection, frame: Value) {
    let claim = runtime
        .claims()
        .iter()
        .find(|claim| frame["type"] == claim.message_type)
        .expect("recorded configuration message has an exact claim");
    runtime
        .handle(connection, claim.message_type, frame)
        .await
        .expect("configuration dispatch completed");
}

struct Replay {
    runtime: ChatRuntime,
    replies: Vec<Value>,
    expected: Vec<Value>,
}

async fn replay(recording: &str) -> Replay {
    let recording: Value = serde_json::from_str(recording).expect("recorded fixture JSON");
    let runtime = ChatRuntime::default();
    let output = Arc::new(Output::default());
    let connection = WsConnection {
        id: WsConnectionId::new(1),
        caller: Caller::BreakGlass,
        sender: output.clone(),
    };
    for frame in recording["invocation"]["frames"]
        .as_array()
        .expect("recorded request frames")
    {
        let encoded = frame.as_str().expect("encoded request");
        dispatch(
            &runtime,
            &connection,
            serde_json::from_str(encoded).expect("recorded request JSON"),
        )
        .await;
    }
    let expected: Vec<Value> = recording["response"]
        .as_array()
        .expect("recorded response frames")
        .iter()
        .skip(1) // The daemon, not a chat claim, sends connection_established.
        .map(|frame| {
            serde_json::from_str(frame.as_str().expect("encoded reply"))
                .expect("recorded reply JSON")
        })
        .collect();
    let replies = std::mem::take(&mut *output.0.lock().expect("reply log"));
    Replay {
        runtime,
        replies,
        expected,
    }
}

#[tokio::test]
async fn recorded_set_agent() {
    let result = replay(fixture!("set_agent")).await;
    assert_eq!(result.replies, result.expected, "recorded agent change");
}

#[tokio::test]
async fn recorded_set_mode() {
    let result = replay(fixture!("set_mode")).await;
    assert_eq!(result.replies, result.expected, "recorded mode reply");
    let mode = result
        .runtime
        .pending_configuration(CONVERSATION)
        .and_then(|pending| pending.mode);
    assert_eq!(mode.as_deref(), Some("plan"), "recorded mode is pending");
}

#[tokio::test]
async fn recorded_set_project() {
    let result = replay(fixture!("set_project")).await;
    assert_eq!(result.replies, result.expected, "recorded project switch");
}

#[tokio::test]
async fn recorded_set_provider() {
    let result = replay(fixture!("set_provider")).await;
    assert_eq!(result.replies, result.expected, "recorded provider switch");
}

#[tokio::test]
async fn recorded_set_worktree() {
    let result = replay(fixture!("set_worktree")).await;
    assert_eq!(result.replies, result.expected, "recorded worktree switch");
}
