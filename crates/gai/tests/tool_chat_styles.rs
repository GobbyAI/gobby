use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gobby_ai::llm::tool_chat::mcp_server::ToolRuntimeMcpServer;
use gobby_core::ai::generation::{ToolCall, ToolError, ToolExecutor, ToolLoopLimits, ToolSchema};
use serde_json::{Value, json};

#[derive(Default)]
struct Catalog(AtomicUsize);

impl ToolExecutor for Catalog {
    fn schemas(&self) -> Vec<ToolSchema> {
        vec![ToolSchema {
            name: "lookup".into(),
            description: "Read a synthetic catalog entry".into(),
            parameters: json!({"type": "object"}),
        }]
    }

    fn execute(&self, call: &ToolCall) -> Result<String, ToolError> {
        self.0.fetch_add(1, Ordering::Relaxed);
        let entry = call.arguments["entry"]
            .as_str()
            .ok_or_else(|| ToolError::new("missing catalog entry"))?;
        Ok(format!("catalog entry: {entry}"))
    }
}

const IO_TIMEOUT: Duration = Duration::from_secs(3);

async fn post(address: SocketAddr, authorization: Option<&str>, body: Vec<u8>) -> (u16, Vec<u8>) {
    let authorization = authorization
        .map(|value| format!("Authorization: {value}\r\n"))
        .unwrap_or_default();
    tokio::task::spawn_blocking(move || {
        let mut stream = TcpStream::connect_timeout(&address, IO_TIMEOUT).unwrap();
        stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
        write!(
            stream,
            "POST /mcp HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\
             Content-Type: application/json\r\n{authorization}Content-Length: {}\r\n\r\n",
            body.len()
        )
        .unwrap();
        let sent = stream.write_all(&body);
        let mut response = Vec::new();
        let received = stream.read_to_end(&mut response);
        let boundary = response
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .unwrap();
        let head = std::str::from_utf8(&response[..boundary]).unwrap();
        let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
        // An early refusal may close the connection while the request is still being sent.
        if status == 200 {
            sent.unwrap();
            received.unwrap();
        }
        (status, response[boundary + 4..].to_vec())
    })
    .await
    .unwrap()
}

async fn rpc(server: &ToolRuntimeMcpServer, request: Value) -> Value {
    let (status, body) = post(
        server.address(),
        Some(server.authorization_header()),
        serde_json::to_vec(&request).unwrap(),
    )
    .await;
    assert_eq!(status, 200);
    serde_json::from_slice(&body).unwrap()
}

fn lookup(id: u32) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {
        "name": "lookup", "arguments": {"entry": "fixture"}
    }})
}

#[tokio::test]
async fn loopback_mcp_server_matches_python() {
    let catalog = Arc::new(Catalog::default());
    let limits = ToolLoopLimits {
        max_tool_calls: 1,
        max_turns: Some(1),
        ..ToolLoopLimits::default()
    };
    let startup = ToolRuntimeMcpServer::start(catalog.clone(), limits).await;
    assert!(
        startup.is_ok(),
        "loopback server startup: {:?}",
        startup.as_ref().err()
    );
    let server = startup.unwrap();
    let address = server.address();
    assert_eq!(address.ip(), Ipv4Addr::LOCALHOST);
    assert_ne!(address.port(), 0);

    let initialize = json!({"jsonrpc": "2.0", "id": "init", "method": "initialize"});
    let (status, _) = post(address, None, serde_json::to_vec(&initialize).unwrap()).await;
    assert_eq!(status, 401);
    let (status, _) = post(
        address,
        Some("Bearer fixture-wrong"),
        b"broken json".to_vec(),
    )
    .await;
    assert_eq!(status, 401);
    let initialized = rpc(&server, initialize).await;
    assert_eq!(
        initialized,
        json!({"jsonrpc": "2.0", "id": "init", "result": {
            "protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
            "serverInfo": {"name": "gobby-tool-loop", "version": "1.0.0"}
        }})
    );
    let listed = rpc(
        &server,
        json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
    )
    .await;
    assert_eq!(
        listed["result"]["tools"],
        json!([{
            "name": "lookup", "description": "Read a synthetic catalog entry",
            "inputSchema": {"type": "object"}
        }])
    );

    let (status, _) = post(
        address,
        Some(server.authorization_header()),
        vec![b' '; 1024 * 1024 + 1],
    )
    .await;
    assert_eq!(status, 413);
    let first = rpc(&server, lookup(3)).await;
    assert_eq!(
        first["result"],
        json!({"content": [
        {"type": "text", "text": "catalog entry: fixture"}
    ], "isError": false})
    );
    let call_limit = rpc(&server, lookup(4)).await;
    assert_eq!(
        call_limit["result"],
        json!({"content": [
        {"type": "text", "text": "[error: max_tool_calls exhausted before tool execution]"}
    ], "isError": true})
    );
    server.record_turn();
    let turn_limit = rpc(&server, lookup(5)).await;
    assert_eq!(
        turn_limit["result"],
        json!({"content": [
        {"type": "text", "text": "[error: max_turns exhausted before tool execution]"}
    ], "isError": true})
    );
    assert_eq!(catalog.0.load(Ordering::Relaxed), 1);

    tokio::time::timeout(IO_TIMEOUT, server.stop())
        .await
        .unwrap()
        .unwrap();
    assert!(TcpStream::connect_timeout(&address, IO_TIMEOUT).is_err());
}
