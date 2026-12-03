use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use gobby_core::acp::claude::{
    ClaudeCallbacks, ClaudeClient, ClaudeControlRequest, ClaudeEvent, ClaudeLaunchOptions,
};
use gobby_core::acp::{CallbackError, ClientError, PromptInput, SandboxLaunch, SessionId};
use serde_json::{Value, json};

use super::fixtures::{Fixture, IDENTITY_KEYS, PROMPT, document, python, repo};

fn recording_options(fixture: &Fixture) -> ClaudeLaunchOptions {
    ClaudeLaunchOptions {
        cli_path: Some(fixture.bin.join("claude")),
        cwd: fixture.cwd.clone(),
        parent_env: fixture.baseline.clone(),
        required_env: [("MCP_TIMEOUT".into(), "120000".into())].into(),
        system_prompt: Some("You are the agent wire recording.".into()),
        allowed_tools: vec!["mcp__wire__*".into()],
        permission_mode: Some("default".into()),
        include_partial_messages: true,
        ..ClaudeLaunchOptions::default()
    }
}

async fn connect(options: ClaudeLaunchOptions, callbacks: ClaudeCallbacks) -> ClaudeClient {
    ClaudeClient::connect(options, callbacks)
        .await
        .expect("Claude should acknowledge initialization")
}

async fn next_event(client: &ClaudeClient) -> ClaudeEvent {
    client
        .receive()
        .await
        .expect("Claude event before EOF")
        .expect("decoded Claude event")
}

async fn receive_result(client: &ClaudeClient) -> Value {
    loop {
        if let ClaudeEvent::Result(result) = next_event(client).await {
            return result;
        }
    }
}

macro_rules! claude_recordings {
    ($($name:ident),+ $(,)?) => {
        $(
            #[tokio::test]
            async fn $name() {
                replay(stringify!($name)).await;
            }
        )+

        #[test]
        fn claude_replay_covers_every_manifest_session_in_order() {
            let manifest = document(repo().join("tests/contracts/agent_wire/manifest.json"));
            let names: Vec<_> = manifest["sessions"]
                .as_array()
                .expect("manifest sessions")
                .iter()
                .filter_map(Value::as_str)
                .filter(|name| name.starts_with("claude_"))
                .collect();
            assert_eq!(names, [$(stringify!($name)),+]);
        }
    };
}

claude_recordings!(
    claude_initialize_prompt,
    claude_can_use_tool,
    claude_hook_callback,
    claude_mcp_message,
    claude_interrupt,
    claude_set_permission_mode,
    claude_set_model,
);

async fn replay(name: &str) {
    let fixture = Fixture::new(name);
    let mut options = recording_options(&fixture);
    if name == "claude_hook_callback" {
        options.hooks = Some(json!({
            "PreToolUse": [{"matcher": "Bash", "hookCallbackIds": ["hook_0"]}]
        }));
    }
    if name == "claude_mcp_message" {
        options.mcp_servers = Some(json!({"wire": {"type": "sdk", "name": "wire"}}));
    }
    let callbacks = ClaudeCallbacks {
        control: Some(Arc::new(|request| {
            Box::pin(async move { replay_control(request) })
        })),
    };
    let mut client = connect(options, callbacks).await;
    match name {
        "claude_set_model" => client.set_model(Some("claude-agent-wire")).await.unwrap(),
        "claude_set_permission_mode" => client.set_permission_mode("acceptEdits").await.unwrap(),
        _ => {
            client
                .query(PromptInput::Text(PROMPT.into()))
                .await
                .unwrap();
            if name == "claude_interrupt" {
                client.interrupt().await.expect("interrupt acknowledgement");
            }
            if name == "claude_initialize_prompt" {
                assert!(
                    matches!(next_event(&client).await, ClaudeEvent::System(data)
                    if data["subtype"] == "init" && data["session_id"] == "session-1")
                );
            }
            let result = receive_result(&client).await;
            assert_eq!(result["result"], "hello from the fake agent", "{name}");
            assert_eq!(
                result["usage"],
                json!({"input_tokens": 0, "output_tokens": 0})
            );
        }
    }
    assert!(client.receive().await.is_none(), "{name}: fixture EOF");
    client.disconnect().await.unwrap();
    fixture.assert_wire(fixture.capture());
}

