use std::sync::Arc;

use gobby_core::acp::{AcpCallbacks, AcpClient, AcpEvent, PreToolDecision};
use serde_json::{Value, json};

use crate::fixtures::{Fixture, allow, document, prompt, python, response, with_requests};
use crate::protocol::scripted_options;

#[tokio::test]
async fn grok_tool_updates_retain_result_and_fallback_payloads() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let output = json!({
        "sessionUpdate":"tool_call_update","toolCallId":"run",
        "content":[{"content":{"text":"first"}},{"content":{"text":"second"}}],
    });
    let fallback =
        json!({"sessionUpdate":"tool_call_update","toolCallId":"run","status":"in_progress"});
    let delta =
        json!({"sessionUpdate":"tool_call_delta_chunk","toolCallId":"run","delta":"sample"});
    let mut options = scripted_options(
        &fixture,
        r#"
import json
import sys
for line in sys.stdin:
    request = json.loads(line)
    match request["method"]:
        case "initialize":
            result = {"protocolVersion": 1}
        case "session/new":
            result = {"sessionId": "session-1"}
        case "session/prompt":
            for method, update in zip(("session/update", "_x.ai/session_notification", "_x.ai/session_notification"), sys.argv[1:]):
                print(json.dumps({"jsonrpc": "2.0", "method": method,
                    "params": {"sessionId": "session-1", "update": json.loads(update)}}))
            result = {}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}))
"#,
    );
    options
        .base_args
        .extend([&output, &fallback, &delta].map(|update| update.to_string().into()));
    let mut client = AcpClient::start(options, AcpCallbacks::default())
        .await
        .unwrap();
    let events = prompt(&mut client).await;
    client.stop().await;
    let mut fallback = fallback;
    fallback["tool_status"] = json!("calling");
    assert_eq!(
        events.unwrap(),
        [
            AcpEvent::ToolResult(json!({
                "call_id":"run","success":true,
                "result":{"output":"first\nsecond","raw":output},"error":null,
            })),
            AcpEvent::Provider {
                event_type: "tool_update".into(),
                data: fallback
            },
            AcpEvent::Provider {
                event_type: "tool_call_delta".into(),
                data: delta
            },
            AcpEvent::Result { stats: json!({}) },
        ]
    );
}

#[tokio::test]
async fn grok_notifications_add_structured_content_and_tool_metadata() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let text = json!({
        "sessionUpdate":"agent_message_chunk","messageId":"message-1",
        "content":[{"type":"text","text":"reply"},{"type":"terminal","terminalId":"term-1"}],
    });
    let call = json!({
        "sessionUpdate":"tool_call","toolCallId":"read-1","name":"Read","title":"Read title",
        "rawInput":{"path":"a.txt"},"kind":"read","status":"in_progress",
        "locations":[{"path":"a.txt","line":3}],
    });
    let result = json!({
        "sessionUpdate":"tool_call_update","toolCallId":"read-1","status":"failed",
        "kind":"read","locations":[{"path":"a.txt","line":3}],
        "content":[{"type":"content","content":{"type":"text","text":"details"}}],
    });
    let mut options = scripted_options(
        &fixture,
        r#"
import json
import sys
for line in sys.stdin:
    request = json.loads(line)
    match request["method"]:
        case "initialize":
            result = {"protocolVersion": 1}
        case "session/new":
            result = {"sessionId": "session-1"}
        case "session/prompt":
            for update in sys.argv[1:]:
                print(json.dumps({"jsonrpc": "2.0", "method": "_x.ai/session_notification",
                    "params": {"sessionId": "session-1", "update": json.loads(update)}}))
            result = {}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}))
"#,
    );
    options
        .base_args
        .extend([&text, &call, &result].map(|update| update.to_string().into()));
    let mut client = AcpClient::start(options, AcpCallbacks::default())
        .await
        .unwrap();
    let events = prompt(&mut client).await;
    client.stop().await;
    assert_eq!(
        events.unwrap(),
        [
            AcpEvent::Provider {
                event_type: "content_delta".into(),
                data: json!({
                    "content":"reply","role":"assistant","message_id":"message-1",
                    "content_blocks":[{"type":"terminal","terminal_id":"term-1"}],
                }),
            },
            AcpEvent::ToolCall(json!({
                "call_id":"read-1","tool_name":"Read title","tool_input":{"path":"a.txt"},
                "reported_tool_name":"Read",
                "tool_kind":"read","tool_status":"calling","locations":[{"path":"a.txt","line":3}],
            })),
            AcpEvent::ToolResult(json!({
                "call_id":"read-1","success":true,"result":{"output":"details","raw":result},
                "error":null,"tool_kind":"read","tool_status":"error",
                "content_blocks":[{"type":"text","content":"details"}],
                "locations":[{"path":"a.txt","line":3}],
            })),
            AcpEvent::Result { stats: json!({}) },
        ]
    );
}

