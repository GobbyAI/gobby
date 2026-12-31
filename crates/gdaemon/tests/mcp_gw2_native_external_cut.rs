use std::io::ErrorKind;
use std::net::TcpListener;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::{
    WebSocketStream, tungstenite::Message, tungstenite::client::IntoClientRequest,
};

use crate::common::gw2_harness::{
    GatewayHarness, LEG_FREE_EXTERNAL_FIXTURE, NATIVE_EXTERNAL_FIXTURE, RECORDING_SERVER,
    RECORDING_TOOL, SEED_PROJECT_ID,
};
use crate::mcp_gw2_agent::{CALL_PATH, NOTHING, assert_completed, counts, events, mark, post};

use super::external_harness;

#[test]
fn native_external_mcp_keeps_python_chat_on_the_bridged_socket() {
    let harness = external_harness(&[NATIVE_EXTERNAL_FIXTURE]);
    let before = mark(&harness);
    let python = harness.backend_log().len();
    let child_calls = harness.recorded_calls().len();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a WebSocket client runtime");
    runtime.block_on(async {
        let mut socket = open_public_socket(&harness).await;
        socket
            .send(Message::text(
                json!({"type": "detach_from_session", "session_id": SEED_PROJECT_ID}).to_string(),
            ))
            .await
            .expect("send a chat observation frame");
        assert_eq!(
            read_frame(&mut socket).await,
            json!({"type": "detach_from_session_result", "session_id": SEED_PROJECT_ID}),
            "the unclaimed chat observation reaches the Python WS handler"
        );
        socket
            .send(Message::text(
                json!({"type": "tool_call", "request_id": "external-bridged", "mcp": RECORDING_SERVER,
                    "tool": RECORDING_TOOL, "args": {"payload": "bridged result"}})
                .to_string(),
            ))
            .await
            .expect("send the external tool frame on the same socket");
        let reply = read_frame(&mut socket).await;
        assert_eq!(reply["type"], "tool_result", "{reply}");
        assert_eq!(reply["request_id"], "external-bridged", "{reply}");
        assert_eq!(reply["result"]["content"][0]["text"], "bridged result", "{reply}");
        assert_eq!(reply["result"]["isError"], false, "{reply}");
    });
    assert_eq!(
        &harness.recorded_calls()[child_calls..],
        &[json!({"payload": "bridged result"})]
    );
    assert_eq!(
        harness.backend_log()[python..]
            .iter()
            .filter(|event| event["event"] == "websocket_bridge")
            .count(),
        1,
        "one Python WebSocket leg carried the chat observation"
    );
    for event in ["context_request", "op", "call_request", "dispatch"] {
        assert!(
            events(&harness, &before, event).is_empty(),
            "Python tool event: {event}"
        );
    }
}

#[test]
fn a_served_leg_free_socket_calls_the_native_external_backend() {
    let harness = external_harness(&[LEG_FREE_EXTERNAL_FIXTURE]);
    assert_eq!(
        harness.execute(
            "INSERT INTO mcp_servers (id, name, project_id, transport, command, args) \
             VALUES ($1::text::uuid, $2, $3::text::uuid, 'stdio', \
                     '/nonexistent/socket-project-peer', '[]'::jsonb)",
            &[
                &uuid::Uuid::new_v4().to_string(),
                &RECORDING_SERVER,
                &SEED_PROJECT_ID,
            ],
        ),
        1,
        "the selected project shadows the global recording server",
    );
    let before = mark(&harness);
    let python = harness.backend_log().len();
    let child_calls = harness.recorded_calls().len();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a WebSocket client runtime");
    let reply = runtime.block_on(async {
        let mut socket = open_public_socket(&harness).await;
        socket
            .send(Message::text(
                json!({
                    "type": "tool_call",
                    "request_id": "external-cut",
                    "mcp": RECORDING_SERVER,
                    "tool": RECORDING_TOOL,
                    "args": {"payload": "socket result"},
                    "project_id": SEED_PROJECT_ID,
                    "session_id": "ignored-session-selector",
                })
                .to_string(),
            ))
            .await
            .expect("send the external call");
        read_frame(&mut socket).await
    });
    assert_eq!(reply["type"], "tool_result", "{reply}");
    assert_eq!(reply["request_id"], "external-cut", "{reply}");
    assert_eq!(
        reply["result"]["content"][0]["text"], "socket result",
        "{reply}"
    );
    assert_eq!(reply["result"]["isError"], false, "{reply}");
    assert_eq!(harness.recorded_calls().len(), child_calls + 1);
    assert!(
        harness.backend_log()[python..]
            .iter()
            .all(|event| event["event"] != "websocket_bridge"),
        "the public upgrade opened a Python WebSocket leg",
    );
    for event in ["context_request", "op", "call_request", "dispatch"] {
        assert!(
            events(&harness, &before, event).is_empty(),
            "the socket call reached Python: {event}",
        );
    }
}

