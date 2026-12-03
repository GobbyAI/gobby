use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::acp::codex::{
    CodexCallbacks, CodexClient, CodexConnectionState, CodexLaunchOptions, CodexNotification,
    CodexNotificationCallback, CodexThreadOptions, CodexTurnOptions,
};
use gobby_core::acp::{CallbackError, ClientError, SessionId};
use serde_json::{Value, json};

use super::fixtures::{Fixture, PROMPT, document, python, repo};

const APPROVAL: &str = "item/commandExecution/requestApproval";
const LOGIN_VALUE: &str = "agent-wire-login-value";

#[derive(Default)]
struct ReceivedNotifications {
    entries: Mutex<Vec<(&'static str, CodexNotification)>>,
    delivered: tokio::sync::Notify,
}

impl ReceivedNotifications {
    async fn wait_for(&self, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while self.entries.lock().unwrap().len() < count {
                self.delivered.notified().await;
            }
        })
        .await
        .expect("Codex callbacks did not deliver the expected notifications");
    }
}

fn collect_notifications(
    received: &Arc<ReceivedNotifications>,
    subscriber: &'static str,
) -> CodexNotificationCallback {
    let received = Arc::clone(received);
    Arc::new(move |event| {
        let received = Arc::clone(&received);
        Box::pin(async move {
            received.entries.lock().unwrap().push((subscriber, event));
            received.delivered.notify_one();
            Ok(())
        })
    })
}

#[tokio::test]
async fn codex_notification_subscriptions_run_global_first_and_remove_individually() {
    let fixture = Fixture::new("codex_thread_turn");
    let options = scripted_options(
        &fixture,
        r#"
for sequence in (1, 2):
    status = request("account/status")
    send({"method": "synthetic/matched", "params": {"sequence": sequence}})
    send({"method": "synthetic/unmatched", "params": {"sequence": sequence}})
    reply(status, {})
"#,
    );
    let received = Arc::new(ReceivedNotifications::default());
    let callbacks = CodexCallbacks {
        notification: Some(collect_notifications(&received, "global")),
        ..CodexCallbacks::default()
    };
    let client = connect(options, callbacks).await;
    let first = client.add_notification_handler(
        "synthetic/matched",
        collect_notifications(&received, "first"),
    );
    client.add_notification_handler(
        "synthetic/matched",
        collect_notifications(&received, "second"),
    );
    client.account_status().await.unwrap();
    received.wait_for(4).await;
    client.remove_notification_handler(first);
    client.account_status().await.unwrap();
    received.wait_for(7).await;
    client.stop().await.unwrap();

    let entries = received.entries.lock().unwrap();
    let deliveries: Vec<_> = entries
        .iter()
        .map(|(name, event)| {
            (
                *name,
                event.method.as_str(),
                event.params["sequence"].as_i64(),
            )
        })
        .collect();
    assert_eq!(
        deliveries,
        [
            ("global", "synthetic/matched", Some(1)),
            ("first", "synthetic/matched", Some(1)),
            ("second", "synthetic/matched", Some(1)),
            ("global", "synthetic/unmatched", Some(1)),
            ("global", "synthetic/matched", Some(2)),
            ("second", "synthetic/matched", Some(2)),
            ("global", "synthetic/unmatched", Some(2)),
        ]
    );
}

#[tokio::test]
async fn codex_registers_approval_and_request_handlers_after_connect() {
    let fixture = Fixture::new("codex_thread_turn");
    let options = scripted_options(
        &fixture,
        r#"
approval = "item/commandExecution/requestApproval"
for methods in ((approval, "synthetic/late"), ("synthetic/late",)):
    status = request("account/status")
    responses = []
    for method in methods:
        send({"id": method, "method": method, "params": {}})
        responses.append(read())
    reply(status, {"responses": responses})
"#,
    );
    let client = connect(options, CodexCallbacks::default()).await;
    client.register_approval_handler(Arc::new(|method, params| {
        Box::pin(
            async move { Ok(json!({"decision": "decline", "method": method, "params": params})) },
        )
    }));
    client.register_request_handler(
        "synthetic/late",
        Arc::new(|params| Box::pin(async move { Ok(params) })),
    );
    let registered = client.account_status().await.unwrap();
    assert_eq!(
        registered["responses"],
        json!([
            {"jsonrpc": "2.0", "id": APPROVAL, "result": {
                "decision": "decline", "method": APPROVAL, "params": {"_gobby_request_id": APPROVAL}
            }},
            {"jsonrpc": "2.0", "id": "synthetic/late", "result": {"_gobby_request_id": "synthetic/late"}},
        ])
    );
    client.remove_request_handler("synthetic/late");
    let removed = client.account_status().await.unwrap();
    assert_eq!(
        removed["responses"],
        json!([{"jsonrpc": "2.0", "id": "synthetic/late", "result": {
            "decision": "decline", "method": "synthetic/late",
            "params": {"_gobby_request_id": "synthetic/late"}
        }}])
    );
    client.stop().await.unwrap();
}