fn replay_control(request: ClaudeControlRequest) -> Result<Value, CallbackError> {
    match request {
        ClaudeControlRequest::Permission(input) => {
            assert_eq!(input["tool_name"], "Bash");
            assert_eq!(input["tool_use_id"], "toolu_1");
            Ok(json!({"behavior": "allow", "updatedInput": input["input"]}))
        }
        ClaudeControlRequest::Hook(input) => {
            assert_eq!(input["callback_id"], "hook_0");
            assert_eq!(input["input"]["tool_name"], "Bash");
            Ok(json!({"hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "permissionDecision": "allow",
                "permissionDecisionReason": "agent wire hook",
            }}))
        }
        ClaudeControlRequest::Mcp(input) => {
            assert_eq!(input["server_name"], "wire");
            let message = &input["message"];
            let result = match message["method"].as_str() {
                Some("initialize") => json!({
                    "capabilities": {"experimental": {}, "tools": {"listChanged": false}},
                    "protocolVersion": message["params"]["protocolVersion"],
                    "serverInfo": {"name": "wire", "version": "1.0.0"},
                }),
                Some("tools/list") => json!({"tools": [{
                    "description": "Echo the given text back.",
                    "inputSchema": {"properties": {"text": {"type": "string"}},
                                    "required": ["text"], "type": "object"},
                    "name": "echo",
                }]}),
                Some("tools/call") => {
                    assert_eq!(message["params"]["name"], "echo");
                    json!({"content": [{"text": message["params"]["arguments"]["text"],
                                       "type": "text"}], "isError": false})
                }
                _ => return Err(CallbackError("unexpected fixture MCP method".into())),
            };
            Ok(json!({"jsonrpc": "2.0", "id": message["id"], "result": result}))
        }
    }
}

const SCRIPT_PREAMBLE: &str = r#"
import json, os, sys

def read():
    return json.loads(sys.stdin.readline())

def send(frame):
    print(json.dumps(frame), flush=True)

def control(message, payload=None):
    send({"type": "control_response", "response": {"subtype": "success", "request_id": message["request_id"], "response": payload or {}}})

def observation(**data):
    send({"type": "system", "subtype": "fixture", **data})

if sys.argv[1:] == ["-v"] or sys.argv[1:] == ["--version"]:
    print("2.1.0 (Claude Code)")
    sys.exit(0)

initialize = read()
assert initialize["request"]["subtype"] == "initialize"
control(initialize)
"#;

fn scripted_options(fixture: &Fixture, body: &str) -> ClaudeLaunchOptions {
    let script = fixture.root.join("scripted-claude");
    fs::write(
        &script,
        format!("#!{}\n{SCRIPT_PREAMBLE}\n{body}", python().display()),
    )
    .unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o700)).unwrap();
    ClaudeLaunchOptions {
        cli_path: Some(script),
        ..recording_options(fixture)
    }
}

async fn observation(client: &ClaudeClient) -> Value {
    let event = next_event(client).await;
    let ClaudeEvent::System(data) = event else {
        panic!("expected system observation, got {event:?}");
    };
    assert_eq!(data["subtype"], "fixture");
    data
}

const LAUNCH_ENV_SCRIPT: &str = r#"
identities = ["GOBBY_TERMINAL_ID", "GOBBY_NODE_ID", "GOBBY_NODE_REF", "GOBBY_WORKSPACE_ID", "GOBBY_TAB_ID", "GOBBY_PANE_ID", "GOBBY_PANE_REF"]
observation(
    env={key: os.environ.get(key) for key in ["CLAUDE_CODE_ENTRYPOINT", "CLAUDE_AGENT_SDK_VERSION", "MCP_TIMEOUT", "GOBBY_SESSION_ID", "GOBBY_SOURCE", "GOBBY_PROJECT_ID", "SDK_OVERRIDE", "SRT_ONLY"]},
    pwd_matches=os.environ.get("PWD") == os.getcwd(),
    token_present="GOBBY_AGENT_API_TOKEN" in os.environ,
    token_explicit=os.environ.get("GOBBY_AGENT_API_TOKEN") == "synthetic-explicit-token",
    identities=[key for key in identities if key in os.environ],
    argv=sys.argv[1:],
)
"#;

