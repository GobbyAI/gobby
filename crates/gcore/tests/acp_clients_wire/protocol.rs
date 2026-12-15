use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use gobby_core::acp::{
    AcpCallbacks, AcpClient, AcpEvent, AcpLaunchOptions, ClientError, SandboxLaunch,
    SandboxOptions, SessionId,
};
use serde_json::json;

use crate::fixtures::{Fixture, allow, prompt, python, repo};

pub fn scripted_options(fixture: &Fixture, program: &str) -> AcpLaunchOptions {
    let mut options = fixture.options();
    options.cli_path = Some(python());
    options.base_args = ["-u".into(), "-c".into(), program.into()].into();
    options
}

#[tokio::test]
async fn acp_request_and_prompt_reset_their_idle_clocks_on_each_read() {
    let fixture = Fixture::new("grok_handshake_prompt");
    // test-quality: allow SLEEP_IN_TEST -- the subprocess spaces stdout reads to exercise the real wall-clock idle reset
    let mut options = scripted_options(
        &fixture,
        r#"
import json
import sys
import time
for line in sys.stdin:
    request = json.loads(line)
    match request["method"]:
        case "initialize" | "session/prompt":
            for spacer in ("", "synthetic banner", ""):
                time.sleep(1)
                print(spacer)
            result = {"protocolVersion": 1} if request["method"] == "initialize" else {"stats": {"done": True}}
        case "session/new":
            result = {"sessionId": "idle-clock"}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}))
"#,
    );
    options.request_timeout = Duration::from_secs(2);
    options.prompt_timeout = Some(Duration::from_secs(2));
    let mut client = AcpClient::start(options, AcpCallbacks::default())
        .await
        .expect("spaced reads keep the handshake active");
    let events = prompt(&mut client).await;
    client.stop().await;
    assert_eq!(
        events.expect("spaced reads keep the prompt active"),
        [AcpEvent::Result {
            stats: json!({"done":true})
        },]
    );
}

#[tokio::test]
async fn prompt_cancellation_sends_a_notification_without_waiting_for_prompt_response() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let trace = fixture.root.join("cancelled");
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
            result = {"sessionId": "cancel-me"}
        case "session/prompt":
            prompt_id = request["id"]
            continue
        case "session/cancel":
            assert prompt_id is not None
            assert "id" not in request
            assert request["params"] == {"sessionId": "cancel-me"}
            Path(sys.argv[1]).touch()
            print(json.dumps({"jsonrpc": "2.0", "id": prompt_id, "result": {"stopReason": "cancelled"}}))
            continue
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}))
"#,
    );
    options.base_args.push(trace.clone().into_os_string());
    let mut client = AcpClient::start(options, AcpCallbacks::default())
        .await
        .expect("start ACP client");
    let mut stream = client
        .send(gobby_core::acp::PromptInput::Text("pending".into()), None)
        .await
        .expect("send ACP prompt");
    client
        .cancel()
        .await
        .expect("send out-of-band cancellation");
    assert!(matches!(
        stream.next().await,
        Some(Ok(AcpEvent::Result { stats })) if stats == json!({"stopReason":"cancelled"})
    ));
    client.stop().await;
    assert!(trace.is_file());
}

#[tokio::test]
async fn acp_provider_environment_matches_composition_and_forces_markers() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let mut options = scripted_options(
        &fixture,
        r#"
import json
import os
import sys
request = json.loads(sys.stdin.readline())
assert os.environ["FIXTURE_LAYER"] == "required"
assert os.environ["FIXTURE_OVERRIDE"] == "override"
assert os.environ["GOBBY_AGENT_API_TOKEN"] == "synthetic-explicit-token"
assert os.environ["GOBBY_HOOKS_DISABLED"] == "1"
assert os.environ["GOBBY_ACP_CHILD"] == "1"
print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": {"protocolVersion": 1}}))
sys.stdin.read()
"#,
    );
    options.auto_session = false;
    options
        .base_env
        .insert("FIXTURE_LAYER".into(), "base".into());
    options.base_env.insert(
        "GOBBY_AGENT_API_TOKEN".into(),
        "synthetic-base-token".into(),
    );
    options.env_overrides.extend([
        ("FIXTURE_LAYER".into(), "override".into()),
        ("FIXTURE_OVERRIDE".into(), "override".into()),
        (
            "GOBBY_AGENT_API_TOKEN".into(),
            "synthetic-explicit-token".into(),
        ),
        ("GOBBY_ACP_CHILD".into(), "0".into()),
    ]);
    options.required_env.extend([
        ("FIXTURE_LAYER".into(), "required".into()),
        ("GOBBY_HOOKS_DISABLED".into(), "0".into()),
    ]);
    let started = AcpClient::start(options, AcpCallbacks::default()).await;
    assert!(
        started.is_ok(),
        "provider initialization confirms the ordered environment: {:?}",
        started.as_ref().err()
    );
    let mut client = started.unwrap();
    client.stop().await;
}