#[tokio::test]
async fn codex_enriches_notifications_and_retires_cached_context() {
    let fixture = Fixture::new("codex_thread_turn");
    let options = scripted_options(
        &fixture,
        r#"
def notify(method, **params):
    send({"method": method, "params": params})
start = request("thread/start")
assert start["params"] == {"cwd": "synthetic-cwd"}
notify("thread/started", thread={"id": "thread-1", "cwd": "synthetic-cwd"})
reply(start, {"thread": {"id": "thread-1", "cwd": "synthetic-cwd"}})
turn = request("turn/start")
notify("turn/started", threadId="thread-1", turn={"id": "turn-1"})
reply(turn, {"turn": {"id": "turn-1", "status": "inProgress"}})
sync = request("account/status")
notify("turn/completed", threadId="thread-1", turn={"id": "turn-1", "status": "completed"})
notify("turn/started", threadId="thread-1", turn={"id": "turn-1"})
notify("thread/archive", threadId="thread-1")
notify("thread/started", thread={"id": "thread-1"})
notify("thread/started", thread={"id": "thread-2", "cwd": "second-cwd"})
notify("thread/closed", threadId="thread-2")
notify("synthetic/after-close", threadId="thread-2")
reply(sync, {})
"#,
    );
    let received = Arc::new(ReceivedNotifications::default());
    let client = connect(
        options,
        CodexCallbacks {
            notification: Some(collect_notifications(&received, "global")),
            ..CodexCallbacks::default()
        },
    )
    .await;
    let context = json!({"terminal_id": "synthetic-terminal"});
    let thread = client
        .start_thread(CodexThreadOptions {
            cwd: Some("synthetic-cwd".into()),
            terminal_context: Some(context.clone()),
            ..CodexThreadOptions::default()
        })
        .await
        .unwrap();
    client
        .start_turn(
            &thread.id,
            CodexTurnOptions {
                prompt: "synthetic user prompt".into(),
                ..CodexTurnOptions::default()
            },
        )
        .await
        .unwrap();
    client.account_status().await.unwrap();
    received.wait_for(9).await;
    client.stop().await.unwrap();

    let entries = received.entries.lock().unwrap();
    let [
        (_, started),
        (_, turn),
        _,
        (_, after_turn),
        (_, archived),
        (_, after_archive),
        _,
        (_, closed),
        (_, after_close),
    ] = entries.as_slice()
    else {
        panic!("expected nine notifications, got {}", entries.len());
    };
    assert_eq!(started.params["terminal_context"], context);
    assert_eq!(turn.params["cwd"], "synthetic-cwd");
    assert_eq!(turn.params["prompt"], "synthetic user prompt");
    assert!(after_turn.params.get("prompt").is_none());
    assert_eq!(archived.params["cwd"], "synthetic-cwd");
    assert!(after_archive.params.get("cwd").is_none());
    assert!(after_archive.params.get("terminal_context").is_none());
    assert_eq!(closed.params["cwd"], "second-cwd");
    assert!(after_close.params.get("cwd").is_none());
}