#[tokio::test]
async fn claude_child_env_matches_sdk_and_fixture() {
    let fixture = Fixture::new("claude_initialize_prompt");
    let mut options = scripted_options(&fixture, LAUNCH_ENV_SCRIPT);
    options.env_overrides = [
        ("SDK_OVERRIDE".into(), "synthetic-overlay".into()),
        ("MCP_TIMEOUT".into(), "1".into()),
    ]
    .into();
    options.required_env.extend([
        ("GOBBY_SESSION_ID".into(), "synthetic-session".into()),
        ("GOBBY_SOURCE".into(), "claude".into()),
        ("GOBBY_PROJECT_ID".into(), "synthetic-project".into()),
    ]);
    let client = connect(options, ClaudeCallbacks::default()).await;
    let observed = observation(&client).await;
    assert_eq!(
        observed["env"],
        json!({
            "CLAUDE_CODE_ENTRYPOINT": "sdk-py", "CLAUDE_AGENT_SDK_VERSION": "0.2.144",
            "MCP_TIMEOUT": "120000", "GOBBY_SESSION_ID": "synthetic-session",
            "GOBBY_SOURCE": "claude", "GOBBY_PROJECT_ID": "synthetic-project",
            "SDK_OVERRIDE": "synthetic-overlay", "SRT_ONLY": null,
        })
    );
    assert_eq!(observed["pwd_matches"], true);
    client.disconnect().await.unwrap();
}

fn seed_daemon_identity(options: &mut ClaudeLaunchOptions) {
    options.parent_env.insert(
        "GOBBY_AGENT_API_TOKEN".into(),
        "synthetic-base-token".into(),
    );
    for key in IDENTITY_KEYS {
        options
            .parent_env
            .insert(key.into(), "synthetic-base-identity".into());
    }
}

#[tokio::test]
async fn claude_non_srt_base_env_excludes_daemon_token() {
    for explicit in [false, true] {
        let fixture = Fixture::new("claude_initialize_prompt");
        let mut options = scripted_options(&fixture, LAUNCH_ENV_SCRIPT);
        seed_daemon_identity(&mut options);
        if explicit {
            options.env_overrides.insert(
                "GOBBY_AGENT_API_TOKEN".into(),
                "synthetic-explicit-token".into(),
            );
        }
        let client = connect(options, ClaudeCallbacks::default()).await;
        let observed = observation(&client).await;
        assert_eq!(observed["token_present"], explicit);
        assert_eq!(observed["token_explicit"], explicit);
        assert_eq!(observed["identities"], json!([]));
        client.disconnect().await.unwrap();
    }
}

fn prepared_launch(path: PathBuf, cleanup: Arc<AtomicUsize>) -> SandboxLaunch {
    SandboxLaunch {
        argv: vec![path.into_os_string()],
        environment_overlay: [
            ("GOBBY_AGENT_API_TOKEN".into(), "synthetic-srt-token".into()),
            ("SRT_ONLY".into(), "synthetic-sandbox-overlay".into()),
        ]
        .into(),
        cleanup: Box::new(move || {
            cleanup.fetch_add(1, Ordering::SeqCst);
        }),
    }
}

#[tokio::test]
async fn claude_srt_env_strips_token_after_final_merge() {
    let fixture = Fixture::new("claude_initialize_prompt");
    let mut options = scripted_options(&fixture, LAUNCH_ENV_SCRIPT);
    seed_daemon_identity(&mut options);
    options.required_env.insert(
        "GOBBY_AGENT_API_TOKEN".into(),
        "synthetic-explicit-token".into(),
    );
    let cleanup = Arc::new(AtomicUsize::new(0));
    let script = options
        .cli_path
        .replace(fixture.root.join("must-not-launch-unwrapped"))
        .unwrap();
    options.prepared_launch = Some(prepared_launch(script, cleanup.clone()));
    {
        let client = connect(options, ClaudeCallbacks::default()).await;
        let observed = observation(&client).await;
        assert_eq!(observed["env"]["SRT_ONLY"], "synthetic-sandbox-overlay");
        assert_eq!(observed["token_present"], false);
        assert_eq!(observed["identities"], json!([]));
        assert_eq!(cleanup.load(Ordering::SeqCst), 0);
        client.disconnect().await.unwrap();
    }
    assert_eq!(cleanup.load(Ordering::SeqCst), 1);
}