#[tokio::test]
async fn acp_session_methods_preserve_capabilities_and_parameters() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let mut options = scripted_options(
        &fixture,
        r#"
import json
import sys
for line in sys.stdin:
    request = json.loads(line)
    method, params = request["method"], request["params"]
    if method == "initialize":
        result = {"protocolVersion": 1, "agentCapabilities": {"sessionCapabilities": {
            "list": {}, "resume": {}, "close": {}, "delete": None,
            "additionalDirectories": {}}}}
    elif method == "session/new":
        assert params["cwd"] == sys.argv[1]
        assert params["mcpServers"] == []
        assert params["additionalDirectories"] == [sys.argv[2]]
        result = {"sessionId": "new"}
    else:
        assert method in ("session/list", "session/resume", "session/close")
        assert "id" in request
        result = {"method": method, "params": params}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}))
"#,
    );
    let additional = fixture.root.join("additional");
    std::fs::create_dir(&additional).unwrap();
    options.base_args.extend([
        fixture.cwd.clone().into_os_string(),
        additional.clone().into_os_string(),
    ]);
    options.additional_directories.push(additional);
    let mut client = AcpClient::start(options, AcpCallbacks::default())
        .await
        .expect("negotiate session capabilities");
    assert_eq!(
        client.session_capabilities()["additional_directories"],
        true
    );
    for (method, params) in [
        ("session/list", json!({})),
        ("session/list", json!({"cwd":fixture.cwd,"cursor":"page-2"})),
        (
            "session/resume",
            json!({"sessionId":"resume","cwd":fixture.cwd,"mcpServers":[]}),
        ),
        ("session/close", json!({"sessionId":"resume"})),
    ] {
        assert_eq!(
            client
                .session_request(method, params.clone())
                .await
                .unwrap(),
            json!({"method":method,"params":params})
        );
    }
    assert!(matches!(
        client
            .session_request("session/delete", json!({"sessionId":"resume"}))
            .await,
        Err(ClientError::Unsupported(_))
    ));
    client.stop().await;
}

#[tokio::test]
async fn acp_prompt_preserves_advertised_rich_types_and_normalizes_updates() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let mut options = scripted_options(
        &fixture,
        r#"
import json
import sys
for line in sys.stdin:
    request = json.loads(line)
    match request["method"]:
        case "initialize":
            result = {"protocolVersion": 1, "agentCapabilities": {
                "promptCapabilities": {"image": True, "audio": True, "embeddedContext": True}}}
        case "session/new":
            result = {"sessionId": "rich"}
        case "session/prompt":
            prompt = request["params"]["prompt"]
            assert [block["type"] for block in prompt] == ["text", "image", "audio", "resource"]
            assert prompt[1]["data"] == "YQ=="
            assert prompt[2]["mimeType"] == "audio/wav"
            assert prompt[3]["resource"]["uri"] == "fixture://resource"
            for update in (
                {"sessionUpdate": "agent_message_chunk", "messageId": "m1",
                 "content": {"type": "text", "text": "answer"}},
                {"sessionUpdate": "current_mode_update", "currentModeId": "review"},
                {"sessionUpdate": "session_info_update", "sessionInfo": {"title": "title"}},
                {"sessionUpdate": "usage_update", "used": 40, "size": 100},
                {"sessionUpdate": "plan", "entries": []},
                {"sessionUpdate": "available_commands_update", "availableCommands": []},
                {"sessionUpdate": "fixture_extension", "extra": {"nested": True}},
            ):
                print(json.dumps({"jsonrpc": "2.0", "method": "session/update", "params": {
                    "sessionId": "rich", "update": update}}))
            result = {"stopReason": "end_turn"}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}))
