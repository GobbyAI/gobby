use std::sync::{Arc, Mutex};

use gobby_chat::ws_heartbeat::ChatRuntime;
use gobby_core::admission::Caller;
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::Value;

const OBSERVED_SESSION: &str = "11111111-0000-4000-8000-000000000001";
const SOURCE_SESSION: &str = "11111111-0000-4000-8000-000000000002";
const QUEUED_MESSAGE: &str = "11111111-0000-4000-8000-000000000003";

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
            panic!("observation claims send JSON text");
        };
        let value = serde_json::from_str(&text).expect("JSON WebSocket reply");
        self.0.lock().expect("reply log").push(value);
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        panic!("observation claims keep the connection open");
    }
}

fn decode_frame(encoded: &Value, replacements: &[(&str, &str)]) -> Value {
    let mut frame = encoded.as_str().expect("encoded fixture frame").to_owned();
    for (alias, id) in replacements {
        frame = frame.replace(alias, id);
    }
    serde_json::from_str(&frame).expect("recorded frame JSON")
}

struct Replay {
    replies: Vec<Value>,
    expected: Vec<Value>,
}

async fn replay(recording: &str, reply_aliases: &[(&str, &str)]) -> Replay {
    let fixture: Value = serde_json::from_str(recording).expect("recorded fixture JSON");
    let runtime = ChatRuntime::default();
    let output = Arc::new(Output::default());
    let connection = WsConnection {
        id: WsConnectionId::new(1),
        caller: Caller::BreakGlass,
        sender: output.clone(),
    };

    for encoded in fixture["invocation"]["frames"]
        .as_array()
        .expect("request frames")
    {
        let frame = decode_frame(
            encoded,
            &[
                ("@session_id:observed@", OBSERVED_SESSION),
                ("@session_id:source@", SOURCE_SESSION),
            ],
        );
        let claim = runtime
            .claims()
            .iter()
            .find(|claim| frame["type"] == claim.message_type)
            .expect("recorded observation message has an exact claim");
        runtime
            .handle(&connection, claim.message_type, frame)
            .await
            .expect("observation dispatch completed");
    }
    let expected = fixture["response"]
        .as_array()
        .expect("recorded response frames")
        .iter()
        .skip(1) // The daemon sends connection_established.
        .map(|encoded| decode_frame(encoded, reply_aliases))
        .collect();
    let replies = std::mem::take(&mut *output.0.lock().expect("reply log"));
    Replay { replies, expected }
}

#[tokio::test]
async fn recorded_attach_to_session() {
    let result = replay(
        fixture!("attach_to_session"),
        &[("@uuid:2@", OBSERVED_SESSION)],
    )
    .await;
    assert_eq!(result.replies, result.expected, "recorded attach metadata");
}

#[tokio::test]
async fn recorded_detach_from_session() {
    let result = replay(fixture!("detach_from_session"), &[]).await;
    assert_eq!(result.replies, result.expected, "recorded detach reply");
}

#[tokio::test]
async fn recorded_continue_in_chat() {
    // Terminal continuation retains the durable source, destination and conversation ID.
    let result = replay(
        fixture!("continue_in_chat"),
        &[("@uuid:2@", SOURCE_SESSION)],
    )
    .await;
    assert_eq!(
        result.replies, result.expected,
        "recorded mode_changed before session_continued"
    );
}

#[tokio::test]
async fn recorded_send_to_cli_session() {
    let result = replay(
        fixture!("send_to_cli_session"),
        &[("@uuid:2@", QUEUED_MESSAGE), ("@uuid:3@", OBSERVED_SESSION)],
    )
    .await;
    assert_eq!(
        result.replies, result.expected,
        "recorded queued CLI message"
    );
}
