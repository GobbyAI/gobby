//! The recorded `tool_call` messages against an external server, on one connection.

use std::sync::Mutex;

use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::project::GLOBAL_PROJECT_ID;
use gobby_daemon::mcp::registry::{ServerRow, write};
use gobby_daemon::mcp::resolve::AliasTable;
use gobby_daemon::mcp::ws_call::ToolCallWs;

use super::*;

const STDIO: &str = include_str!("../../../../tests/contracts/v3/mux_ws_tool_call_stdio.json");
const UNKNOWN: &str =
    include_str!("../../../../tests/contracts/v3/mux_ws_tool_call_unknown_server.json");

/// The frames a connection was sent.
#[derive(Default)]
struct Sent(Mutex<Vec<Value>>);

impl WsSender for Sent {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        let WsFrame::Text(text) = frame else {
            panic!("a tool result is a text frame")
        };
        let frame = serde_json::from_str(&text).expect("a JSON frame");
        self.0.lock().expect("sent frames").push(frame);
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _: u16, _: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        panic!("a tool call leaves its connection open")
    }
}

impl World {
    /// Adds the recorded server to the global project through the registry's own writer.
    async fn recorded_server(&self, name: &str) -> Result<()> {
        let server = ServerRow {
            id: Uuid::new_v4(),
            project_id: Uuid::parse_str(GLOBAL_PROJECT_ID)?,
            name: name.into(),
            transport: "stdio".into(),
            url: None,
            command: Some(FIXTURE.into()),
            args: Some(json!([])),
            env: Some(json!({
                "GDAEMON_MCP_FIXTURE_DIR": self.home.path(),
                "GDAEMON_MCP_FIXTURE_META": name,
            })),
            headers: None,
            enabled: true,
            description: None,
            requires_oauth: false,
            oauth_provider: None,
            connect_timeout: None,
            template_id: None,
            template_values: None,
            runtime_hook: None,
        };
        let created = self
            .db
            .transaction(None, async |transaction| {
                write::create(transaction, &server).await
            })
            .await?;
        assert!(created, "the recorded server is new");
        Ok(())
    }
}

/// The recorded request frame, and the recorded answer after the welcome.
fn recorded(contract: &str) -> (Value, Value) {
    let contract: Value = serde_json::from_str(contract).expect("a recording");
    let frame = |value: &Value| {
        serde_json::from_str(value.as_str().expect("a recorded frame")).expect("a JSON frame")
    };
    (
        frame(&contract["invocation"]["frames"][0]),
        frame(&contract["response"][1]),
    )
}

#[tokio::test]
async fn a_socket_call_reaches_an_external_server_and_names_a_missing_one() -> Result<()> {
    let world = World::new().await?;
    world.recorded_server("mux-stdio").await?;
    let port = ToolCallWs::new(world.entry(true).entry);
    let sent = Arc::new(Sent::default());
    let connection = WsConnection {
        id: WsConnectionId::new(1),
        caller: Caller::Browser {
            user_id: Uuid::from_u128(904).to_string(),
        },
        sender: sent.clone(),
    };
    for contract in [STDIO, UNKNOWN, STDIO] {
        let (frame, expected) = recorded(contract);
        port.handle(&connection, "tool_call", frame)
            .await
            .expect("the call answers");
        let answer = sent
            .0
            .lock()
            .expect("sent frames")
            .pop()
            .expect("one answer");
        assert_eq!(answer, expected);
    }
    assert!(sent.0.lock().expect("sent frames").is_empty());
    world.backend.shutdown().await;
    Ok(())
}

/// A known alias of the missing name is suggested on the REST call route, and never on the
/// socket.
#[tokio::test]
async fn only_the_rest_answer_suggests_a_server_for_a_missing_one() -> Result<()> {
    let aliases = AliasTable::bundled();
    let (alias, target) = aliases.entries().next().expect("a bundled alias");
    let world = World::new().await?;
    let missing = |project: &str, hint: &str| {
        json!({
            "success": false,
            "error": format!("Server '{alias}' not found in project scope {project}{hint}"),
            "error_code": "SERVER_NOT_FOUND",
            "server_name": alias,
            "tool_name": "echo",
        })
    };

    let entry = world.entry(true);
    let answer = call(&entry, PROJECT, alias, "echo", json!({}), None, 10.0).await;
    assert_eq!(
        answer.result,
        missing(&PROJECT.to_string(), &format!(". Did you mean '{target}'?"))
    );

    let port = ToolCallWs::new(world.entry(true).entry);
    let sent = Arc::new(Sent::default());
    let connection = WsConnection {
        id: WsConnectionId::new(1),
        caller: Caller::Browser {
            user_id: Uuid::from_u128(904).to_string(),
        },
        sender: sent.clone(),
    };
    let frame = json!({
        "type": "tool_call", "request_id": "fixture", "mcp": alias, "tool": "echo", "args": {},
    });
    port.handle(&connection, "tool_call", frame)
        .await
        .expect("the call answers");
    let answer = sent.0.lock().expect("sent frames").pop();
    assert_eq!(
        answer.expect("one answer")["result"],
        missing(GLOBAL_PROJECT_ID, "")
    );
    world.backend.shutdown().await;
    Ok(())
}