"#,
    );
    // Base `acp_stream.py` normalization; Grok's override has its own test.
    options.cli_name = "fixture-acp".into();
    options.display_name = "Fixture ACP".into();
    let mut client = AcpClient::start(options, AcpCallbacks::default())
        .await
        .expect("start ACP for structured prompt");
    let mut stream = client
        .send(
            gobby_core::acp::PromptInput::Blocks(vec![
                json!({"type":"text","text":"structured"}),
                json!({"type":"image","data":"YQ==","mimeType":"image/png"}),
                json!({"type":"audio","data":"YQ==","mimeType":"audio/wav"}),
                json!({"type":"resource","resource":{"uri":"fixture://resource","text":"data"}}),
            ]),
            None,
        )
        .await
        .expect("send structured prompt");
    for (event_type, field, expected) in [
        ("content_delta", "message_id", json!("m1")),
        ("current_mode_update", "current_mode_id", json!("review")),
        (
            "session_info_update",
            "session_info",
            json!({"title":"title"}),
        ),
        ("usage_update", "used", json!(40)),
        ("plan_update", "entries", json!([])),
        ("available_commands_update", "commands", json!([])),
        ("fixture_extension", "extra", json!({"nested":true})),
    ] {
        let event = stream
            .next()
            .await
            .expect("provider event")
            .expect("normalize event");
        let AcpEvent::Provider {
            event_type: actual,
            data,
        } = event
        else {
            panic!("expected {event_type}");
        };
        assert_eq!(actual, event_type);
        assert_eq!(data[field], expected);
    }
    assert!(matches!(
        stream.next().await,
        Some(Ok(AcpEvent::Result { .. }))
    ));
    assert!(stream.next().await.is_none());
    client.stop().await;
}

#[tokio::test]
async fn grok_recorded_stdout_replays_new_and_loaded_sessions() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let program = r#"
import json
from pathlib import Path
import sys

recording, session_method, executable, cwd, trace = sys.argv[1:]
frames = iter(json.loads(line) for line in Path(recording).read_text().splitlines())

def receive(expected):
    request = json.loads(sys.stdin.readline())
    assert request.get("method") == expected
    return request

def send(frame):
    print(json.dumps(frame))

for method in ("initialize", "authenticate", session_method):
    request = receive(method)
    frame = next(frames)
    frame["id"] = request["id"]
    send(frame)

request = receive("session/prompt")
for frame in frames:
    if frame.get("method") == "terminal/create":
        frame["params"].update(command=executable, args=["-c", "pass"], cwd=cwd)
        send(frame)
        reply = receive(None)
        assert reply["id"] == frame["id"]
        assert reply["result"]["terminalId"]
    else:
        if "id" in frame:
            frame["id"] = request["id"]
        send(frame)
Path(trace).touch()
"#;
    for (name, method, starting_id, expected_id) in [
        ("new-prompt", "session/new", None, "grok-new-session"),
        (
            "load-tool-prompt",
            "session/load",
            Some("grok-existing-session"),
            "grok-existing-session",
        ),
    ] {
        let corpus = repo()
            .join("tests/fixtures/acp_contract")
            .join(format!("grok-0.1.216-session-{name}.stdout.jsonl"));
        let trace = fixture.root.join(format!("{name}.complete"));
        let mut options = scripted_options(&fixture, program);
        options.base_args.extend([
            corpus.into_os_string(),
            method.into(),
            python().into_os_string(),
            fixture.cwd.clone().into_os_string(),
            trace.clone().into_os_string(),
        ]);
        options.session_id = starting_id.map(|id| SessionId(id.into()));
        let mut client = AcpClient::start(
            options,
            AcpCallbacks {
                pre_tool: Some(allow()),
                ..AcpCallbacks::default()
            },
        )
        .await
        .expect("initialize and authenticate against recorded Grok stdout");
        assert_eq!(client.session_id(), Some(&SessionId(expected_id.into())));
        let events = prompt(&mut client).await;
        client.stop().await;
        let events = events.expect("consume recorded prompt output");
        assert!(trace.is_file(), "provider consumed the expected requests");
        if starting_id.is_some() {
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, AcpEvent::ToolCall(_)))
            );
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, AcpEvent::ToolResult(_)))
            );
        } else {
            assert!(matches!(events.last(), Some(AcpEvent::Result { .. })));
        }
    }
}

