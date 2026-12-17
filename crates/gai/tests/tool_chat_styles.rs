use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gobby_ai::llm::tool_chat::codex::{CodexToolChatRequest, run_codex_tool_chat};
use gobby_ai::llm::tool_chat::dispatch::run_tool_chat_candidates;
use gobby_ai::llm::tool_chat::droid::{
    DroidToolChatRequest, DroidToolChatSession, DroidToolChatStream, run_droid_tool_chat,
};
use gobby_ai::llm::tool_chat::grok::{
    GrokToolChatOutcome, GrokToolChatOutput, GrokToolChatSessionLog, run_grok_tool_chat,
};
use gobby_ai::llm::tool_chat::mcp_server::ToolRuntimeMcpServer;
use gobby_core::ai::generation::{
    StopReason, ToolCall, ToolError, ToolExecutor, ToolLoopLimits, ToolPolicy, ToolSchema,
};
use gobby_core::ai_types::AiError;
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

#[tokio::test]
async fn codex_style_matches_python() {
    let catalog = Arc::new(Catalog::default());
    let (outbound, mut requests) = tokio::sync::mpsc::channel::<Value>(8);
    let (responses, inbound) = tokio::sync::mpsc::channel(8);
    let request = CodexToolChatRequest {
        prompt: "Read catalog entry A".into(),
        system_prompt: Some("Use the catalog".into()),
        project_path: Some("/synthetic/repo".into()),
        model: Some("fixture-model".into()),
        reasoning_effort: Some("low".into()),
        limits: ToolLoopLimits {
            max_turns: None,
            max_tool_calls: 2,
            ..ToolLoopLimits::default()
        },
    };

    let peer = async {
        let thread = requests.recv().await?;
        responses
            .send(
                json!({"jsonrpc":"2.0", "id":thread["id"], "result":{"thread":{"id":"thread-a"}}}),
            )
            .await
            .ok()?;
        let turn = requests.recv().await?;
        for response in [
            json!({"jsonrpc":"2.0", "id":turn["id"], "result":{"turn":{"id":"turn-a"}}}),
            json!({"jsonrpc":"2.0", "id":"call-a", "method":"item/tool/call", "params":{
                "threadId":"thread-a", "turnId":"turn-a", "tool":"lookup", "arguments":{"entry":"A"}
            }}),
            json!({"jsonrpc":"2.0", "id":17, "method":"item/tool/call", "params":{
                "threadId":"thread-a", "turnId":"turn-a", "tool":"lookup", "arguments":{}
            }}),
        ] {
            responses.send(response).await.ok()?;
        }
        let success = requests.recv().await?;
        let failure = requests.recv().await?;
        for response in [
            json!({"jsonrpc":"2.0", "method":"rawResponse/completed", "params":{"threadId":"thread-a", "turnId":"turn-a"}}),
            json!({"jsonrpc":"2.0", "method":"item/completed", "params":{
                "threadId":"thread-a", "turnId":"turn-a", "item":{"type":"agentMessage", "text":"Looking up A."}
            }}),
            json!({"jsonrpc":"2.0", "method":"turn/completed", "params":{
                "turn":{"id":"other-turn", "threadId":"other-thread", "status":"completed"}
            }}),
            json!({"jsonrpc":"2.0", "method":"item/completed", "params":{
                "threadId":"thread-a", "turnId":"turn-a", "item":{"content":[{"type":"output_text", "text":"Found A."}]}
            }}),
            json!({"jsonrpc":"2.0", "method":"turn/completed", "params":{
                "threadId":"thread-a", "turn":{"id":"turn-a", "status":"completed"}
            }}),
        ] {
            responses.send(response).await.ok()?;
        }
        Some([thread, turn, success, failure])
    };

    let (outcome, frames) = tokio::time::timeout(IO_TIMEOUT, async {
        tokio::join!(
            run_codex_tool_chat(catalog.clone(), request, outbound, inbound),
            peer
        )
    })
    .await
    .expect("fixture exchange is bounded");
    assert!(outcome.is_ok(), "Codex exchange failed: {outcome:?}");
    let outcome = outcome.unwrap();
    let [thread, turn, success, failure] = frames.expect("complete JSON-RPC exchange");
    assert_eq!(
        thread,
        json!({"jsonrpc":"2.0", "id":1, "method":"thread/start", "params":{
            "cwd":"/synthetic/repo", "model":"fixture-model", "approvalPolicy":"never", "sandbox":"read-only",
            "ephemeral":true, "experimentalRawEvents":true, "dynamicTools":[{
                "type":"function", "name":"lookup", "description":"Read a synthetic catalog entry", "inputSchema":{"type":"object"}
            }]
        }})
    );
    assert_eq!(
        turn,
        json!({"jsonrpc":"2.0", "id":2, "method":"turn/start", "params":{
            "threadId":"thread-a", "effort":"low", "input":[
                {"type":"text", "text":"Use the catalog"}, {"type":"text", "text":"Read catalog entry A"}
            ]
        }})
    );
    assert_eq!(
        success,
        json!({"jsonrpc":"2.0", "id":"call-a", "result":{
            "success":true, "contentItems":[{"type":"inputText", "text":"catalog entry: A"}]
        }})
    );
    assert_eq!(
        failure,
        json!({"jsonrpc":"2.0", "id":17, "result":{
            "success":false, "contentItems":[{"type":"inputText", "text":"[error: missing catalog entry]"}]
        }})
    );
    assert_eq!(outcome.text, "Found A.");
    assert_eq!(outcome.turns, 1);
    assert_eq!(outcome.calls_used, 2);
    assert_eq!(outcome.stop_reason, StopReason::Completed);
    assert_eq!(catalog.0.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn codex_style_keeps_notifications_before_turn_start_reply() {
    let catalog = Arc::new(Catalog::default());
    let (outbound, mut requests) = tokio::sync::mpsc::channel(5);
    let (responses, inbound) = tokio::sync::mpsc::channel(5);
    let request = CodexToolChatRequest {
        prompt: "Summarize the catalog".into(),
        system_prompt: None,
        project_path: None,
        model: None,
        reasoning_effort: None,
        limits: ToolLoopLimits {
            max_turns: None,
            ..ToolLoopLimits::default()
        },
    };
    for frame in [
        json!({"jsonrpc":"2.0", "id":1, "result":{"thread":{"id":"thread-a"}}}),
        json!({"jsonrpc":"2.0", "method":"rawResponse/completed", "params":{"threadId":"thread-a", "turnId":"turn-a"}}),
        json!({"jsonrpc":"2.0", "method":"item/completed", "params":{
            "threadId":"thread-a", "turnId":"turn-a", "delta":"Catalog summarized.",
            "item":{"content":"Stale text"}
        }}),
        json!({"jsonrpc":"2.0", "method":"turn/completed", "params":{
            "threadId":"thread-a", "turn":{"id":"turn-a", "status":"completed"}
        }}),
        json!({"jsonrpc":"2.0", "id":2, "result":{"turn":{"id":"turn-a"}}}),
    ] {
        responses.try_send(frame).unwrap();
    }
    drop(responses);

    let outcome = tokio::time::timeout(
        IO_TIMEOUT,
        run_codex_tool_chat(catalog.clone(), request, outbound, inbound),
    )
    .await
    .expect("fixture exchange is bounded")
    .expect("early completion is retained");
    assert_eq!(outcome.text, "Catalog summarized.");
    assert_eq!(outcome.stop_reason, StopReason::Completed);
    assert_eq!(outcome.turns, 1);
    assert_eq!(catalog.0.load(Ordering::Relaxed), 0);
    assert_eq!(requests.try_recv().unwrap()["method"], "thread/start");
    assert_eq!(requests.try_recv().unwrap()["method"], "turn/start");
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
async fn codex_style_rejects_a_non_string_method_on_a_matching_reply_id() {
    let (outbound, mut requests) = tokio::sync::mpsc::channel(2);
    let (responses, inbound) = tokio::sync::mpsc::channel(1);
    responses
        .try_send(json!({
            "jsonrpc":"2.0", "id":1, "method":false, "result":{"thread":{"id":"thread-a"}}
        }))
        .unwrap();
    drop(responses);
    let request = CodexToolChatRequest {
        prompt: "Summarize the catalog".into(),
        system_prompt: None,
        project_path: None,
        model: None,
        reasoning_effort: None,
        limits: ToolLoopLimits::default(),
    };

    let error = run_codex_tool_chat(Arc::new(Catalog::default()), request, outbound, inbound)
        .await
        .expect_err("a malformed request cannot establish the thread");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert_eq!(requests.try_recv().unwrap()["method"], "thread/start");
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
async fn codex_style_interrupts_before_dispatching_over_budget() {
    let catalog = Arc::new(Catalog::default());
    let (outbound, mut requests) = tokio::sync::mpsc::channel(8);
    let (responses, inbound) = tokio::sync::mpsc::channel(8);
    let request = CodexToolChatRequest {
        prompt: "Read catalog entry A".into(),
        system_prompt: None,
        project_path: None,
        model: None,
        reasoning_effort: Some("auto".into()),
        limits: ToolLoopLimits {
            max_turns: None,
            max_tool_calls: 1,
            ..ToolLoopLimits::default()
        },
    };

    for frame in [
        json!({"jsonrpc":"2.0", "id":1, "result":{"thread":{"id":"thread-a"}}}),
        json!({"jsonrpc":"2.0", "id":2, "result":{"turn":{"id":"turn-a"}}}),
        json!({"jsonrpc":"2.0", "id":"foreign", "method":"item/tool/call", "params":{
            "threadId":"thread-a", "turnId":"other-turn", "tool":"lookup", "arguments":{"entry":"foreign"}
        }}),
        json!({"jsonrpc":"2.0", "id":"first", "method":"item/tool/call", "params":{
            "threadId":"thread-a", "turnId":"turn-a", "tool":"lookup", "arguments":{"entry":"A"}
        }}),
        json!({"jsonrpc":"2.0", "method":"rawResponse/completed", "params":{"threadId":"thread-a", "turnId":"turn-a"}}),
        json!({"jsonrpc":"2.0", "id":"second", "method":"item/tool/call", "params":{
            "threadId":"thread-a", "turnId":"turn-a", "tool":"lookup", "arguments":{"entry":"B"}
        }}),
        json!({"jsonrpc":"2.0", "id":3, "result":{}}),
        json!({"jsonrpc":"2.0", "method":"turn/completed", "params":{
            "threadId":"thread-a", "turn":{"id":"turn-a", "status":"interrupted"}
        }}),
    ] {
        responses.try_send(frame).unwrap();
    }

    let outcome = tokio::time::timeout(
        IO_TIMEOUT,
        run_codex_tool_chat(catalog.clone(), request, outbound, inbound),
    )
    .await
    .expect("fixture exchange is bounded")
    .expect("budget stop returns an outcome");
    assert_eq!(outcome.stop_reason, StopReason::MaxToolCalls);
    assert_eq!(outcome.calls_used, 1);
    assert_eq!(catalog.0.load(Ordering::Relaxed), 1);
    assert!(outcome.text.is_empty());
    let _thread = requests.try_recv().unwrap();
    let turn = requests.try_recv().unwrap();
    assert!(turn["params"].get("effort").is_none());
    let foreign = requests.try_recv().unwrap();
    assert_eq!(foreign["error"]["code"], -32602);
    assert_eq!(foreign["id"], "foreign");
    let first = requests.try_recv().unwrap();
    assert_eq!(first["result"]["success"], true);
    let interrupt = requests.try_recv().unwrap();
    assert_eq!(
        interrupt,
        json!({"jsonrpc":"2.0", "id":3, "method":"turn/interrupt", "params":{
            "threadId":"thread-a", "turnId":"turn-a"
        }})
    );
    let second = requests.try_recv().unwrap();
    assert_eq!(
        second,
        json!({"jsonrpc":"2.0", "id":"second", "result":{
            "success":false, "contentItems":[{"type":"inputText", "text":"[error: max_tool_calls exhausted before tool execution]"}]
        }})
    );
    assert!(requests.try_recv().is_err());
}

#[tokio::test]
async fn droid_style_matches_python() {
    let catalog = Arc::new(Catalog::default());
    let (outbound, mut requests) = tokio::sync::mpsc::channel::<String>(8);
    let (responses, inbound) = tokio::sync::mpsc::channel(8);
    let (connection, mcp) = tokio::sync::oneshot::channel::<DroidToolChatSession>();
    let request = DroidToolChatRequest {
        prompt: "Read catalog entry A".into(),
        system_prompt: Some("Use the catalog".into()),
        limits: ToolLoopLimits {
            max_turns: None,
            max_tool_calls: 1,
            ..ToolLoopLimits::default()
        },
    };
    let exchange = |session| {
        assert!(connection.send(session).is_ok());
        DroidToolChatStream { outbound, inbound }
    };
    let peer = async {
        let session = mcp.await.ok()?;
        let line = requests.recv().await?;
        let request: Value = serde_json::from_str(&line).expect("valid JSON-RPC request");
        responses
            .send(format!(
                "{}\n",
                droid_notification(json!({
                    "type":"droid_working_state_changed", "newState":"executing_tool"
                }))
            ))
            .await
            .ok()?;
        let mut tool_request = lookup(1);
        tool_request["params"]["arguments"]["entry"] = json!("A");
        let (status, body) = post(
            session.address,
            Some(session.authorization_header()),
            serde_json::to_vec(&tool_request).unwrap(),
        )
        .await;
        for frame in [
            json!({"jsonrpc":"2.0", "factoryApiVersion":"1.0.0", "factoryProtocolVersion":"1.131.0",
                "type":"response", "id":request["id"], "result":{"messageId":"fixture-message"}}),
            json!({"jsonrpc":"2.0", "factoryProtocolVersion":"1.131.0", "type":"response",
                "id":request["id"], "error":{"code":-32000, "message":"stale duplicate"}}),
            droid_notification(json!({"type":"create_message", "message":{
                "role":"assistant", "content":[{"type":"text", "text":"Found "}, {"type":"text", "text":"A."}]
            }})),
            droid_notification(json!({"type":"droid_working_state_changed", "newState":"idle"})),
        ] {
            responses.send(format!("{frame}\n")).await.ok()?;
        }
        Some((session.address, line, request, status, body))
    };
    let (outcome, transcript) = tokio::time::timeout(IO_TIMEOUT, async {
        tokio::join!(
            run_droid_tool_chat(catalog.clone(), request, exchange),
            peer
        )
    })
    .await
    .expect("fixture exchange is bounded");
    assert!(outcome.is_ok(), "Droid exchange failed: {outcome:?}");
    let outcome = outcome.unwrap();
    let (address, line, request, status, body) = transcript.expect("complete fixture exchange");
    assert!(line.ends_with('\n'));
    assert_eq!(
        request,
        json!({
            "jsonrpc":"2.0", "factoryApiVersion":"1.0.0", "factoryProtocolVersion":"1.131.0",
            "type":"request", "id":"1", "method":"droid.add_user_message",
            "params":{"text":"Use the catalog\n\nRead catalog entry A"}
        })
    );
    assert_eq!(status, 200);
    let reply: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(reply["result"]["content"][0]["text"], "catalog entry: A");
    assert_eq!(catalog.0.load(Ordering::Relaxed), 1);
    assert_eq!(outcome.text, "Found A.");
    assert_eq!(outcome.turns, 1);
    assert_eq!(outcome.calls_used, 1);
    assert_eq!(outcome.stop_reason, StopReason::Completed);
    assert!(TcpStream::connect_timeout(&address, IO_TIMEOUT).is_err());
}

fn droid_notification(notification: Value) -> Value {
    json!({
        "jsonrpc":"2.0", "factoryApiVersion":"1.0.0", "factoryProtocolVersion":"1.131.0",
        "type":"notification", "method":"droid.session_notification", "params":{"notification":notification}
    })
}

#[tokio::test]
async fn droid_style_interrupts_on_a_refused_mcp_reservation() {
    let catalog = Arc::new(Catalog::default());
    let (outbound, mut requests) = tokio::sync::mpsc::channel::<String>(4);
    let (responses, inbound) = tokio::sync::mpsc::channel(4);
    let (connection, mcp) = tokio::sync::oneshot::channel::<DroidToolChatSession>();
    let request = DroidToolChatRequest {
        prompt: "Read one catalog entry".into(),
        system_prompt: None,
        limits: ToolLoopLimits {
            max_turns: None,
            max_tool_calls: 1,
            ..ToolLoopLimits::default()
        },
    };
    let exchange = |session| {
        assert!(connection.send(session).is_ok());
        DroidToolChatStream { outbound, inbound }
    };
    let peer = async {
        let session = mcp.await.ok()?;
        let line = requests.recv().await?;
        let prompt: Value = serde_json::from_str(&line).unwrap();
        for frame in [
            json!({"jsonrpc":"2.0", "factoryProtocolVersion":"1.131.0", "type":"response",
                "id":prompt["id"], "result":{"messageId":"fixture-message"}}),
            droid_notification(
                json!({"type":"droid_working_state_changed", "newState":"executing_tool"}),
            ),
        ] {
            responses.send(format!("{frame}\n")).await.ok()?;
        }
        let mut replies = Vec::new();
        for id in [1, 2] {
            let (status, body) = post(
                session.address,
                Some(session.authorization_header()),
                serde_json::to_vec(&lookup(id)).unwrap(),
            )
            .await;
            assert_eq!(status, 200);
            replies.push(serde_json::from_slice::<Value>(&body).unwrap());
        }
        let line = requests.recv().await?;
        let interrupt: Value = serde_json::from_str(&line).unwrap();
        for frame in [
            json!({"jsonrpc":"2.0", "factoryProtocolVersion":"1.131.0", "type":"response", "id":interrupt["id"], "result":{}}),
            droid_notification(json!({"type":"droid_working_state_changed", "newState":"idle"})),
        ] {
            responses.send(format!("{frame}\n")).await.ok()?;
        }
        Some((interrupt, replies))
    };
    let (outcome, transcript) = tokio::time::timeout(IO_TIMEOUT, async {
        tokio::join!(
            run_droid_tool_chat(catalog.clone(), request, exchange),
            peer
        )
    })
    .await
    .expect("fixture exchange is bounded");
    let outcome = outcome.expect("budget refusal returns a stopped outcome");
    let (interrupt, replies) = transcript.expect("an interrupt followed the MCP refusal");
    assert_eq!(
        interrupt,
        json!({
            "jsonrpc":"2.0", "factoryApiVersion":"1.0.0", "factoryProtocolVersion":"1.131.0",
            "type":"request", "id":"2", "method":"droid.interrupt_session", "params":{}
        })
    );
    assert_eq!(replies[0]["result"]["isError"], false);
    assert_eq!(replies[1]["result"]["isError"], true);
    assert_eq!(
        replies[1]["result"]["content"][0]["text"],
        "[error: max_tool_calls exhausted before tool execution]"
    );
    assert_eq!(outcome.calls_used, 1);
    assert_eq!(catalog.0.load(Ordering::Relaxed), 1);
    assert_eq!(outcome.stop_reason, StopReason::MaxToolCalls);
    assert!(outcome.text.is_empty());
}

#[tokio::test]
async fn droid_style_terminates_on_disabled_native_interactions() {
    for method in ["droid.request_permission", "droid.ask_user"] {
        let (outbound, mut requests) = tokio::sync::mpsc::channel::<String>(2);
        let (responses, inbound) = tokio::sync::mpsc::channel(5);
        let request = DroidToolChatRequest {
            prompt: "Read a catalog entry".into(),
            system_prompt: None,
            limits: ToolLoopLimits::default(),
        };
        for frame in [
            json!({"jsonrpc":"2.0", "factoryProtocolVersion":"1.131.0", "type":"response", "id":"1", "result":{}}),
            droid_notification(json!({"type":"droid_working_state_changed", "newState":"working"})),
            json!({"jsonrpc":"2.0", "factoryProtocolVersion":"1.131.0", "type":"request", "id":"peer", "method":method, "params":{}}),
            droid_notification(json!({"type":"create_message", "message":{
                "role":"assistant", "content":[{"type":"text", "text":"Ignored after refusal"}]
            }})),
            droid_notification(json!({"type":"droid_working_state_changed", "newState":"idle"})),
        ] {
            responses.try_send(format!("{frame}\n")).unwrap();
        }
        drop(responses);
        let error = tokio::time::timeout(
            IO_TIMEOUT,
            run_droid_tool_chat(Arc::new(Catalog::default()), request, |_| {
                DroidToolChatStream { outbound, inbound }
            }),
        )
        .await
        .expect("fixture exchange is bounded")
        .expect_err("disabled native interaction is terminal");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        let prompt: Value = serde_json::from_str(&requests.try_recv().unwrap()).unwrap();
        assert_eq!(prompt["method"], "droid.add_user_message");
        let refusal: Value = serde_json::from_str(&requests.try_recv().unwrap()).unwrap();
        assert_eq!(refusal["id"], "peer");
        assert_eq!(refusal["error"]["code"], -32000);
        assert!(requests.try_recv().is_err());
    }
}

#[tokio::test]
async fn grok_style_matches_python() {
    let policy = grok_policy();
    let expected_policy = policy.clone();
    let result = run_grok_tool_chat(policy, |policy| async move {
        assert_eq!(policy, expected_policy);
        let update = |title| {
            json!({"method":"session/update", "params":{"update":{
                "sessionUpdate":"tool_call", "title":title,
            }}})
            .to_string()
        };
        Ok(GrokToolChatOutput {
            result: json!({"text":"  Found A.  ", "sessionId":"fixture", "stopReason":"EndTurn"})
                .to_string(),
            session_log: Some(GrokToolChatSessionLog {
                session_id: "fixture".into(),
                signals: Some(json!({"toolCallCount":9, "turnCount":3}).to_string()),
                updates: vec![
                    "malformed".into(),
                    update("gcode search"),
                    update("gcode grep"),
                    update("gcode search"),
                ],
            }),
        })
    })
    .await;
    assert_eq!(
        result.ok(),
        Some(GrokToolChatOutcome {
            text: "Found A.".into(),
            stop_reason: Some(StopReason::Completed),
            tool_use_count: 3,
            tools: [("gcode grep".into(), 1), ("gcode search".into(), 2)].into(),
            turns: Some(3),
        })
    );
}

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

mod claude {
    use std::future::{Future, poll_fn};
    use std::net::Shutdown;
    use std::sync::{Mutex, mpsc};
    use std::task::Poll;

    use gobby_ai::llm::tool_chat::claude::{
        ClaudeToolChatAnswer, ClaudeToolChatCompletion, ClaudeToolChatRequest,
        ClaudeToolChatSession, ClaudeToolInvocation, run_claude_tool_chat,
    };
    use gobby_core::ai::generation::StopReason;
    use gobby_core::ai_types::TokenUsage;
    use tokio::sync::oneshot;

    use super::*;

    fn request(max_tool_calls: usize) -> ClaudeToolChatRequest {
        ClaudeToolChatRequest {
            prompt: "Read the synthetic catalog entry".into(),
            system_prompt: Some("Use the supplied catalog".into()),
            model: Some("requested-model".into()),
            reasoning_effort: Some("auto".into()),
            limits: ToolLoopLimits {
                max_turns: Some(2),
                max_tool_calls,
                ..ToolLoopLimits::default()
            },
        }
    }

    async fn exchange_call(session: &ClaudeToolChatSession, id: u32) -> Value {
        let (status, response) = post(
            session.address,
            Some(session.authorization_header()),
            serde_json::to_vec(&lookup(id)).unwrap(),
        )
        .await;
        assert_eq!(status, 200);
        serde_json::from_slice(&response).unwrap()
    }

    fn expected_trace() -> Vec<ClaudeToolInvocation> {
        vec![ClaudeToolInvocation {
            tool_name: "lookup".into(),
            arguments: json!({"entry": "fixture"}),
            result_size_bytes: "catalog entry: fixture".len(),
            ok: true,
        }]
    }

    #[tokio::test]
    async fn claude_style_matches_python() {
        let executor = Arc::new(Catalog::default());
        let result = run_claude_tool_chat(executor.clone(), request(1), |session| async move {
            assert_eq!(session.server_name, "repo");
            assert_eq!(session.allowed_tools, ["mcp__repo__lookup"]);
            assert_eq!(session.address.ip(), Ipv4Addr::LOCALHOST);
            assert_eq!(session.request.prompt, "Read the synthetic catalog entry");
            assert_eq!(
                session.request.system_prompt.as_deref(),
                Some("Use the supplied catalog")
            );
            assert_eq!(session.request.reasoning_effort, None);
            assert_eq!(session.request.limits.max_turns, Some(2));
            let called = exchange_call(&session, 1).await;
            assert_eq!(
                called["result"]["content"][0]["text"],
                "catalog entry: fixture"
            );
            Ok(ClaudeToolChatCompletion::Answer(ClaudeToolChatAnswer {
                text: "Fixture answer".into(),
                tool_use_count: 1,
                turns: Some(2),
                tools: [("mcp__repo__lookup".into(), 1)].into(),
                usage: Some(TokenUsage {
                    input_tokens: Some(3),
                    output_tokens: Some(2),
                    total_tokens: Some(5),
                }),
                applied_reasoning_effort: Some("low".into()),
                ..ClaudeToolChatAnswer::default()
            }))
        })
        .await;
        assert!(
            result.is_ok(),
            "Claude-style exchange failed: {:?}",
            result.as_ref().err()
        );
        let result = result.unwrap();
        assert_eq!(result.answer.text, "Fixture answer");
        assert_eq!(result.answer.model.as_deref(), Some("requested-model"));
        assert_eq!(result.answer.turns, Some(2));
        assert_eq!(result.answer.tool_use_count, 1);
        assert_eq!(result.answer.tools["mcp__repo__lookup"], 1);
        assert_eq!(result.answer.usage.unwrap().total_tokens, Some(5));
        assert_eq!(
            result.answer.applied_reasoning_effort.as_deref(),
            Some("low")
        );
        assert_eq!(result.stop_reason, StopReason::MaxToolCalls);
        assert!(result.budget_exhausted);
        assert!(result.trace_available);
        assert_eq!(result.trace, expected_trace());
        assert_eq!(result.calls_used, 1);
        assert_eq!(executor.0.load(Ordering::Relaxed), 1);
    }

    struct BoundedCatalog {
        catalog: Catalog,
        started: Mutex<Option<oneshot::Sender<()>>>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl ToolExecutor for BoundedCatalog {
        fn schemas(&self) -> Vec<ToolSchema> {
            self.catalog.schemas()
        }

        fn execute(&self, call: &ToolCall) -> Result<String, ToolError> {
            self.started
                .lock()
                .unwrap()
                .take()
                .unwrap()
                .send(())
                .unwrap();
            self.release
                .lock()
                .unwrap()
                .recv_timeout(IO_TIMEOUT)
                .map_err(|_| ToolError::new("synthetic executor deadline elapsed"))?;
            self.catalog.execute(call)
        }
    }

    #[tokio::test]
    async fn claude_style_drains_bounded_executor_on_turn_limit() {
        let (started, in_flight) = oneshot::channel();
        let (release, released) = mpsc::channel();
        let (reported, mut report) = oneshot::channel();
        let executor = Arc::new(BoundedCatalog {
            catalog: Catalog::default(),
            started: Mutex::new(Some(started)),
            release: Mutex::new(released),
        });
        let run = run_claude_tool_chat(executor, request(2), |session| async move {
            let socket = tokio::task::spawn_blocking(move || {
                let address = session.address;
                let mut socket = TcpStream::connect_timeout(&address, IO_TIMEOUT).unwrap();
                socket.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
                let body = lookup(2).to_string();
                write!(
                    socket,
                    "POST /mcp HTTP/1.1\r\nHost: {address}\r\nAuthorization: {}\r\n\
                       Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    session.authorization_header(),
                    body.len()
                )
                .unwrap();
                socket
            })
            .await
            .unwrap();
            tokio::time::timeout(IO_TIMEOUT, in_flight)
                .await
                .unwrap()
                .unwrap();
            socket.shutdown(Shutdown::Both).unwrap();
            drop(socket);
            reported.send(()).unwrap();
            Ok(ClaudeToolChatCompletion::MaxTurns)
        });
        tokio::pin!(run);
        let result = tokio::select! {
            result = &mut run => result,
            Ok(()) = &mut report => {
                let is_pending = poll_fn(|context| Poll::Ready(run.as_mut().poll(context).is_pending())).await;
                assert!(is_pending, "the session must drain its in-flight executor");
                release.send(()).unwrap();
                tokio::time::timeout(IO_TIMEOUT, &mut run).await.unwrap()
            }
        };
        assert!(
            result.is_ok(),
            "bounded Claude-style exchange failed: {:?}",
            result.as_ref().err()
        );
        let result = result.unwrap();
        assert_eq!(result.stop_reason, StopReason::MaxTurns);
        assert_eq!(result.answer.text, "");
        assert_eq!(result.answer.turns, Some(2));
        assert_eq!(result.answer.tool_use_count, 1);
        assert_eq!(result.calls_used, 1);
        assert!(result.budget_exhausted);
        assert_eq!(result.trace, expected_trace());
    }
}

#[tokio::test]
async fn grok_uses_signal_counts_only_for_the_reported_session() {
    for session_id in ["fixture", "other"] {
        let outcome = run_grok_tool_chat(grok_policy(), |_| async move {
            Ok(GrokToolChatOutput {
                result: json!({"text":"Partial answer", "sessionId":"fixture", "stopReason":"MaxTurnRequests"}).to_string(),
                session_log: Some(GrokToolChatSessionLog {
                    session_id: session_id.into(),
                    signals: Some(json!({"toolCallCount":4, "toolsUsed":["search", "grep"]}).to_string()),
                    updates: vec![json!({"method":"session/update", "params":{"update":{
                        "sessionUpdate":"tool_call_update", "title":"search",
                    }}}).to_string()],
                }),
            })
        })
        .await
        .expect("valid final result");
        assert_eq!(outcome.stop_reason, Some(StopReason::MaxTurns));
        assert_eq!(outcome.turns, None);
        if session_id == "fixture" {
            assert_eq!(outcome.tool_use_count, 4);
            assert_eq!(
                outcome.tools,
                [("grep".into(), 1), ("search".into(), 1)].into()
            );
        } else {
            assert_eq!(outcome.tool_use_count, 0);
            assert!(outcome.tools.is_empty());
        }
    }
}

#[tokio::test]
async fn grok_rejects_mutating_or_unlisted_policy_before_the_exchange() {
    let policies = [
        ToolPolicy {
            allow_mutation: true,
            ..grok_policy()
        },
        ToolPolicy {
            tools: vec!["search;invalid".into()],
            ..grok_policy()
        },
    ];
    let mut exchanges = 0;
    for policy in policies {
        let error = run_grok_tool_chat(policy, |_| {
            exchanges += 1;
            std::future::ready(Ok(GrokToolChatOutput {
                result: String::new(),
                session_log: None,
            }))
        })
        .await
        .expect_err("policy must be rejected");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }
    assert_eq!(exchanges, 0);
}

#[tokio::test]
async fn grok_rejects_a_malformed_or_missing_answer() {
    for result in [
        "{",
        r#"{"text":"  ","stopReason":"EndTurn"}"#,
        r#"{"text":3}"#,
    ] {
        let error = run_grok_tool_chat(grok_policy(), |_| async move {
            Ok(GrokToolChatOutput {
                result: result.into(),
                session_log: None,
            })
        })
        .await
        .expect_err("final answer must be a nonempty string");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    }
}

#[tokio::test]
async fn grok_accepts_current_headless_json() {
    for (reason, text, expected) in [
        ("end_turn", "fixture answer", StopReason::Completed),
        ("max_turn_requests", "", StopReason::MaxTurns),
    ] {
        let outcome = run_grok_tool_chat(grok_policy(), |_| async move {
            Ok(GrokToolChatOutput {
                result: json!({"text": text, "stopReason": reason, "num_turns": 2}).to_string(),
                session_log: None,
            })
        })
        .await
        .expect("current Grok headless result");
        assert_eq!(outcome.stop_reason, Some(expected));
        assert_eq!(outcome.turns, Some(2));
        assert_eq!(outcome.text, text);
    }
}

fn grok_policy() -> ToolPolicy {
    ToolPolicy {
        cli: "gcode".into(),
        tools: vec!["search".into(), "grep".into()],
        allow_mutation: false,
    }
}

#[tokio::test(start_paused = true)]
async fn fallback_and_deadline_match_python() {
    let start = tokio::time::Instant::now();
    let timeout = Duration::from_secs(10);
    let mut attempted = Vec::new();
    let result = run_tool_chat_candidates([0, 1, 2], timeout, |candidate| {
        attempted.push(candidate);
        async move {
            if candidate == 0 {
                tokio::time::advance(Duration::from_secs(6)).await;
                Err(AiError::CapabilityUnavailable {
                    capability: "tool_chat".into(),
                    message: "fixture adapter unavailable".into(),
                })
            } else {
                std::future::pending::<Result<&str, AiError>>().await
            }
        }
    })
    .await;
    assert!(matches!(
        result,
        Err(AiError::TransportFailure { timeout: true, .. })
    ));
    assert_eq!(attempted, [0, 1]);
    assert_eq!(start.elapsed(), timeout);
}

#[tokio::test(start_paused = true)]
async fn tool_chat_fallback_reaches_the_first_available_candidate() {
    let mut attempted = Vec::new();
    let result = run_tool_chat_candidates([0, 1, 2], IO_TIMEOUT, |candidate| {
        attempted.push(candidate);
        std::future::ready(if candidate == 0 {
            Err(AiError::CapabilityUnavailable {
                capability: "tool_chat".into(),
                message: "fixture adapter unavailable".into(),
            })
        } else {
            Ok(candidate)
        })
    })
    .await;
    assert_eq!(result, Ok(1));
    assert_eq!(attempted, [0, 1]);
}

#[tokio::test(start_paused = true)]
async fn tool_chat_preserves_definitive_failures_without_fallback() {
    let failures = [
        AiError::NotConfigured {
            capability: Some("tool_chat".into()),
            message: "fixture configuration error".into(),
        },
        AiError::TransportFailure {
            status: None,
            body: None,
            source: "fixture transport timeout".into(),
            timeout: true,
        },
    ];
    for failure in failures {
        let mut attempted = Vec::new();
        let result: Result<(), AiError> =
            run_tool_chat_candidates([0, 1], IO_TIMEOUT, |candidate| {
                attempted.push(candidate);
                std::future::ready(Err(failure.clone()))
            })
            .await;
        assert_eq!(result, Err(failure));
        assert_eq!(attempted, [0]);
    }
}

#[tokio::test(start_paused = true)]
async fn tool_chat_reports_all_unavailable_candidates() {
    let result: Result<(), AiError> =
        run_tool_chat_candidates(["first", "second"], IO_TIMEOUT, |label| {
            std::future::ready(Err(AiError::CapabilityUnavailable {
                capability: "tool_chat".into(),
                message: label.into(),
            }))
        })
        .await;
    assert_eq!(
        result,
        Err(AiError::CapabilityUnavailable {
            capability: "tool_chat".into(),
            message: "All tool_chat candidates unavailable: first; second".into(),
        })
    );
}

#[tokio::test(start_paused = true)]
async fn tool_chat_does_not_dispatch_after_deadline() {
    let mut attempted = Vec::new();
    let result = run_tool_chat_candidates([0, 1], Duration::ZERO, |candidate| {
        attempted.push(candidate);
        std::future::ready(Ok(candidate))
    })
    .await;
    assert!(matches!(
        result,
        Err(AiError::TransportFailure { timeout: true, .. })
    ));
    assert!(attempted.is_empty());
}