#[tokio::test]
async fn acp_fs_and_terminal_emit_consumer_tool_payloads() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let path = fixture.cwd.join("write.txt");
    let missing_parent = fixture.cwd.join("missing/write.txt");
    let exe = python();
    with_requests(
        &fixture,
        &[
            (
                801,
                "fs/write_text_file",
                json!({"sessionId":"session-1","path":path,"content":"é"}),
            ),
            (
                802,
                "fs/write_text_file",
                json!({"sessionId":"session-1","path":missing_parent,"content":"test"}),
            ),
            (
                803,
                "terminal/create",
                json!({"command":exe,"args":["-c","pass"]}),
            ),
        ],
    );
    let allow_payload = json!({"decision":"allow","testMetadata":"pinned"});
    let payload = allow_payload.clone();
    let callbacks = AcpCallbacks {
        pre_tool: Some(Arc::new(move |_| {
            let payload = payload.clone();
            Box::pin(async move {
                Ok(Some(PreToolDecision::Allow {
                    private_payload: Some(payload),
                }))
            })
        })),
        ..AcpCallbacks::default()
    };
    let mut client = AcpClient::start(fixture.options(), callbacks)
        .await
        .unwrap();
    let events = prompt(&mut client).await;
    client.stop().await;
    let capture = fixture.capture();
    assert!(response(&capture, 803)["result"]["terminalId"].is_string());
    assert_eq!(response(&capture, 801).get("result"), Some(&Value::Null));
    assert_eq!(response(&capture, 802)["error"]["code"], -32000);
    let tool_events: Vec<_> = events
        .unwrap()
        .into_iter()
        .filter(|event| matches!(event, AcpEvent::ToolCall(_) | AcpEvent::ToolResult(_)))
        .collect();
    let terminal = tool_events
        .iter()
        .find_map(|event| match event {
            AcpEvent::ToolResult(result) if result["call_id"] == "803" => {
                result["result"]["terminalId"].as_str()
            }
            _ => None,
        })
        .expect("terminal create result contains a terminal ID");
    assert!(!terminal.is_empty());
    assert_eq!(
        tool_events,
        [
            AcpEvent::ToolCall(json!({
                "call_id":"801","tool_name":"write_text_file","tool_input":{"path":path,"content":"é"},
                "mcp_server":"grok","pre_tool_checked":true,"pre_tool_response":allow_payload,
            })),
            AcpEvent::ToolResult(json!({
                "call_id":"801","success":true,"result":{"path":path,"bytes":2},"error":null,
            })),
            AcpEvent::ToolCall(json!({
                "call_id":"802","tool_name":"write_text_file","tool_input":{"path":missing_parent,"content":"test"},
                "mcp_server":"grok","pre_tool_checked":true,"pre_tool_response":allow_payload,
            })),
            AcpEvent::ToolResult(json!({
                "call_id":"802","success":false,"result":null,"error":"parent directory does not exist",
            })),
            AcpEvent::ToolCall(json!({
                "call_id":"803","tool_name":"run_terminal_command",
                "tool_input":{"command":exe,"args":["-c","pass"],"cwd":null,"env":[],"outputByteLimit":null},
                "mcp_server":"grok","pre_tool_checked":true,
            })),
            AcpEvent::ToolResult(json!({
                "call_id":"803","success":true,"result":{"terminalId":terminal},"error":null,
            })),
        ]
    );
    assert_eq!(std::fs::read_to_string(path).unwrap(), "é");
    assert!(!missing_parent.exists());
}

fn terminal_request(fixture: &Fixture, command: &Value, args: Value, env: Value) {
    let mut script = fixture.expected.clone();
    let create = script["lines"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|frame| frame["json"]["method"] == "terminal/create")
        .unwrap();
    create["json"]["params"]["command"] = command.clone();
    create["json"]["params"]["args"] = args;
    create["json"]["params"]["env"] = env;
    fixture.write_script(&script);
}