#[tokio::test]
async fn sandbox_wraps_argv_and_env_and_cleans_up_on_failed_spawn() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let mut options = fixture.options();
    options.sandbox = Some(SandboxOptions {
        policy: json!({"enabled":true}),
        run_id: None,
    });
    let expected_executable = options.cli_path.clone().unwrap().into_os_string();
    let missing_executable = fixture.root.join("missing-executable").into_os_string();
    let cleanups = Arc::new(AtomicUsize::new(0));
    let observed = cleanups.clone();
    let callbacks = AcpCallbacks {
        sandbox_prepare: Some(Arc::new(move |request| {
            assert_eq!(request.argv[0], expected_executable);
            let executable = missing_executable.clone();
            let observed = observed.clone();
            Box::pin(async move {
                Ok(SandboxLaunch {
                    argv: vec![executable],
                    environment_overlay: Default::default(),
                    cleanup: Box::new(move || {
                        observed.fetch_add(1, Ordering::SeqCst);
                    }),
                })
            })
        })),
        ..AcpCallbacks::default()
    };
    assert!(AcpClient::start(options, callbacks).await.is_err());
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
    assert!(!fixture.bin.join("grok.capture.json").exists());
}

#[tokio::test]
async fn handshake_eof_keeps_stderr_diagnostics_with_redaction_before_truncation() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let mut options = scripted_options(
        &fixture,
        r#"
import os
import sys
sys.stdin.readline()
print("begin:" + "x" * 65536, file=sys.stderr)
print(os.environ["SYNTHETIC_PROVIDER_KEY"] + "y" * 280 + ":end", file=sys.stderr)
"#,
    );
    let secret = "synthetic-credential-prefix".repeat(3) + "synthetic-tail";
    options
        .required_env
        .insert("SYNTHETIC_PROVIDER_KEY".into(), secret.into());
    let result = AcpClient::start(options, AcpCallbacks::default()).await;
    let Err(ClientError::UnexpectedEof(diagnostic)) = result else {
        panic!("expected handshake EOF with compact stderr");
    };
    assert!(diagnostic.contains("[REDACTED]"));
    assert!(diagnostic.contains(":end"));
    assert!(!diagnostic.contains("synthetic-tail"));
    assert!(!diagnostic.contains("begin:"));
}

#[tokio::test]
async fn handshake_rpc_errors_keep_provider_code_and_message() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let options = scripted_options(
        &fixture,
        r#"
import json
import sys
request = json.loads(sys.stdin.readline())
print(json.dumps({"jsonrpc": "2.0", "id": request["id"],
                  "error": {"code": -32012, "message": "synthetic initialize error"}}))
"#,
    );
    let result = AcpClient::start(options, AcpCallbacks::default()).await;
    let Err(ClientError::Protocol { code, message }) = result else {
        panic!("expected the matching initialize RPC error");
    };
    assert_eq!(code, -32012);
    assert_eq!(message, "synthetic initialize error");
}

#[tokio::test]
async fn acp_only_uses_advertised_load_and_preserves_null_result_identity() {
    let fixture = Fixture::new("grok_handshake_prompt");
    for (supports_load, expected_id) in [(true, "existing"), (false, "new")] {
        let program = r#"
import json
import sys

supports_load = sys.argv[1] == "true"
for line in sys.stdin:
    request = json.loads(line)
    match request["method"]:
        case "initialize":
            assert request["params"]["clientCapabilities"]["terminal"] is True
            result = {"protocolVersion": 1, "agentCapabilities": {
                "loadSession": supports_load,
                "sessionCapabilities": {"resume": {}, "list": None}}}
        case "session/load":
            assert supports_load
            assert request["params"]["sessionId"] == "existing"
            assert "additionalDirectories" not in request["params"]
            result = None
        case "session/new":
            assert not supports_load
            assert "additionalDirectories" not in request["params"]
            result = {"sessionId": "new"}
        case unexpected:
            raise AssertionError(unexpected)
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}))
"#;
        let mut options = scripted_options(&fixture, program);
        options.base_args.push(supports_load.to_string().into());
        options.additional_directories.push(fixture.root.clone());
        options.session_id = Some(SessionId("existing".into()));
        let mut client = AcpClient::start(options, AcpCallbacks::default())
            .await
            .expect("start with advertised session capabilities");
        assert_eq!(client.session_id(), Some(&SessionId(expected_id.into())));
        let mut capabilities = client.session_capabilities();
        assert_eq!(capabilities["resume"], true);
        assert_eq!(capabilities["list"], false);
        capabilities["resume"] = json!(false);
        assert_eq!(client.session_capabilities()["resume"], true);
        client.stop().await;
        assert_eq!(client.session_id(), None);
        assert_eq!(client.session_capabilities()["resume"], false);
    }
}

