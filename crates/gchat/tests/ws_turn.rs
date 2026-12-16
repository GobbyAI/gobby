use std::sync::{Arc, Mutex};

use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_core::admission::Caller;
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::Value;

const SESSION: &str = "22222222-0000-4000-8000-000000000001";
const DELETED_SESSION: &str = "22222222-0000-4000-8000-000000000002";
const SESSION_REF: &str = "fixture-project#1";
const MESSAGE_ID: &str = "fixture-message";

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
    let bytes = frame
        .as_str()
        .expect("recorded frame")
        .replace("@session_id:deleted@", DELETED_SESSION)
        .replace("@uuid:2@", SESSION)
        .replace("@alias:1@", SESSION_REF)
        .replace("@alias:2@", MESSAGE_ID);
    serde_json::from_str(&bytes).expect("recorded JSON")
}

async fn dispatch(runtime: &ChatRuntime, connection: &WsConnection, frame: Value) {
    let claim = runtime
        .claims()
        .iter()
        .find(|claim| frame["type"] == claim.message_type)
        .expect("turn claim");
    runtime
        .handle(connection, claim.message_type, frame)
        .await
        .expect("turn dispatch");
}

async fn replay(recording: &str) -> (Vec<Value>, Vec<Value>) {
    let recording: Value = serde_json::from_str(recording).expect("recording JSON");
    let runtime = ChatRuntime::default();
    let output = Arc::new(Output::default());
    let connection = WsConnection {
        id: WsConnectionId::new(1),
        caller: Caller::BreakGlass,
        sender: output.clone(),
    };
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
    let actual = std::mem::take(&mut *output.0.lock().expect("replies"));
    (actual, expected)
}

#[tokio::test]
async fn recorded_claude_turn() {
    let (actual, expected) = replay(fixture!("chat_message_claude")).await;
    assert_eq!(actual, expected, "recorded Claude turn");
}

#[tokio::test]
async fn recorded_codex_turn() {
    let (actual, expected) = replay(fixture!("chat_message_codex")).await;
    assert_eq!(actual, expected, "recorded Codex turn");
}

#[tokio::test]
async fn recorded_grok_turn() {
    let (actual, expected) = replay(fixture!("chat_message_grok")).await;
    assert_eq!(actual, expected, "recorded Grok turn");
}

#[tokio::test]
async fn recorded_invalid_provider_refusal() {
    let (actual, expected) = replay(fixture!("chat_message_invalid_provider")).await;
    assert_eq!(actual, expected, "recorded invalid provider refusal");
}

#[tokio::test]
async fn recorded_idle_stop_is_quiet() {
    let (actual, expected) = replay(fixture!("stop_chat")).await;
    assert_eq!(actual, expected, "recorded idle stop");
}

#[tokio::test]
async fn recorded_idle_clear() {
    let (actual, expected) = replay(fixture!("clear_chat")).await;
    assert_eq!(actual, expected, "recorded idle clear");
}

#[tokio::test]
async fn recorded_delete_by_conversation() {
    let (actual, expected) = replay(fixture!("delete_chat")).await;
    assert_eq!(actual, expected, "recorded delete by conversation");
}

#[tokio::test]
async fn recorded_delete_with_durable_session() {
    let (actual, expected) = replay(fixture!("delete_chat_session")).await;
    assert_eq!(actual, expected, "recorded delete with durable session");
}