async fn terminal_capture(fixture: &Fixture) -> Value {
    let mut client = AcpClient::start(
        fixture.options(),
        AcpCallbacks {
            pre_tool: Some(allow()),
            ..AcpCallbacks::default()
        },
    )
    .await
    .unwrap();
    let events = prompt(&mut client).await;
    client.stop().await;
    events.unwrap();
    fixture.capture()
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_process_uses_null_stdin_merged_pipe_and_resolved_executable() {
    let fixture = Fixture::new("grok_terminal_lifecycle");
    let terminal = fixture.cwd.join("fixture-python");
    std::os::unix::fs::symlink(python(), &terminal).unwrap();
    terminal_request(
        &fixture,
        &json!("./fixture-python"),
        json!([
            "-u",
            "-c",
            "import sys; assert sys.stdin.read() == ''; print(sys.orig_argv[0]); sys.stderr.write('merged\\n')",
        ]),
        Value::Null,
    );
    let capture = terminal_capture(&fixture).await;
    // The fake records the run root as its `@ROOT@` placeholder (`loader.py:408-424`).
    let shown = terminal
        .strip_prefix(&fixture.root)
        .expect("terminal under the run root");
    assert_eq!(
        response(&capture, 103)["result"]["output"],
        format!("@ROOT@/{}\nmerged\n", shown.display())
    );
    assert_eq!(response(&capture, 102)["result"]["exitCode"], 0);
}

#[tokio::test]
async fn terminal_env_uses_allowlist_and_forces_child_markers() {
    let fixture = Fixture::new("grok_terminal_lifecycle");
    let observed = fixture.cwd.join("terminal-environment.json");
    terminal_request(
        &fixture,
        &json!(python()),
        json!([
            "-c",
            "import json, os, sys; from pathlib import Path; keys = ('GOBBY_HOOKS_DISABLED', 'GOBBY_ACP_CHILD_TOOL', 'SECRET_TOKEN', 'SystemRoot', 'ComSpec', 'PATHEXT'); Path(sys.argv[1]).write_text(json.dumps({key: os.environ.get(key) for key in keys}))",
            observed,
        ]),
        json!({"GOBBY_HOOKS_DISABLED":"0","GOBBY_ACP_CHILD_TOOL":"0"}),
    );
    let capture = terminal_capture(&fixture).await;
    assert_eq!(response(&capture, 102)["result"]["exitCode"], 0);
    let env = document(observed);
    assert_eq!(env["GOBBY_HOOKS_DISABLED"], "1");
    assert_eq!(env["GOBBY_ACP_CHILD_TOOL"], "1");
    assert_eq!(env["SECRET_TOKEN"], Value::Null);
    #[cfg(windows)]
    for key in ["SystemRoot", "ComSpec", "PATHEXT"] {
        let baseline = fixture
            .baseline
            .get(std::ffi::OsStr::new(key))
            .map(|value| value.to_string_lossy());
        assert_eq!(env[key], json!(baseline));
    }
}

#[tokio::test]
async fn dropping_an_active_prompt_sends_provider_cancellation() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let marker = fixture.root.join("prompt-cancelled");
    let mut options = scripted_options(
        &fixture,
        r#"
import json
from pathlib import Path
import sys
prompt_id = None
for line in sys.stdin:
    request = json.loads(line)
    match request["method"]:
        case "initialize":
            result = {"protocolVersion": 1}
        case "session/new":
            result = {"sessionId": "drop-prompt"}
        case "session/prompt":
            prompt_id = request["id"]
            continue
        case "session/cancel":
            assert prompt_id is not None
            assert "id" not in request
            assert request["params"] == {"sessionId": "drop-prompt"}
            Path(sys.argv[1]).touch()
            continue
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}))
"#,
    );
    options.base_args.push(marker.clone().into_os_string());
    let mut client = AcpClient::start(options, AcpCallbacks::default())
        .await
        .unwrap();
    let stream = client
        .send(gobby_core::acp::PromptInput::Text("pending".into()), None)
        .await
        .unwrap();
    drop(stream);
    let observed = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        while !marker.is_file() {
            // test-quality: allow SLEEP_IN_TEST -- bounded poll for the real provider's cancellation receipt
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await;
    client.stop().await;
    assert!(
        observed.is_ok(),
        "dropped caller prompt cancels the provider turn"
    );
}