#[tokio::test]
async fn acp_initializes_and_rejects_an_incompatible_protocol_version() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let options = scripted_options(
        &fixture,
        r#"
import json
import sys
request = json.loads(sys.stdin.readline())
assert request["method"] == "initialize"
assert request["params"]["protocolVersion"] == 1
print(json.dumps({"jsonrpc": "2.0", "id": request["id"],
                  "result": {"protocolVersion": 2}}))
"#,
    );
    let error = AcpClient::start(options, AcpCallbacks::default())
        .await
        .err()
        .expect("mismatched provider version must stop startup");
    let diagnostic = error.to_string();
    assert!(diagnostic.contains("version mismatch"));
    assert!(diagnostic.contains("requested 1"));
    assert!(diagnostic.contains("selected 2"));
}

#[tokio::test]
async fn acp_reader_accepts_large_frames_and_rejects_frames_above_sixteen_mib() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let program = r#"
import json
import sys
request = json.loads(sys.stdin.readline())
print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": {
    "protocolVersion": 1, "padding": "x" * int(sys.argv[1])}}))
sys.stdin.read()
"#;
    for (size, accepted) in [
        (65_537, true),
        (16 * 1024 * 1024 - 256, true),
        (16 * 1024 * 1024, false),
    ] {
        let mut options = scripted_options(&fixture, program);
        options.auto_session = false;
        options.base_args.push(size.to_string().into());
        let result = AcpClient::start(options, AcpCallbacks::default()).await;
        match (accepted, result) {
            (true, Ok(mut client)) => client.stop().await,
            (false, Err(_)) => {}
            (true, Err(_)) => panic!("legal ACP frame of {size} payload bytes was rejected"),
            (false, Ok(mut client)) => {
                client.stop().await;
                panic!("ACP frame above 16 MiB was admitted");
            }
        }
    }
}

#[tokio::test]
async fn handshake_uses_init_session_id_when_the_matching_result_has_none() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let options = scripted_options(
        &fixture,
        r#"
import json
import sys
for line in sys.stdin:
    request = json.loads(line)
    if request["method"] == "initialize":
        result = {"protocolVersion": 1}
    else:
        assert request["method"] == "session/new"
        print()
        print("synthetic provider banner")
        print(json.dumps({"jsonrpc": "2.0", "id": 9001, "result": {"sessionId": "stale"}}))
        print(json.dumps({"jsonrpc": "2.0", "method": "session/init", "params": {
            "sessionId": "from-init"}}))
        result = {}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}))
"#,
    );
    let mut client = AcpClient::start(options, AcpCallbacks::default())
        .await
        .expect("initialize using the session update fallback");
    assert_eq!(client.session_id(), Some(&SessionId("from-init".into())));
    client.stop().await;
}

#[tokio::test]
async fn prompt_eof_is_silent_and_matching_responses_have_python_event_shapes() {
    let fixture = Fixture::new("grok_handshake_prompt");
    for (reply, expected) in [
        ("None", Vec::new()),
        (
            r#"{"result": {"stats": {"outputTokens": 4}}}"#,
            vec![AcpEvent::Result {
                stats: json!({"outputTokens":4}),
            }],
        ),
        (
            r#"{"error": {"code": -32012, "message": "synthetic prompt error"}}"#,
            vec![AcpEvent::Error {
                code: Some(-32012),
                message: "synthetic prompt error".into(),
            }],
        ),
    ] {
        let program = format!(
            r#"
import json
import sys
def emit(request, reply):
    print(json.dumps({{"jsonrpc": "2.0", "id": request["id"], **reply}}))
for line in sys.stdin:
    request = json.loads(line)
    match request["method"]:
        case "initialize":
            emit(request, {{"result": {{"protocolVersion": 1}}}})
        case "session/new":
            emit(request, {{"result": {{"sessionId": "session-1"}}}})
        case "session/prompt":
            emit({{"id": 9001}}, {{"result": {{"stale": True}}}})
            reply = {reply}
            if reply is not None:
                emit(request, reply)
            break
"#
        );
        let mut client = AcpClient::start(
            scripted_options(&fixture, &program),
            AcpCallbacks::default(),
        )
        .await
        .expect("initialize synthetic ACP dialogue");
        let events = prompt(&mut client).await;
        client.stop().await;
        assert_eq!(events.expect("prompt stream completion"), expected);
    }
}