async fn open_public_socket(harness: &GatewayHarness) -> WebSocketStream<TcpStream> {
    let (front, _, _, _, _) = harness.replay_target();
    let address = front.trim_start_matches("http://").trim_end_matches('/');
    let mut request = format!("ws://{address}/ws")
        .into_client_request()
        .expect("a public WebSocket request");
    request.headers_mut().insert(
        "authorization",
        format!("Bearer {}", harness.operator_key())
            .parse()
            .expect("the fixture operator key is a header value"),
    );
    let (mut socket, _) = timeout(Duration::from_secs(10), async {
        let stream = TcpStream::connect(address).await?;
        tokio_tungstenite::client_async(request, stream).await
    })
    .await
    .expect("the public WebSocket answers")
    .expect("the operator's WebSocket upgrades");
    assert_eq!(
        read_frame(&mut socket).await["type"],
        "connection_established"
    );
    socket
}

async fn read_frame(socket: &mut WebSocketStream<TcpStream>) -> Value {
    let message = timeout(Duration::from_secs(10), socket.next())
        .await
        .expect("the public WebSocket sends a frame")
        .expect("the public WebSocket stays open")
        .expect("a valid WebSocket frame");
    serde_json::from_str(message.to_text().expect("a text frame")).expect("a JSON frame")
}

#[test]
fn an_unbound_operator_mcp_wrapper_serves_an_external_call_natively() {
    let harness = external_harness(&[NATIVE_EXTERNAL_FIXTURE]);
    let transport_session = harness.mcp_session();
    let before = mark(&harness);
    let python = harness.backend_log().len();
    let child_calls = harness.recorded_calls().len();
    let payload = "sessionless wrapper";
    let reply = harness.mcp_tool(
        &transport_session,
        "call_tool",
        json!({
            "server_name": RECORDING_SERVER,
            "tool_name": RECORDING_TOOL,
            "arguments": {"payload": payload},
        }),
    );
    assert!(!reply["isError"].as_bool().unwrap_or(false), "{reply}");
    assert!(
        reply["content"][0]["text"]
            .as_str()
            .is_some_and(|text| text.contains(payload)),
        "{reply}",
    );
    let recorded = harness.recorded_calls();
    assert_eq!(&recorded[child_calls..], &[json!({"payload": payload})]);
    assert_no_python_rest_call(&harness, python, &["/mcp"]);
    for event in ["context_request", "op", "call_request", "dispatch"] {
        assert!(
            events(&harness, &before, event).is_empty(),
            "unexpected {event}"
        );
    }
}

#[test]
fn break_glass_external_rest_uses_the_native_backend_in_the_requested_scope() {
    let harness = external_harness(&[NATIVE_EXTERNAL_FIXTURE]);
    let project_peer = "fixture-project-peer";
    let project_server_id = uuid::Uuid::new_v4().to_string();
    assert_eq!(
        harness.execute(
            "INSERT INTO mcp_servers (id, name, project_id, transport, command, args) \
             SELECT $1::text::uuid, $2, $3::text::uuid, transport, command, args \
             FROM mcp_servers WHERE name = $4",
            &[
                &project_server_id,
                &project_peer,
                &SEED_PROJECT_ID,
                &RECORDING_SERVER,
            ],
        ),
        1,
    );
    let headers = [("x-gobby-break-glass", harness.break_glass())];
    let before = mark(&harness);
    let python = harness.backend_log().len();
    let child_calls = harness.recorded_calls().len();

    let global = post(
        &harness,
        CALL_PATH,
        &headers,
        &json!({
            "server_name": RECORDING_SERVER,
            "tool_name": RECORDING_TOOL,
            "arguments": {"payload": "global peer"},
        }),
    );
    assert_completed(&global, "global peer");
    assert_no_python_rest_call(&harness, python, &[CALL_PATH]);

    let by_id = |scope| {
        post(
            &harness,
            CALL_PATH,
            &headers,
            &json!({
                "server_id": project_server_id,
                "tool_name": RECORDING_TOOL,
                "project_id": scope,
                "arguments": {"payload": "project peer by id"},
            }),
        )
    };
    assert_eq!(
        by_id(gobby_core::project::GLOBAL_PROJECT_ID),
        (
            200,
            json!({
                "success": false,
                "error": format!("Unknown MCP server: '{project_server_id}'"),
            }),
        ),
        "a project server ID is invisible in global scope",
    );
    assert_completed(&by_id(SEED_PROJECT_ID), "project peer by id");

    let per_tool = format!("/api/mcp/{project_peer}/tools/{RECORDING_TOOL}");
    let project = post(
        &harness,
        &per_tool,
        &[
            ("x-gobby-break-glass", harness.break_glass()),
            ("x-gobby-project-id", SEED_PROJECT_ID.to_owned()),
        ],
        &json!({"payload": "project peer by route"}),
    );
    assert_completed(&project, "project peer by route");

    let recorded = harness.recorded_calls();
    assert_eq!(recorded.len(), child_calls + 3);
    assert_eq!(recorded[child_calls]["payload"], "global peer");
    assert_no_python_rest_call(&harness, python, &[CALL_PATH, &per_tool]);
    for event in ["context_request", "op", "call_request", "dispatch"] {
        assert!(
            events(&harness, &before, event).is_empty(),
            "unexpected {event}"
        );
    }
}