/// A disconnect that is cancelled mid-teardown, or that races another caller,
/// never reports success before the child is stopped and the launch cleaned up.
#[tokio::test]
async fn claude_disconnect_survives_cancellation_and_concurrent_callers() {
    for concurrent in [false, true] {
        let fixture = Fixture::new("claude_initialize_prompt");
        let mut options = scripted_options(&fixture, "sys.stdin.read()\n");
        let cleanup = Arc::new(AtomicUsize::new(0));
        let script = options.cli_path.take().unwrap();
        options.prepared_launch = Some(prepared_launch(script, cleanup.clone()));
        let client = connect(options, ClaudeCallbacks::default()).await;
        if concurrent {
            let (first, second) = tokio::join!(client.disconnect(), async {
                client.disconnect().await.unwrap();
                cleanup.load(Ordering::SeqCst)
            });
            first.unwrap();
            assert_eq!(second, 1, "a concurrent disconnect waits for teardown");
        } else {
            let mut cancelled = Box::pin(client.disconnect());
            let poll = std::future::poll_fn(|context| {
                std::task::Poll::Ready(cancelled.as_mut().poll(context).is_pending())
            });
            assert!(poll.await, "teardown suspends before the child exits");
            drop(cancelled);
            client.disconnect().await.unwrap();
            assert_eq!(
                cleanup.load(Ordering::SeqCst),
                1,
                "a disconnect after a cancelled one completes teardown"
            );
        }
        client.disconnect().await.unwrap();
        drop(client);
        assert_eq!(cleanup.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn claude_prepared_launch_is_cleaned_on_connect_failure() {
    let fixture = Fixture::new("claude_initialize_prompt");
    let cleanup = Arc::new(AtomicUsize::new(0));
    let mut options = recording_options(&fixture);
    options.prepared_launch = Some(prepared_launch(
        fixture.root.join("missing-wrapper"),
        cleanup.clone(),
    ));
    assert!(
        ClaudeClient::connect(options, ClaudeCallbacks::default())
            .await
            .is_err()
    );
    assert_eq!(
        cleanup.load(Ordering::SeqCst),
        1,
        "cleanup after failed prepared launch"
    );
}

#[tokio::test]
async fn claude_frame_buffer_defaults_to_one_mib_and_accepts_override() {
    const SDK_LIMIT: usize = 1024 * 1024;
    for override_size in [None, Some(2 * SDK_LIMIT)] {
        let fixture = Fixture::new("claude_initialize_prompt");
        let body = format!("observation(text='x' * {SDK_LIMIT})");
        let mut options = scripted_options(&fixture, &body);
        options.max_buffer_size = override_size;
        let client = connect(options, ClaudeCallbacks::default()).await;
        let received = client.receive().await;
        if override_size.is_some() {
            assert!(matches!(received, Some(Ok(ClaudeEvent::System(frame)))
                if frame["text"].as_str().is_some_and(|text| text.len() == SDK_LIMIT)));
        } else {
            assert!(matches!(received, Some(Err(error))
                if error.to_string().contains("1048576") && error.to_string().contains("buffer")));
        }
        client.disconnect().await.unwrap();
    }
}

#[tokio::test]
async fn claude_reuses_active_session_for_query_and_restores_resume_options() {
    let fixture = Fixture::new("claude_initialize_prompt");
    let body = r#"
observation(argv=sys.argv[1:])
for turn in (1, 2):
    user = read()
    observation(user=user)
    send({"type": "system", "subtype": "init", "session_id": "active-session"})
    send({"type": "stream_event", "uuid": "event-1", "session_id": "active-session", "parent_tool_use_id": None, "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "piece"}}})
    send({"type": "assistant", "message": {"model": "fixture-model", "content": [{"type": "text", "text": "answer"}]}, "session_id": "active-session"})
    send({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "call-1", "content": "done"}]}, "session_id": "active-session"})
    send({"type": "result", "subtype": "success" if turn == 1 else "error_during_execution", "session_id": "active-session", "is_error": turn == 2, "duration_ms": 5, "duration_api_ms": 3, "num_turns": turn, "total_cost_usd": 0, "usage": {"input_tokens": 7, "output_tokens": 9}})
"#;
    let mut options = scripted_options(&fixture, body);
    let settings = fixture.root.join("isolated-settings.json");
    fs::write(&settings, "{}").unwrap();
    options.settings = Some(settings.clone());
    options.resume = Some(SessionId("saved-session".into()));
    options.continue_conversation = true;
    options.model = Some("fixture-model".into());
    options.effort = Some("high".into());
    let mut client = connect(options, ClaudeCallbacks::default()).await;
    let launch = observation(&client).await;
    let args: Vec<_> = launch["argv"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(args.contains(&"--resume=saved-session"));
    assert!(args.contains(&"--continue"));
    assert!(args.contains(&"--include-partial-messages"));
    assert!(args.contains(&"--setting-sources="));
    assert!(
        args.windows(2)
            .any(|args| args == ["--settings", settings.to_str().unwrap()])
    );
    assert!(!args.contains(&"--max-turns"));
    assert!(
        args.windows(2)
            .any(|args| args == ["--model", "fixture-model"])
    );
    assert!(args.windows(2).any(|args| args == ["--effort", "high"]));

    let blocks = vec![json!({"type": "text", "text": "second"})];
    for (turn, prompt, content, expected_session) in [
        (
            1,
            PromptInput::Text("first".into()),
            json!("first"),
            "default",
        ),
        (
            2,
            PromptInput::Blocks(blocks.clone()),
            json!(blocks),
            "default",
        ),
    ] {
        client.query(prompt).await.unwrap();
        assert_eq!(
            observation(&client).await["user"],
            json!({
                "type": "user", "session_id": expected_session, "parent_tool_use_id": null,
                "message": {"role": "user", "content": content},
            })
        );
        assert!(
            matches!(next_event(&client).await, ClaudeEvent::System(data)
            if data["subtype"] == "init" && data["session_id"] == "active-session")
        );
        assert!(
            matches!(next_event(&client).await, ClaudeEvent::Partial(data)
            if data["event"]["delta"]["text"] == "piece")
        );
        assert!(
            matches!(next_event(&client).await, ClaudeEvent::Assistant(data)
            if data["message"]["content"][0]["text"] == "answer")
        );
        assert!(matches!(next_event(&client).await, ClaudeEvent::User(data)
            if data["message"]["content"][0]["tool_use_id"] == "call-1"));
        let result = receive_result(&client).await;
        assert_eq!(result["session_id"], "active-session");
        assert_eq!(result["num_turns"], turn);
        assert_eq!(result["is_error"], turn == 2);
        assert_eq!(
            result["subtype"],
            if turn == 1 {
                "success"
            } else {
                "error_during_execution"
            }
        );
        assert_eq!(
            result["usage"],
            json!({"input_tokens": 7, "output_tokens": 9})
        );
    }
    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn claude_correlates_permission_hook_and_mcp_control_replies() {
    let fixture = Fixture::new("claude_initialize_prompt");
    let body = r#"
first, second = read(), read()
requests = {item["request"]["subtype"]: item for item in (first, second)}
for req_id, request in (
    ("permission-77", {"subtype": "can_use_tool", "tool_name": "Read", "input": {"path": "notes"}}),
    ("hook-33", {"subtype": "hook_callback", "callback_id": "hook_0", "input": {"hook_event_name": "PreToolUse"}}),
    ("mcp-12", {"subtype": "mcp_message", "server_name": "wire", "message": {"jsonrpc": "2.0", "id": 13, "method": "tools/list"}}),
):
    send({"type": "control_request", "request_id": req_id, "request": request})
replies = {reply["response"]["request_id"]: reply["response"] for reply in (read(), read(), read())}
control(requests["set_permission_mode"])
send({"type": "control_response", "response": {"subtype": "error", "request_id": requests["set_model"]["request_id"], "error": "fixture model refused"}})
observation(replies=replies)
"#;
    let mut options = scripted_options(&fixture, body);
    options.hooks = Some(json!({"PreToolUse": [{"hookCallbackIds": ["hook_0"]}]}));
    options.mcp_servers = Some(json!({"wire": {"type": "sdk", "name": "wire"}}));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let tracked = seen.clone();
    let callbacks = ClaudeCallbacks {
        control: Some(Arc::new(move |request| {
            let tracked = tracked.clone();
            Box::pin(async move {
                let (kind, response) = match request {
                    ClaudeControlRequest::Permission(input) => {
                        assert_eq!(input["tool_name"], "Read");
                        (
                            "permission",
                            json!({"behavior": "allow", "updatedInput": input["input"]}),
                        )
                    }
                    ClaudeControlRequest::Hook(input) => {
                        assert_eq!(input["callback_id"], "hook_0");
                        ("hook", json!({"continue": true}))
                    }
                    ClaudeControlRequest::Mcp(input) => {
                        assert_eq!(input["server_name"], "wire");
                        (
                            "mcp",
                            json!({"jsonrpc": "2.0", "id": input["message"]["id"], "result": {"tools": []}}),
                        )
                    }
                };
                tracked.lock().unwrap().push(kind);
                Ok(response)
            })
        })),
    };
    let client = connect(options, callbacks).await;
    let (model, permission, observed) = tokio::join!(
        client.set_model(Some("fixture-model")),
        client.set_permission_mode("acceptEdits"),
        observation(&client),
    );
    let model = model.expect_err("only the model request received a refusal");
    assert!(model.to_string().contains("fixture model refused"));
    permission.expect("correlated permission mode acknowledgement");
    let mut kinds = seen.lock().unwrap().clone();
    kinds.sort_unstable();
    assert_eq!(kinds, ["hook", "mcp", "permission"]);
    let replies = &observed["replies"];
    for id in ["permission-77", "hook-33", "mcp-12"] {
        assert_eq!(replies[id]["request_id"], id);
        assert_eq!(replies[id]["subtype"], "success");
    }
    assert_eq!(
        replies["permission-77"]["response"],
        json!({"behavior": "allow", "updatedInput": {"path": "notes"}})
    );
    assert_eq!(replies["hook-33"]["response"], json!({"continue": true}));
    assert_eq!(
        replies["mcp-12"]["response"]["mcp_response"],
        json!({"jsonrpc": "2.0", "id": 13, "result": {"tools": []}})
    );
    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn claude_failed_and_unknown_control_requests_return_errors() {
    let fixture = Fixture::new("claude_initialize_prompt");
    let body = r#"
for req_id, request in (
    ("callback-error", {"subtype": "can_use_tool", "tool_name": "Read", "input": {"path": "notes"}}),
    ("unknown-control", {"subtype": "unexpected_fixture_control"}),
):
    send({"type": "control_request", "request_id": req_id, "request": request})
    observation(reply=read())
model = read()
send({"type": "control_response", "response": {"subtype": "error", "request_id": model["request_id"], "error": "fixture model rejected"}})
"#;
    let options = scripted_options(&fixture, body);
    let callbacks = ClaudeCallbacks {
        control: Some(Arc::new(|_| {
            Box::pin(async { Err(CallbackError("fixture callback failed".into())) })
        })),
    };
    let client = connect(options, callbacks).await;
    for (id, detail) in [
        ("callback-error", "fixture callback failed"),
        ("unknown-control", "unexpected_fixture_control"),
    ] {
        let reply = observation(&client).await["reply"].clone();
        assert_eq!(reply["type"], "control_response");
        assert_eq!(reply["response"]["request_id"], id);
        assert_eq!(reply["response"]["subtype"], "error");
        assert!(
            reply["response"]["error"]
                .as_str()
                .unwrap_or_default()
                .contains(detail)
        );
    }
    let error = client
        .set_model(Some("rejected-model"))
        .await
        .expect_err("provider model refusal");
    assert!(error.to_string().contains("fixture model rejected"));
    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn claude_interrupt_eof_and_disconnect_retire_control_waiters() {
    for end in ["eof", "disconnect", "malformed"] {
        let fixture = Fixture::new("claude_initialize_prompt");
        let body = format!(
            r#"
interrupt = read()
assert interrupt["request"]["subtype"] == "interrupt"
control(interrupt)
user = read()
observation(prompt=user["message"]["content"])
request = read()
assert request["request"]["subtype"] == "set_model"
if {end:?} == "disconnect":
    observation(pending=True)
    sys.stdin.read()
elif {end:?} == "malformed":
    print('{{not-json}}', flush=True)
    sys.stdin.read()
"#
        );
        let mut client = connect(
            scripted_options(&fixture, &body),
            ClaudeCallbacks::default(),
        )
        .await;
        client.interrupt().await.expect("acknowledged interrupt");
        client
            .query(PromptInput::Text("after interrupt".into()))
            .await
            .unwrap();
        assert_eq!(observation(&client).await["prompt"], "after interrupt");
        let (request, ()) = tokio::join!(client.set_model(Some("pending-model")), async {
            match end {
                "disconnect" => {
                    assert_eq!(observation(&client).await["pending"], true);
                    client.disconnect().await.unwrap();
                }
                "malformed" => {
                    assert!(matches!(client.receive().await, Some(Err(error))
                        if error.to_string().to_lowercase().contains("json")));
                }
                _ => assert!(client.receive().await.is_none(), "clean process EOF"),
            }
        });
        assert!(
            matches!(
                request,
                Err(ClientError::UnexpectedEof(_)
                    | ClientError::Io(_)
                    | ClientError::Protocol { .. }
                    | ClientError::Refused(_))
            ),
            "{end} must retire the outstanding control request: {request:?}"
        );
        client.disconnect().await.unwrap();
    }
}