#[tokio::test]
async fn provider_error_text_is_redacted_on_request_and_prompt_paths() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let program = r#"
import json
import os
import sys
secret = os.environ["SECRET_TOKEN"]
failing = sys.argv[1]
replies = {
    "message": {"code": -32010, "message": "denied " + secret},
    "missing": {"code": -32011, "data": secret},
}
for line in sys.stdin:
    request = json.loads(line)
    method = request["method"]
    if method == failing:
        print(json.dumps({"jsonrpc": "2.0", "id": 9001, "result": {"stale": secret}}))
        reply = {"error": replies[sys.argv[2]]}
    elif method == "initialize":
        reply = {"result": {"protocolVersion": 1}}
    elif method == "session/new":
        reply = {"result": {"sessionId": "redacted"}}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], **reply}))
"#;
    let expected = [
        ("message", -32010, "denied [REDACTED]"),
        ("missing", -32011, "{'code': -32011, 'data': '[REDACTED]'}"),
    ];
    for (shape, code, text) in expected {
        let mut options = scripted_options(&fixture, program);
        options
            .base_args
            .extend(["initialize".into(), shape.into()]);
        let Err(ClientError::Protocol {
            code: observed,
            message,
        }) = AcpClient::start(options, AcpCallbacks::default()).await
        else {
            panic!("expected the initialize RPC error");
        };
        assert_eq!((observed, message.as_str()), (code, text));

        let mut options = scripted_options(&fixture, program);
        options
            .base_args
            .extend(["session/prompt".into(), shape.into()]);
        let mut client = AcpClient::start(options, AcpCallbacks::default())
            .await
            .expect("start the redaction provider");
        let events = prompt(&mut client).await;
        client.stop().await;
        assert_eq!(
            events.expect("prompt error event"),
            [AcpEvent::Error {
                code: Some(code),
                message: text.into(),
            }]
        );
    }
}

#[tokio::test]
async fn prompt_result_without_object_stats_follows_python_fallbacks() {
    let fixture = Fixture::new("grok_handshake_prompt");
    for (result, stats) in [
        ("5", json!({})),
        ("[1]", json!({})),
        (r#"{"turn": 1}"#, json!({"turn": 1})),
        (r#"{"stats": None}"#, json!(null)),
    ] {
        let program = format!(
            r#"
import json
import sys
for line in sys.stdin:
    request = json.loads(line)
    result = {{"initialize": {{"protocolVersion": 1}}, "session/new": {{"sessionId": "s"}},
              "session/prompt": {result}}}[request["method"]]
    print(json.dumps({{"jsonrpc": "2.0", "id": request["id"], "result": result}}))
"#
        );
        let mut client = AcpClient::start(
            scripted_options(&fixture, &program),
            AcpCallbacks::default(),
        )
        .await
        .expect("start the fallback provider");
        let events = prompt(&mut client).await;
        client.stop().await;
        assert_eq!(
            events.expect("prompt result"),
            [AcpEvent::Result { stats }],
            "result {result}"
        );
    }
}

#[tokio::test]
async fn filesystem_write_call_is_delivered_before_the_write_runs() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let target = fixture.cwd.join("written.txt");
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
            result = {"sessionId": "writer"}
        case "session/prompt":
            print(json.dumps({"jsonrpc": "2.0", "id": 50, "method": "fs/write_text_file",
                              "params": {"sessionId": "writer", "path": sys.argv[1],
                                         "content": "written"}}), flush=True)
            reply = json.loads(sys.stdin.readline())
            result = {"stats": {"reply": reply}}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"#,
    );
    options.base_args.push(target.clone().into_os_string());
    let callbacks = AcpCallbacks {
        pre_tool: Some(allow()),
        ..AcpCallbacks::default()
    };
    let mut client = AcpClient::start(options, callbacks)
        .await
        .expect("start the writing provider");
    let mut stream = client
        .send(gobby_core::acp::PromptInput::Text("write".into()), None)
        .await
        .expect("send the prompt");
    let Some(Ok(AcpEvent::ToolCall(call))) = stream.next().await else {
        panic!("expected the write call event first");
    };
    assert_eq!(call["call_id"], "50");
    assert!(!target.exists(), "the write ran before its call event");
    let Some(Ok(AcpEvent::ToolResult(result))) = stream.next().await else {
        panic!("expected the write result after resuming");
    };
    assert_eq!(result["success"], true);
    assert_eq!(
        std::fs::read_to_string(&target).expect("written file"),
        "written"
    );
    let Some(Ok(AcpEvent::Result { stats })) = stream.next().await else {
        panic!("expected the prompt result");
    };
    assert_eq!(
        stats["reply"],
        json!({"jsonrpc": "2.0", "id": 50, "result": null})
    );
    drop(stream);
    client.stop().await;
}