#[tokio::test]
async fn codex_preserves_thread_metadata_and_structured_turn_errors() {
    let fixture = Fixture::new("codex_thread_turn");
    let options = scripted_options(
        &fixture,
        r#"
reply(request("thread/start"), {"thread": {"id": "thread-1", "modelProvider": "synthetic-provider", "createdAt": 1234567890, "path": "/synthetic/transcript"}})
reply(request("thread/resume"), {"thread": {"id": "thread-2"}})
reply(request("turn/start"), {"turn": {"id": "turn-1", "status": "failed", "error": {"message": "synthetic error", "details": {"code": 42}}}})
"#,
    );
    let client = connect(options, CodexCallbacks::default()).await;
    let started = client
        .start_thread(CodexThreadOptions::default())
        .await
        .unwrap();
    assert_eq!(started.model_provider, "synthetic-provider");
    assert_eq!(started.created_at, 1_234_567_890);
    assert_eq!(started.path.as_deref(), Some("/synthetic/transcript"));
    let resumed = client
        .resume_thread(&SessionId("thread-2".into()))
        .await
        .unwrap();
    assert_eq!(resumed.model_provider, "openai");
    assert_eq!(resumed.created_at, 0);
    assert_eq!(resumed.path, None);
    let turn = client
        .start_turn(
            &started.id,
            CodexTurnOptions {
                prompt: "fixture".into(),
                ..CodexTurnOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        turn.error,
        Some(json!({"message": "synthetic error", "details": {"code": 42}}))
    );
    client.stop().await.unwrap();
}

#[tokio::test]
async fn codex_yields_terminal_failures_before_returning_the_error() {
    let fixture = Fixture::new("codex_thread_turn");
    let options = scripted_options(
        &fixture,
        r#"
cases = [
    ("turn/failed", {"error": "explicit failure"}),
    ("turn/completed", {"turn": {"id": "turn-1", "error": "completion failure"}}),
    ("turn/completed", {"turn": {"id": "turn-1", "status": "error"}}),
    ("turn/completed", {"turn": {"id": "turn-1", "status": "failed"}}),
    ("thread/closed", {}),
]
for method, params in cases:
    reply(request("turn/start"), {"turn": {"id": "turn-1", "status": "inProgress"}})
    send({"method": method, "params": {"threadId": "thread-1", **params}})
reply(request("account/status"), {})
"#,
    );
    let client = connect(options, CodexCallbacks::default()).await;
    for (method, diagnostic) in [
        ("turn/failed", "Codex turn failed: explicit failure"),
        ("turn/completed", "Codex turn failed: completion failure"),
        ("turn/completed", "Codex turn failed with status error"),
        ("turn/completed", "Codex turn failed with status failed"),
        (
            "thread/closed",
            "Codex thread thread-1 closed before turn completed",
        ),
    ] {
        let mut run = client
            .run_turn(
                &SessionId("thread-1".into()),
                CodexTurnOptions {
                    prompt: "fixture".into(),
                    ..CodexTurnOptions::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(run.next().await.unwrap().unwrap().method, method);
        let error = run.next().await.unwrap().unwrap_err().to_string();
        assert!(error.contains(diagnostic), "{error}");
        assert!(run.next().await.is_none());
    }
    client.account_status().await.unwrap();
    client.stop().await.unwrap();
}

#[tokio::test]
async fn codex_run_drains_buffered_events_before_provider_eof() {
    let fixture = Fixture::new("codex_thread_turn");
    let options = scripted_options(
        &fixture,
        r#"
reply(request("turn/start"), {"turn": {"id": "turn-1", "status": "inProgress"}})
for delta in ("first", "second"):
    send({"method": "item/agentMessage/delta", "params": {"threadId": "thread-1", "turnId": "turn-1", "delta": delta}})
request("account/status")
"#,
    );
    let client = connect(options, CodexCallbacks::default()).await;
    let mut run = client
        .run_turn(
            &SessionId("thread-1".into()),
            CodexTurnOptions {
                prompt: "fixture".into(),
                ..CodexTurnOptions::default()
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        client.account_status().await,
        Err(ClientError::UnexpectedEof(_))
    ));
    for expected in ["first", "second"] {
        assert_eq!(run.next().await.unwrap().unwrap().params["delta"], expected);
    }
    assert!(matches!(
        run.next().await,
        Some(Err(ClientError::UnexpectedEof(_)))
    ));
    assert!(run.next().await.is_none());
    client.stop().await.unwrap();
}

fn recording_options(fixture: &Fixture) -> CodexLaunchOptions {
    CodexLaunchOptions {
        command: fixture.bin.join("codex"),
        parent_env: fixture.baseline.clone(),
        ..CodexLaunchOptions::default()
    }
}

async fn connect(options: CodexLaunchOptions, callbacks: CodexCallbacks) -> CodexClient {
    let started = CodexClient::connect(options, callbacks).await;
    assert!(
        started.is_ok(),
        "expected Codex initialize and initialized handshake"
    );
    started.unwrap()
}

macro_rules! codex_recordings {
    ($($name:ident),+ $(,)?) => {
        $(
            #[tokio::test]
            async fn $name() {
                replay(stringify!($name)).await;
            }
        )+

        #[test]
        fn codex_replay_covers_every_manifest_session_in_order() {
            let manifest = document(repo().join("tests/contracts/agent_wire/manifest.json"));
            let names: Vec<_> = manifest["sessions"]
                .as_array()
                .expect("manifest sessions")
                .iter()
                .filter_map(Value::as_str)
                .filter(|name| name.starts_with("codex_"))
                .collect();
            assert_eq!(names, [$(stringify!($name)),+]);
        }
    };
}

codex_recordings!(
    codex_thread_turn,
    codex_account_login,
    codex_server_request_approval,
    codex_unhandled_server_request,
);

async fn replay(name: &str) {
    let fixture = Fixture::new(name);
    let mut callbacks = CodexCallbacks::default();
    if name == "codex_server_request_approval" {
        callbacks.approval = Some(Arc::new(|method, params| {
            Box::pin(async move {
                if method == APPROVAL
                    && params["_gobby_request_id"] == 0
                    && params["itemId"] == "item-1"
                {
                    return Ok(json!({"decision": "accept"}));
                }
                Err(CallbackError("unexpected scripted approval".into()))
            })
        }));
    }
    let client = connect(recording_options(&fixture), callbacks).await;
    assert_eq!(client.state(), CodexConnectionState::Connected);
    if name == "codex_account_login" {
        assert_eq!(
            client.login_with_api_key(LOGIN_VALUE).await.unwrap(),
            json!({})
        );
        assert_eq!(
            client.account_status().await.unwrap(),
            json!({"account": {"type": "apiKey"}})
        );
    } else {
        let thread = client
            .start_thread(CodexThreadOptions {
                cwd: Some(fixture.cwd.clone()),
                ..CodexThreadOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(thread.id, SessionId("thread-1".into()));
        let mut turn = client
            .run_turn(
                &thread.id,
                CodexTurnOptions {
                    prompt: PROMPT.into(),
                    ..CodexTurnOptions::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(turn.turn().id, "turn-1");
        assert_eq!(turn.turn().status, "inProgress");
        let delta = turn.next().await.unwrap().unwrap();
        assert_eq!(delta.method, "item/agentMessage/delta");
        assert_eq!(delta.params["delta"], "hello");
        let completed = turn.next().await.unwrap().unwrap();
        assert_eq!(completed.method, "turn/completed");
        assert_eq!(completed.params["turn"]["id"], "turn-1");
        assert!(turn.next().await.is_none());
    }
    // The fake publishes its capture after its last stdout frame. Let it reach
    // EOF before asking the client to terminate its child.
    tokio::time::timeout(Duration::from_secs(5), async {
        while client.state() == CodexConnectionState::Connected {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("recorded fake must exit after writing its capture");
    assert_eq!(client.state(), CodexConnectionState::Error);
    client.stop().await.unwrap();
    assert_eq!(client.state(), CodexConnectionState::Disconnected);
    fixture.assert_wire(fixture.capture());
}

const SCRIPT_PREAMBLE: &str = r#"
import json, os, sys

def read():
    return json.loads(sys.stdin.readline())

def send(frame):
    print(json.dumps({"jsonrpc": "2.0", **frame}), flush=True)

def reply(request, result):
    send({"id": request["id"], "result": result})

def request(method):
    message = read()
    assert message["method"] == method, message.get("method")
    return message

initialize = request("initialize")
reply(initialize, {"userAgent": "synthetic-codex-app-server"})
assert request("initialized")["params"] == {}
"#;

fn scripted_options(fixture: &Fixture, body: &str) -> CodexLaunchOptions {
    raw_scripted_options(fixture, &format!("{SCRIPT_PREAMBLE}\n{body}"))
}

fn raw_scripted_options(fixture: &Fixture, script: &str) -> CodexLaunchOptions {
    let command = fixture.root.join("scripted-codex");
    fs::write(&command, format!("#!{}\n{script}", python().display())).unwrap();
    fs::set_permissions(&command, fs::Permissions::from_mode(0o700)).unwrap();
    CodexLaunchOptions {
        command,
        ..recording_options(fixture)
    }
}

#[tokio::test]
async fn codex_child_removes_agent_token_and_forces_hook_marker() {
    let fixture = Fixture::new("codex_thread_turn");
    let mut options = scripted_options(
        &fixture,
        r#"
reply(request("account/status"), {
    "argv": sys.argv[1:],
    "token_present": "GOBBY_AGENT_API_TOKEN" in os.environ,
    "hooks_disabled": os.environ.get("GOBBY_HOOKS_DISABLED"),
    "overlay": os.environ.get("SYNTHETIC_OVERLAY"),
    "base": os.environ.get("SYNTHETIC_BASE"),
    "experimental": initialize.get("params", {}).get("capabilities"),
})
"#,
    );
    options.parent_env.extend([
        (
            "GOBBY_AGENT_API_TOKEN".into(),
            "synthetic-parent-token".into(),
        ),
        ("SYNTHETIC_BASE".into(), "base-value".into()),
        ("SYNTHETIC_OVERLAY".into(), "base-value".into()),
    ]);
    options.env_overrides.extend([
        (
            "GOBBY_AGENT_API_TOKEN".into(),
            "synthetic-override-token".into(),
        ),
        ("GOBBY_HOOKS_DISABLED".into(), "0".into()),
        ("SYNTHETIC_OVERLAY".into(), "overlay-value".into()),
    ]);
    options.global_args = vec!["--ask-for-approval".into(), "never".into()];
    options.config_overrides = vec!["one=true".into(), "two=false".into()];
    options.enabled_features = vec!["first".into(), "second".into()];
    options.disabled_features = vec!["third".into(), "fourth".into()];
    options.experimental_api = true;
    let client = connect(options, CodexCallbacks::default()).await;
    assert_eq!(
        client.account_status().await.unwrap(),
        json!({
            "argv": ["--ask-for-approval", "never", "app-server", "-c", "one=true", "-c", "two=false", "--enable", "first", "--enable", "second", "--disable", "third", "--disable", "fourth"],
            "token_present": false, "hooks_disabled": "1", "overlay": "overlay-value", "base": "base-value",
            "experimental": {"experimentalApi": true},
        })
    );
    client.stop().await.unwrap();
}

#[tokio::test]
async fn codex_threads_and_models_keep_params_and_sandbox_mapping() {
    let fixture = Fixture::new("codex_thread_turn");
    let options = scripted_options(
        &fixture,
        r#"
for ordinal, sandbox in enumerate(("read-only", "workspace-write", "danger-full-access", "synthetic-new-sandbox")):
    start = request("thread/start")
    assert start["params"] == {"model": "synthetic-model", "approvalPolicy": "never", "sandbox": sandbox, "ephemeral": True, "dynamicTools": [], "experimentalRawEvents": True}
    reply(start, {"thread": {"id": f"thread-{ordinal}", "ephemeral": True}})
resume = request("thread/resume")
assert resume["params"] == {"threadId": "thread-0"}
reply(resume, {"thread": {"preview": "resumed"}})
listing = request("thread/list")
assert listing["params"] == {"cursor": "thread-cursor", "limit": 25}
reply(listing, {"data": [{"id": "thread-0"}], "nextCursor": "thread-next"})
archive = request("thread/archive")
assert archive["params"] == {"threadId": "thread-0"}
reply(archive, {})
models = request("model/list")
assert models["params"] == {"limit": 100, "includeHidden": False}
reply(models, {"data": [{"id": "first"}, "malformed-model"], "nextCursor": "model-next"})
models = request("model/list")
assert models["params"] == {"limit": 100, "includeHidden": False, "cursor": "model-next"}
reply(models, {"data": [{"id": "second"}], "nextCursor": "model-next"})
"#,
    );
    let client = connect(options, CodexCallbacks::default()).await;
    for (ordinal, sandbox) in [
        "readOnly",
        "workspaceWrite",
        "dangerFullAccess",
        "synthetic-new-sandbox",
    ]
    .into_iter()
    .enumerate()
    {
        let thread = client
            .start_thread(CodexThreadOptions {
                model: Some("synthetic-model".into()),
                approval_policy: Some("never".into()),
                sandbox: Some(sandbox.into()),
                ephemeral: true,
                dynamic_tools: Some(Vec::new()),
                experimental_raw_events: true,
                ..CodexThreadOptions::default()
            })
            .await
            .unwrap();
        assert_eq!(thread.id, SessionId(format!("thread-{ordinal}")));
        assert!(thread.ephemeral);
    }
    let id = SessionId("thread-0".into());
    let resumed = client.resume_thread(&id).await.unwrap();
    assert_eq!(resumed.id, id);
    assert_eq!(resumed.preview, "resumed");
    let (threads, next) = client
        .list_threads(Some("thread-cursor"), 25)
        .await
        .unwrap();
    assert_eq!(threads[0].id, id);
    assert_eq!(next.as_deref(), Some("thread-next"));
    client.archive_thread(&id).await.unwrap();
    assert_eq!(
        client.list_models(100, false).await.unwrap(),
        [json!({"id": "first"}), json!({"id": "second"})]
    );
    client.stop().await.unwrap();
}

#[tokio::test]
async fn codex_turn_completion_and_cancel_preserve_notification_correlation() {
    let fixture = Fixture::new("codex_thread_turn");
    let options = scripted_options(
        &fixture,
        r#"
first = request("turn/start")
assert first["params"] == {"threadId": "thread-1", "input": [{"type": "text", "text": "injected context"}, {"type": "text", "text": "first"}, {"type": "image", "url": "https://example.invalid/a.png"}, {"type": "localImage", "path": "b.png"}], "effort": "high"}
reply(first, {"turn": {"id": "turn-1", "status": "inProgress"}})
send({"method": "turn/completed", "params": {"threadId": "other", "turn": {"id": "turn-1", "status": "completed"}}})
send({"method": "item/agentMessage/delta", "params": {"threadId": "thread-1", "turnId": "other", "delta": "unrelated"}})
send({"method": "item/agentMessage/delta", "params": {"threadId": "thread-1", "turnId": "turn-1", "delta": "first reply"}})
send({"method": "turn/completed", "params": {"threadId": "thread-1", "turn": {"id": "turn-1", "status": "completed"}}})
second = request("turn/start")
assert second["params"]["threadId"] == "thread-1"
reply(second, {"turn": {"id": "turn-2", "status": "inProgress"}})
interrupt = request("turn/interrupt")
assert interrupt["params"] == {"threadId": "thread-1", "turnId": "turn-2"}
reply(interrupt, {})
reply(request("account/status"), {"connection": "open"})
"#,
    );
    let client = connect(options, CodexCallbacks::default()).await;
    let thread = SessionId("thread-1".into());
    let mut first = client
        .run_turn(
            &thread,
            CodexTurnOptions {
                prompt: "first".into(),
                context_prefix: Some("injected context".into()),
                images: vec!["https://example.invalid/a.png".into(), "b.png".into()],
                effort: Some("high".into()),
                ..CodexTurnOptions::default()
            },
        )
        .await
        .unwrap();
    let delta = first.next().await.unwrap().unwrap();
    assert_eq!(delta.params["delta"], "first reply");
    let ended = first.next().await.unwrap().unwrap();
    assert_eq!(ended.method, "turn/completed");
    assert_eq!(ended.params["threadId"], "thread-1");
    assert!(first.next().await.is_none());
    let mut second = client
        .run_turn(
            &thread,
            CodexTurnOptions {
                prompt: "second".into(),
                ..CodexTurnOptions::default()
            },
        )
        .await
        .unwrap();
    second.cancel().await.unwrap();
    assert!(second.next().await.is_none());
    assert_eq!(client.account_status().await.unwrap()["connection"], "open");
    client.stop().await.unwrap();
}

#[tokio::test]
async fn codex_server_requests_inject_id_and_keep_handler_error_codes() {
    let fixture = Fixture::new("codex_thread_turn");
    let options = scripted_options(
        &fixture,
        r#"
status = request("account/status")
responses = []
for method, identifier in (("synthetic/ok", "wire-id"), ("synthetic/fail", 0), ("synthetic/missing", 2)):
    send({"method": method, "id": identifier, "params": {"_gobby_request_id": "stale", "payload": "preserved"}})
    responses.append(read())
reply(status, {"responses": responses})
"#,
    );
    let mut callbacks = CodexCallbacks::default();
    callbacks.requests.insert(
        "synthetic/ok".into(),
        Arc::new(|params| Box::pin(async move { Ok(params) })),
    );
    callbacks.requests.insert(
        "synthetic/fail".into(),
        Arc::new(|params| {
            Box::pin(async move {
                if params["_gobby_request_id"] == 0 {
                    Err(CallbackError("synthetic handler exception".into()))
                } else {
                    Ok(Value::Null)
                }
            })
        }),
    );
    let client = connect(options, callbacks).await;
    let status = client.account_status().await.unwrap();
    assert_eq!(
        status["responses"],
        json!([
            {"jsonrpc": "2.0", "id": "wire-id", "result": {"_gobby_request_id": "wire-id", "payload": "preserved"}},
            {"jsonrpc": "2.0", "id": 0, "error": {"code": -32603, "message": "synthetic handler exception"}},
            {"jsonrpc": "2.0", "id": 2, "error": {"code": -32601, "message": "No handler registered for synthetic/missing"}},
        ])
    );
    client.stop().await.unwrap();
}

#[tokio::test]
async fn codex_stdout_skips_malformed_frames_and_eof_retires_waiters() {
    let fixture = Fixture::new("codex_thread_turn");
    let options = scripted_options(
        &fixture,
        r#"
first = request("account/status")
print("\nnot JSON\n{", flush=True)
reply(first, {"status": "read after malformed frames"})
request("account/status")
request("account/status")
"#,
    );
    let client = connect(options, CodexCallbacks::default()).await;
    assert_eq!(
        client.account_status().await.unwrap()["status"],
        "read after malformed frames"
    );
    let (first, second) = tokio::join!(client.account_status(), client.account_status());
    assert!(matches!(first, Err(ClientError::UnexpectedEof(_))));
    assert!(matches!(second, Err(ClientError::UnexpectedEof(_))));
    client.stop().await.unwrap();
}

#[tokio::test]
async fn codex_child_drains_stderr_mid_turn_while_waiting_for_stdout() {
    let fixture = Fixture::new("codex_thread_turn");
    let options = scripted_options(
        &fixture,
        r#"
turn = request("turn/start")
reply(turn, {"turn": {"id": "turn-1", "status": "inProgress"}})
sys.stderr.write("x" * (2 * 64 * 1024))
sys.stderr.flush()
send({"method": "turn/completed", "params": {"threadId": "thread-1", "turn": {"id": "turn-1", "status": "completed"}}})
"#,
    );
    let client = connect(options, CodexCallbacks::default()).await;
    let thread = SessionId("thread-1".into());
    let mut turn = client
        .run_turn(
            &thread,
            CodexTurnOptions {
                prompt: "fill stderr pipe".into(),
                ..CodexTurnOptions::default()
            },
        )
        .await
        .unwrap();
    let completed = turn.next().await.unwrap().unwrap();
    assert_eq!(completed.method, "turn/completed");
    assert_eq!(completed.params["turn"]["id"], "turn-1");
    client.stop().await.unwrap();
}

#[tokio::test]
async fn codex_masks_nonempty_sensitive_overrides_by_name() {
    let fixture = Fixture::new("codex_thread_turn");
    let mut options = raw_scripted_options(
        &fixture,
        r#"
import json, os, sys
request = json.loads(sys.stdin.readline())
message = " ".join(os.environ[name] for name in ("synthetic_kEy", "synthetic_Token", "synthetic_secreT", "ordinary"))
print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "error": {"code": -32000, "message": message}}), flush=True)
print(message, file=sys.stderr, flush=True)
"#,
    );
    options.env_overrides.extend([
        ("synthetic_kEy".into(), "synthetic-key-value".into()),
        ("synthetic_Token".into(), "synthetic-token-value".into()),
        ("synthetic_secreT".into(), "synthetic-secret-value".into()),
        ("EMPTY_SECRET".into(), "".into()),
        ("ordinary".into(), "visible-ordinary-value".into()),
    ]);
    let started = CodexClient::connect(options, CodexCallbacks::default()).await;
    let error = started.err().expect("fake initialize must be rejected");
    let diagnostic = error.to_string();
    assert!(diagnostic.contains("[REDACTED] [REDACTED] [REDACTED] visible-ordinary-value"));
    for credential in [
        "synthetic-key-value",
        "synthetic-token-value",
        "synthetic-secret-value",
    ] {
        assert!(
            !diagnostic.contains(credential),
            "diagnostic leaked a synthetic credential"
        );
    }
}