#[test]
fn break_glass_external_rest_refuses_wrapper_context_and_does_not_start_oauth() {
    let harness = external_harness(&[NATIVE_EXTERNAL_FIXTURE]);
    let remote = TcpListener::bind(("127.0.0.1", 0)).expect("an isolated OAuth peer");
    remote.set_nonblocking(true).expect("a nonblocking peer");
    let url = format!("http://{}/mcp", remote.local_addr().expect("peer address"));
    let oauth_name = "fixture-break-glass-oauth";
    assert_eq!(
        harness.execute(
            "INSERT INTO mcp_servers (id, name, project_id, transport, url, requires_oauth) \
             VALUES ($1::text::uuid, $2, $3::text::uuid, 'http', $4, true)",
            &[
                &uuid::Uuid::new_v4().to_string(),
                &oauth_name,
                &gobby_core::project::GLOBAL_PROJECT_ID,
                &url,
            ],
        ),
        1,
    );
    let before = mark(&harness);
    let python = harness.backend_log().len();
    let per_tool = format!("/api/mcp/{RECORDING_SERVER}/tools/{RECORDING_TOOL}");
    let args = json!({"payload": "must not dispatch"});
    let body = json!({
        "server_name": RECORDING_SERVER,
        "tool_name": RECORDING_TOOL,
        "arguments": args,
    });
    let mut headers = vec![
        ("x-gobby-break-glass", harness.break_glass()),
        ("x-gobby-mcp-wrapper-protocol-version", "1".into()),
    ];
    for (path, body) in [(CALL_PATH, &body), (&per_tool, &args)] {
        let (status, reply) = post(&harness, path, &headers, body);
        assert_eq!(status, 409, "{path}: {reply}");
        assert_eq!(reply["detail"]["error_code"], "SESSION_REQUIRED", "{reply}");
    }
    headers.push(("x-gobby-terminal-context", "{}".into()));
    for (path, body) in [(CALL_PATH, &body), (&per_tool, &args)] {
        let (status, reply) = post(&harness, path, &headers, body);
        assert_eq!(status, 403, "{path}: {reply}");
        assert_eq!(
            reply["code"], "session_requires_bound_credential",
            "{reply}"
        );
    }
    let oauth = format!("/api/mcp/{oauth_name}/tools/{RECORDING_TOOL}");
    let (status, reply) = post(
        &harness,
        &oauth,
        &[("x-gobby-break-glass", harness.break_glass())],
        &args,
    );
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["success"], false, "{reply}");
    let connection = remote.accept().expect_err("no OAuth peer connection");
    assert_eq!(connection.kind(), ErrorKind::WouldBlock);
    assert_no_python_rest_call(&harness, python, &[CALL_PATH, &per_tool, &oauth]);
    assert_eq!(counts(&harness, &before), NOTHING);
}

fn assert_no_python_rest_call(harness: &GatewayHarness, start: usize, paths: &[&str]) {
    let log = harness.backend_log();
    assert!(
        log[start..].iter().all(|event| {
            event["event"] != "request"
                || event["path"]
                    .as_str()
                    .is_none_or(|path| !paths.contains(&path))
        }),
        "an external REST call reached Python",
    );
}