#[tokio::test]
async fn filesystem_roots_follow_accepted_directories_and_reset_on_resume() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let accepted = fixture.root.join("accepted");
    let omitted = fixture.root.join("omitted");
    for directory in [&accepted, &omitted] {
        std::fs::create_dir(directory).expect("additional directory");
        std::fs::write(directory.join("f.txt"), "x\n").expect("seed file");
    }
    let mut options = scripted_options(
        &fixture,
        r#"
import json
import sys
accepted, omitted = sys.argv[1:3]
session = None
next_id = 100
def readable(path):
    global next_id
    next_id += 1
    print(json.dumps({"jsonrpc": "2.0", "id": next_id, "method": "fs/read_text_file",
                      "params": {"sessionId": session, "path": path + "/f.txt"}}), flush=True)
    reply = json.loads(sys.stdin.readline())
    assert reply["id"] == next_id
    return "error" not in reply
for line in sys.stdin:
    request = json.loads(line)
    match request["method"]:
        case "initialize":
            result = {"protocolVersion": 1, "agentCapabilities": {"sessionCapabilities": {
                "additionalDirectories": {}, "resume": {}}}}
        case "session/new":
            assert request["params"]["additionalDirectories"] == [accepted, omitted]
            session = "first"
            result = {"sessionId": session, "additionalDirectories": [accepted, "/elsewhere"]}
        case "session/resume":
            session = request["params"]["sessionId"]
            result = {"sessionId": session}
        case "session/prompt":
            result = {"stats": {"accepted": readable(accepted), "omitted": readable(omitted)}}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
"#,
    );
    options.base_args.extend([
        accepted.clone().into_os_string(),
        omitted.clone().into_os_string(),
    ]);
    options.additional_directories = vec![accepted.clone(), omitted.clone()];
    let mut client = AcpClient::start(options, AcpCallbacks::default())
        .await
        .expect("start the scoped provider");
    let events = prompt(&mut client).await.expect("first session prompt");
    assert_eq!(
        events,
        [AcpEvent::Result {
            stats: json!({"accepted": true, "omitted": false})
        }]
    );
    client
        .session_request(
            "session/resume",
            json!({"sessionId": "second", "cwd": fixture.cwd}),
        )
        .await
        .expect("resume another session");
    let events = prompt(&mut client).await.expect("resumed session prompt");
    client.stop().await;
    assert_eq!(
        events,
        [AcpEvent::Result {
            stats: json!({"accepted": false, "omitted": false})
        }]
    );
}

#[tokio::test]
async fn dropped_prompt_cancel_reaches_the_provider_before_the_next_prompt() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let mut client = AcpClient::start(
        scripted_options(
            &fixture,
            r#"
import json
import sys
order = []
pending = None
for line in sys.stdin:
    request = json.loads(line)
    order.append(request["method"])
    match request["method"]:
        case "initialize":
            reply = {"id": request["id"], "result": {"protocolVersion": 1}}
        case "session/new":
            reply = {"id": request["id"], "result": {"sessionId": "ordered"}}
        case "session/cancel":
            reply = {"id": pending, "result": {"stopReason": "cancelled"}}
        case "session/prompt" if pending is None:
            pending = request["id"]
            continue
        case "session/prompt":
            reply = {"id": request["id"], "result": {"stats": {"order": order[2:]}}}
    print(json.dumps({"jsonrpc": "2.0", **reply}), flush=True)
"#,
        ),
        AcpCallbacks::default(),
    )
    .await
    .expect("start the ordering provider");
    let first = client
        .send(gobby_core::acp::PromptInput::Text("first".into()), None)
        .await
        .expect("send the first prompt");
    drop(first);
    let events = prompt(&mut client).await.expect("second prompt");
    client.stop().await;
    assert_eq!(
        events,
        [AcpEvent::Result {
            stats: json!({"order": ["session/prompt", "session/cancel", "session/prompt"]})
        }]
    );
}

#[tokio::test]
async fn sandbox_cleanup_runs_once_before_the_stop_ladder() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let exited = fixture.root.join("provider-exited");
    let mut options = scripted_options(
        &fixture,
        r#"
import json
from pathlib import Path
import sys
for line in sys.stdin:
    request = json.loads(line)
    result = {"initialize": {"protocolVersion": 1},
              "session/new": {"sessionId": "sandboxed"}}[request["method"]]
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
Path(sys.argv[1]).touch()
"#,
    );
    options.base_args.push(exited.clone().into_os_string());
    options.sandbox = Some(SandboxOptions {
        policy: json!({"enabled": true}),
        run_id: None,
    });
    let cleanups = Arc::new(AtomicUsize::new(0));
    let after_exit = Arc::new(AtomicUsize::new(0));
    let (observed, late) = (cleanups.clone(), after_exit.clone());
    let callbacks = AcpCallbacks {
        sandbox_prepare: Some(Arc::new(move |request| {
            let (observed, late, exited) = (observed.clone(), late.clone(), exited.clone());
            Box::pin(async move {
                Ok(SandboxLaunch {
                    argv: request.argv,
                    environment_overlay: Default::default(),
                    cleanup: Box::new(move || {
                        observed.fetch_add(1, Ordering::SeqCst);
                        if exited.exists() {
                            late.fetch_add(1, Ordering::SeqCst);
                        }
                    }),
                })
            })
        })),
        ..AcpCallbacks::default()
    };
    let mut client = AcpClient::start(options, callbacks)
        .await
        .expect("start the sandboxed provider");
    assert_eq!(cleanups.load(Ordering::SeqCst), 0);
    client.stop().await;
    client.stop().await;
    drop(client);
    assert_eq!(cleanups.load(Ordering::SeqCst), 1);
    assert_eq!(
        after_exit.load(Ordering::SeqCst),
        0,
        "cleanup ran after the provider exited"
    );
}

#[tokio::test]
async fn provider_error_redaction_survives_quote_and_backslash_escaping() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let program = r#"
import json
import os
import sys
secret = os.environ["SYNTHETIC_QUOTED_KEY"]
failing = sys.argv[1]
replies = {
    "message": {"code": -32020, "message": "denied " + secret},
    "missing": {"code": -32021, "data": secret},
    "nested": {"code": -32022, "message": {"detail": secret}},
    "missing_key": {"code": -32023, secret: 1},
    "nested_key": {"code": -32024, "message": {secret: "detail"}},
}
for line in sys.stdin:
    request = json.loads(line)
    method = request["method"]
    if method == failing:
        reply = {"error": replies[sys.argv[2]]}
    elif method == "initialize":
        reply = {"result": {"protocolVersion": 1}}
    elif method == "session/new":
        reply = {"result": {"sessionId": "quoted"}}
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], **reply}))
"#;
    let secret = r#"synthetic'quoted\credential"value"#;
    let expected = [
        ("message", -32020, "denied [REDACTED]"),
        ("missing", -32021, "{'code': -32021, 'data': '[REDACTED]'}"),
        ("nested", -32022, "{'detail': '[REDACTED]'}"),
        ("missing_key", -32023, "{'code': -32023, '[REDACTED]': 1}"),
        ("nested_key", -32024, "{'[REDACTED]': 'detail'}"),
    ];
    for (shape, code, text) in expected {
        for failing in ["initialize", "session/prompt"] {
            let mut options = scripted_options(&fixture, program);
            options.base_args.extend([failing.into(), shape.into()]);
            options
                .required_env
                .insert("SYNTHETIC_QUOTED_KEY".into(), secret.into());
            let observed = if failing == "initialize" {
                match AcpClient::start(options, AcpCallbacks::default()).await {
                    Err(ClientError::Protocol { code, message }) => (Some(code), message),
                    _ => panic!("expected the initialize RPC error"),
                }
            } else {
                let mut client = AcpClient::start(options, AcpCallbacks::default())
                    .await
                    .expect("start the quoted-credential provider");
                let events = prompt(&mut client).await;
                client.stop().await;
                match events.expect("prompt error event").as_slice() {
                    [AcpEvent::Error { code, message }] => (*code, message.clone()),
                    other => panic!("expected one prompt error event, got {other:?}"),
                }
            };
            assert_eq!(
                (observed.0, observed.1.as_str()),
                (Some(code), text),
                "{failing} {shape}"
            );
            assert!(!observed.1.contains("credential"), "{failing} {shape}");
        }
    }
}
