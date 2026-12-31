use std::fs;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use gobby_core::acp::{
    AcpCallbacks, AcpClient, AcpEvent, CallbackError, ClientError, PreToolCallback,
    PreToolDecision, PromptInput, SandboxLaunch, SandboxOptions,
};
use serde_json::{Value, json};

use crate::fixtures::{
    Fixture, IDENTITY_KEYS, PROMPT, allow, deny, document, prompt, python, replay, repo, response,
    with_requests,
};

macro_rules! recorded_cases {
    ($($name:ident),+ $(,)?) => {
        $(
            #[tokio::test]
            async fn $name() {
                let fixture = Fixture::new(stringify!($name));
                let events = replay(&fixture).await;
                assert!(
                    matches!(events.last(), Some(AcpEvent::Result { .. })),
                    "recorded dialogue must reach a successful prompt result"
                );
                fixture.assert_wire(fixture.capture());
                if stringify!($name) == "grok_handshake_pre_tool_bypass" {
                    for path in ["handshake.txt", "prompt.txt"] {
                        assert!(!fixture.cwd.join(path).exists(), "denied write took effect");
                    }
                }
            }
        )+
    };
}

recorded_cases!(
    grok_handshake_prompt,
    grok_fs_read_write,
    grok_terminal_lifecycle,
    grok_request_permission,
    grok_unknown_client_method,
    grok_fs_refuses_nested_git_path,
    grok_fs_refuses_root_inside_git_dir,
    grok_fs_refuses_outside_root,
    grok_terminal_env_allowlist,
    grok_terminal_output_character_boundary,
    grok_terminal_refuses_relative_cwd,
    grok_terminal_pre_tool_block,
    grok_handshake_pre_tool_bypass,
);

#[test]
fn grok_manifest_replay_covers_every_session_in_order() {
    let manifest = document(repo().join("tests/contracts/agent_wire/manifest.json"));
    let names: Vec<_> = manifest["sessions"]
        .as_array()
        .expect("manifest sessions")
        .iter()
        .filter_map(Value::as_str)
        .filter(|name| name.starts_with("grok_"))
        .collect();
    assert_eq!(
        names,
        [
            "grok_handshake_prompt",
            "grok_fs_read_write",
            "grok_terminal_lifecycle",
            "grok_request_permission",
            "grok_unknown_client_method",
            "grok_fs_refuses_nested_git_path",
            "grok_fs_refuses_root_inside_git_dir",
            "grok_fs_refuses_outside_root",
            "grok_terminal_env_allowlist",
            "grok_terminal_output_character_boundary",
            "grok_terminal_refuses_relative_cwd",
            "grok_terminal_pre_tool_block",
            "grok_handshake_pre_tool_bypass",
        ]
    );
}

#[tokio::test]
async fn acp_provider_base_env_excludes_daemon_token_and_identity() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let mut options = fixture.options();
    // The baseline omits the added synthetic values, so the capture detects admission by key.
    for key in IDENTITY_KEYS {
        options
            .base_env
            .insert(key.into(), "synthetic-pane-identity".into());
    }
    options.base_env.insert(
        "GOBBY_AGENT_API_TOKEN".into(),
        "synthetic-base-token".into(),
    );
    options
        .env_overrides
        .insert("GOBBY_ACP_CHILD".into(), "incorrect".into());
    options
        .required_env
        .insert("GOBBY_HOOKS_DISABLED".into(), "incorrect".into());
    let mut client = AcpClient::start(options, AcpCallbacks::default())
        .await
        .expect("start ACP");
    let result = prompt(&mut client).await;
    client.stop().await;
    result.expect("prompt");

    let capture = fixture.capture();
    for key in IDENTITY_KEYS.into_iter().chain(["GOBBY_AGENT_API_TOKEN"]) {
        assert!(
            capture["env"].get(key).is_none(),
            "forbidden env key admitted: {key}"
        );
    }
    fixture.assert_wire(capture);
}

#[tokio::test]
async fn acp_sandboxed_env_strips_token_after_provider_merge() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let mut options = fixture.options();
    options.sandbox = Some(SandboxOptions {
        policy: json!({"enabled": true}),
        run_id: Some("fixture".into()),
    });
    options.base_env.insert(
        "GOBBY_AGENT_API_TOKEN".into(),
        "synthetic-base-token".into(),
    );
    let cleaned = Arc::new(AtomicUsize::new(0));
    let guard_count = cleaned.clone();
    let callbacks = AcpCallbacks {
        sandbox_prepare: Some(Arc::new(move |request| {
            let guard_count = guard_count.clone();
            Box::pin(async move {
                assert_eq!(
                    (request.daemon_port, request.websocket_port),
                    (60887, 60888)
                );
                assert!(request.prompt_file.is_none());
                assert!(
                    !request
                        .env
                        .contains_key(std::ffi::OsStr::new("GOBBY_AGENT_API_TOKEN"))
                );
                Ok(SandboxLaunch {
                    argv: request.argv,
                    environment_overlay: [
                        (
                            "GOBBY_AGENT_API_TOKEN".into(),
                            "synthetic-distinct-sandbox-token".into(),
                        ),
                        ("SYNTHETIC_SANDBOX_MARK".into(), "present".into()),
                    ]
                    .into(),
                    cleanup: Box::new(move || {
                        guard_count.fetch_add(1, Ordering::SeqCst);
                    }),
                })
            })
        })),
        ..AcpCallbacks::default()
    };
    let mut client = AcpClient::start(options, callbacks)
        .await
        .expect("start sandboxed ACP");
    let events = prompt(&mut client).await;
    client.stop().await;
    client.stop().await;
    events.expect("prompt");
    let mut capture = fixture.capture();
    assert!(capture["env"].get("GOBBY_AGENT_API_TOKEN").is_none());
    assert_eq!(
        capture["env"]
            .as_object_mut()
            .unwrap()
            .remove("SYNTHETIC_SANDBOX_MARK"),
        Some(json!("@MASKED@"))
    );
    assert_eq!(cleaned.load(Ordering::SeqCst), 1);
    fixture.assert_wire(capture);
}

#[cfg(unix)]
#[tokio::test]
async fn post_spawn_callback_precedes_initialize_and_failure_reaps_child() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let pid_file = fixture.root.join("provider-pid");
    let initialized = fixture.root.join("received-initialize");
    let mut options = crate::protocol::scripted_options(
        &fixture,
        r#"
import os
from pathlib import Path
import sys
pid = Path(sys.argv[1])
tmp = pid.with_suffix(".tmp")
tmp.write_text(str(os.getpid()))
tmp.replace(pid)
if sys.stdin.readline():
    Path(sys.argv[2]).touch()
"#,
    );
    options.base_args.extend([
        pid_file.clone().into_os_string(),
        initialized.clone().into_os_string(),
    ]);
    let ran = Arc::new(AtomicBool::new(false));
    let callback_ran = ran.clone();
    let callback_pid = pid_file.clone();
    let callback_initialized = initialized.clone();
    let callbacks = AcpCallbacks {
        after_process_spawned: Some(Arc::new(move || {
            callback_ran.store(true, Ordering::SeqCst);
            let pid_file = callback_pid.clone();
            let initialized = callback_initialized.clone();
            Box::pin(async move {
                tokio::time::timeout(std::time::Duration::from_secs(20), async {
                    while !pid_file.is_file() {
                        // test-quality: allow SLEEP_IN_TEST -- bounded poll for a marker written by the real provider process
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("provider starts before the callback completes");
                assert!(!initialized.exists());
                Err(CallbackError("synthetic post-spawn failure".into()))
            })
        })),
        ..AcpCallbacks::default()
    };
    let err = AcpClient::start(options, callbacks)
        .await
        .err()
        .expect("the callback must stop startup");
    assert!(
        ran.load(Ordering::SeqCst),
        "post-spawn callback did not run"
    );
    assert!(err.to_string().contains("synthetic post-spawn failure"));
    let pid = fs::read_to_string(pid_file).unwrap().parse().unwrap();
    assert!(
        !crate::supervision::alive(pid),
        "failed startup reaps the provider"
    );
    assert!(
        !initialized.exists(),
        "initialize must follow a successful callback"
    );
}

#[tokio::test]
async fn acp_stop_resumes_after_the_first_caller_is_cancelled() {
    use std::future::{Future, poll_fn};
    use std::task::Poll;

    let fixture = Fixture::new("grok_handshake_prompt");
    let options = crate::protocol::scripted_options(
        &fixture,
        r#"
import json
import sys
import threading

for result in ({"protocolVersion": 1}, {"sessionId": "stop-retry"}):
    request = json.loads(sys.stdin.readline())
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
threading.Event().wait()
"#,
    );
    let mut client = AcpClient::start(options, AcpCallbacks::default())
        .await
        .unwrap();
    assert!(client.session_id().is_some());

    let pending = {
        let mut stop = std::pin::pin!(client.stop());
        poll_fn(|cx| Poll::Ready(stop.as_mut().poll(cx).is_pending())).await
    };
    assert!(
        pending,
        "the live provider must keep the first stop pending"
    );

    client.stop().await;
    assert!(
        client.session_id().is_none(),
        "retry left the session active"
    );
}

#[tokio::test]
async fn acp_checked_stop_resumes_after_cancellation_and_is_idempotent() {
    use std::future::{Future, poll_fn};
    use std::task::Poll;

    let fixture = Fixture::new("grok_handshake_prompt");
    let mut client = AcpClient::start(fixture.options(), AcpCallbacks::default())
        .await
        .expect("start the local ACP fixture");
    assert!(client.session_id().is_some());

    let pending = {
        let mut stop = std::pin::pin!(client.stop_checked());
        poll_fn(|cx| Poll::Ready(stop.as_mut().poll(cx).is_pending())).await
    };
    assert!(pending, "the first caller must drop an in-flight stop");

    tokio::time::timeout(std::time::Duration::from_secs(10), client.stop_checked())
        .await
        .expect("checked stop settles")
        .expect("provider tree was reaped");
    assert!(client.session_id().is_none());
    client.stop_checked().await.expect("already stopped");
}

#[cfg(unix)]
#[tokio::test]
async fn acp_checked_stop_keeps_the_session_when_the_watchdog_cannot_confirm() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let options = crate::protocol::scripted_options(
        &fixture,
        r#"
import json
import os
import select
import sys

with open("checked-stop-starts", "a") as starts:
    starts.write(f"{os.getpid()}\n")
for result in ({"protocolVersion": 1}, {"sessionId": str(os.getppid())}):
    request = json.loads(sys.stdin.readline())
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
select.select([sys.stdin], [], [], 20)
"#,
    );
    let mut client = AcpClient::start(options, AcpCallbacks::default())
        .await
        .expect("start the local ACP fixture");
    let session = client.session_id().expect("active fixture session").clone();
    let watchdog = session.0.parse::<i32>().expect("fixture watchdog PID");
    assert!(watchdog > 1);
    // SAFETY: the synthetic provider reported the PID of this test's dedicated watchdog.
    assert_eq!(unsafe { libc::kill(watchdog, libc::SIGKILL) }, 0);

    for _ in 0..2 {
        let result =
            tokio::time::timeout(std::time::Duration::from_secs(20), client.stop_checked())
                .await
                .expect("checked stop returns without proof");
        assert!(result.is_err(), "a killed watchdog provided no receipt");
        assert_eq!(client.session_id(), Some(&session));
    }
    let starts = fs::read_to_string(fixture.cwd.join("checked-stop-starts")).unwrap();
    assert_eq!(starts.lines().count(), 1, "retry launched another provider");
}

#[cfg(unix)]
#[tokio::test]
async fn acp_checked_start_retains_only_an_unconfirmed_handshake_client() {
    for lose_watchdog in [false, true] {
        let fixture = Fixture::new("grok_handshake_prompt");
        if lose_watchdog {
            fs::write(fixture.cwd.join("lose-watchdog"), "").unwrap();
        }
        let options = crate::protocol::scripted_options(
            &fixture,
            r#"
import json
import os
import select
import signal
import sys

with open("checked-start-launches", "a") as starts:
    starts.write(f"{os.getpid()}\n")
request = json.loads(sys.stdin.readline())
if os.path.exists("lose-watchdog"):
    watchdog = os.getppid()
    assert watchdog > 1
    os.kill(watchdog, signal.SIGKILL)
print(json.dumps({"jsonrpc": "2.0", "id": request["id"],
                  "error": {"code": -32603, "message": "fixture rejects initialize"}}), flush=True)
select.select([sys.stdin], [], [], 5)
"#,
        );
        let Err(failure) =
            AcpClient::start_with_checked_cleanup(options, AcpCallbacks::default()).await
        else {
            panic!("the provider refuses the handshake");
        };
        assert!(matches!(
            failure.error,
            ClientError::Protocol { code: -32603, .. }
        ));
        if lose_watchdog {
            let mut retained = failure
                .unconfirmed
                .expect("unconfirmed client must be retained");
            for _ in 0..2 {
                let stopped = tokio::time::timeout(
                    std::time::Duration::from_secs(6),
                    retained.stop_checked(),
                )
                .await
                .expect("checked stop returns without proof");
                assert!(stopped.is_err());
            }
        } else {
            assert!(failure.unconfirmed.is_none());
        }
        let starts = fs::read_to_string(fixture.cwd.join("checked-start-launches")).unwrap();
        assert_eq!(starts.lines().count(), 1);
    }
}

#[cfg(unix)]
fn initialize_notification_options(fixture: &Fixture) -> gobby_core::acp::AcpLaunchOptions {
    let mut options = crate::protocol::scripted_options(
        fixture,
        r#"
import json
import os
import signal
import sys
import time

request = json.loads(sys.stdin.readline())
if os.path.exists("lose-watchdog"):
    watchdog = os.getppid()
    assert watchdog > 1
    os.kill(watchdog, signal.SIGKILL)
count = 0
while count < 2 or not os.path.exists("finish-initialize"):
    print('{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"session_info_update"}}}', flush=True)
    count += 1
    if count == 1:
        open("initialize-notified", "w").close()
    time.sleep(0.1)
print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": {"protocolVersion": 1}}), flush=True)
for _ in sys.stdin:
    pass
"#,
    );
    options.request_timeout = std::time::Duration::from_millis(750);
    options.auto_session = false;
    options
}

#[cfg(unix)]
#[tokio::test]
async fn acp_checked_start_deadline_ends_initialize_notification_flood() {
    assert!(!checked_start_notification_flood(false).await);
}

#[cfg(unix)]
#[tokio::test]
async fn acp_checked_start_deadline_retains_peer_without_exit_confirmation() {
    assert!(checked_start_notification_flood(true).await);
}

#[cfg(unix)]
async fn checked_start_notification_flood(lose_watchdog: bool) -> bool {
    use std::time::Duration;

    let fixture = Fixture::new("grok_handshake_prompt");
    if lose_watchdog {
        fs::write(fixture.cwd.join("lose-watchdog"), "").unwrap();
    }
    let mut start = Box::pin(AcpClient::start_with_checked_cleanup(
        initialize_notification_options(&fixture),
        AcpCallbacks::default(),
    ));
    let notified = fixture.cwd.join("initialize-notified");
    let wait_for_notification = async {
        while !notified.is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        _ = &mut start => panic!("checked start returned before the first initialize notification"),
        result = tokio::time::timeout(Duration::from_secs(12), wait_for_notification) => {
            result.expect("fixture must send its first initialize notification");
        }
    }
    let result = tokio::time::timeout(Duration::from_secs(16), &mut start).await;
    fs::write(fixture.cwd.join("finish-initialize"), "").unwrap();
    if result.is_err()
        && let Ok(Ok(mut client)) = tokio::time::timeout(Duration::from_secs(3), start).await
    {
        let _ = client.stop_checked().await;
    }
    let Err(failure) = result.expect("initialize notifications must not extend the deadline")
    else {
        panic!("the continuously notifying peer never answered initialize");
    };
    assert!(notified.is_file());
    assert!(matches!(failure.error, ClientError::Timeout(_)));
    failure.unconfirmed.is_some()
}

#[cfg(unix)]
#[tokio::test]
async fn acp_checked_start_accepts_initialize_reply_after_notifications() {
    let fixture = Fixture::new("grok_handshake_prompt");
    fs::write(fixture.cwd.join("finish-initialize"), "").unwrap();
    let mut client = AcpClient::start_with_checked_cleanup(
        initialize_notification_options(&fixture),
        AcpCallbacks::default(),
    )
    .await
    .map_err(|failure| failure.error)
    .unwrap();
    assert!(client.stop_checked().await.is_ok());
}

#[tokio::test]
async fn acp_sandbox_overlay_cannot_replace_forced_child_markers() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let mut options = crate::protocol::scripted_options(
        &fixture,
        r#"
import json
import os
import sys
request = json.loads(sys.stdin.readline())
assert os.environ.get("GOBBY_HOOKS_DISABLED") == "1"
assert os.environ.get("GOBBY_ACP_CHILD") == "1"
print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": {"protocolVersion": 1}}))
sys.stdin.read()
"#,
    );
    options.auto_session = false;
    options.sandbox = Some(SandboxOptions {
        policy: json!({"enabled": true}),
        run_id: None,
    });
    let callbacks = AcpCallbacks {
        sandbox_prepare: Some(Arc::new(|request| {
            Box::pin(async move {
                Ok(SandboxLaunch {
                    argv: request.argv,
                    environment_overlay: [
                        ("GOBBY_HOOKS_DISABLED".into(), "0".into()),
                        ("GOBBY_ACP_CHILD".into(), "0".into()),
                    ]
                    .into(),
                    cleanup: Box::new(|| {}),
                })
            })
        })),
        ..AcpCallbacks::default()
    };
    let started = AcpClient::start(options, callbacks).await;
    assert!(
        started.is_ok(),
        "sandbox provider must initialize with both forced child markers: {:?}",
        started.as_ref().err()
    );
    started.unwrap().stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn filesystem_keeps_a_verified_link_inside_its_admitted_root() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let note = fixture.cwd.join("notes.txt");
    let alias = fixture.cwd.join("notes-link.txt");
    fs::write(&note, "ordinary scratch text").unwrap();
    symlink("notes.txt", &alias).unwrap();
    with_requests(
        &fixture,
        &[
            (
                709,
                "fs/read_text_file",
                json!({"sessionId":"session-1","path":alias}),
            ),
            (
                710,
                "fs/write_text_file",
                json!({"sessionId":"session-1","path":alias,"content":"updated scratch text"}),
            ),
        ],
    );

    let (capture, _) = run_requests(
        &fixture,
        AcpCallbacks {
            pre_tool: Some(allow()),
            ..AcpCallbacks::default()
        },
    )
    .await;
    assert_eq!(
        response(&capture, 709)["result"]["content"],
        "ordinary scratch text"
    );
    assert_eq!(response(&capture, 710).get("result"), Some(&Value::Null));
    assert_eq!(fs::read_to_string(note).unwrap(), "updated scratch text");
    assert_eq!(
        fs::read_link(alias).unwrap(),
        std::path::Path::new("notes.txt")
    );
}

#[tokio::test]
async fn filesystem_root_missing_at_start_requires_new_admission() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let root = fixture.root.join("late-root");
    let note = root.join("notes.txt");
    with_requests(
        &fixture,
        &[(
            708,
            "fs/read_text_file",
            json!({"sessionId":"session-1","path":note}),
        )],
    );
    let mut options = fixture.options();
    options.roots = vec![root.clone()];
    let mut client = AcpClient::start(options, AcpCallbacks::default())
        .await
        .unwrap();
    fs::create_dir(&root).unwrap();
    fs::write(&note, "ordinary scratch text").unwrap();
    let events = prompt(&mut client).await;
    client.stop().await;
    events.unwrap();
    assert_eq!(response(&fixture.capture(), 708)["error"]["code"], -32602);

    let mut new_options = fixture.options();
    new_options.roots = vec![root];
    let mut readmitted = AcpClient::start(new_options, AcpCallbacks::default())
        .await
        .unwrap();
    let events = prompt(&mut readmitted).await;
    readmitted.stop().await;
    events.unwrap();
    assert_eq!(
        response(&fixture.capture(), 708)["result"]["content"],
        "ordinary scratch text"
    );
}

#[tokio::test]
async fn terminal_tool_event_masks_only_env_value_bytes() {
    for (private, public) in [
        (
            json!([{"name":"SYNTHETIC_KEY","value":"synthetic-event-value"}]),
            json!([{"name":"SYNTHETIC_KEY","value":"[REDACTED]"}]),
        ),
        (
            json!({"SYNTHETIC_KEY":"synthetic-event-value"}),
            json!({"SYNTHETIC_KEY":"[REDACTED]"}),
        ),
    ] {
        let (actual, expected) = terminal_tool_event_bytes(private, public).await;
        assert_eq!(
            actual, expected,
            "only terminal env entry value changes in the event bytes"
        );
    }
}

async fn terminal_tool_event_bytes(private: Value, public: Value) -> (Vec<u8>, Vec<u8>) {
    let fixture = Fixture::new("grok_terminal_pre_tool_block");
    let mut script =
        document(repo().join("tests/contracts/agent_wire/grok_terminal_pre_tool_block.json"));
    let lines = script["lines"].as_array_mut().expect("script lines");
    let create = lines
        .iter_mut()
        .find(|line| line["json"]["method"] == "terminal/create")
        .expect("terminal callback");
    create["json"]["params"]["env"] = private.clone();
    let request_params = create["json"]["params"].clone();
    let request_id = create["json"]["id"].clone();
    fixture.write_script(&script);
    let observed = Arc::new(AtomicBool::new(false));
    let callback_observed = observed.clone();
    let callbacks = AcpCallbacks {
        pre_tool: Some(Arc::new(move |request| {
            assert_eq!(request.tool_input["env"], private);
            callback_observed.store(true, Ordering::SeqCst);
            Box::pin(async {
                Ok(Some(PreToolDecision::Allow {
                    private_payload: None,
                }))
            })
        })),
        ..AcpCallbacks::default()
    };
    assert_eq!(request_params["command"], "@PYTHON@");
    // Python's key order (`acp_client_requests.py:492-498`), not the request's.
    let expected_input = json!({
        "command": python(),
        "args": request_params["args"].clone(),
        "cwd": request_params.get("cwd").cloned().unwrap_or(Value::Null),
        "env": public,
        "outputByteLimit": request_params
            .get("outputByteLimit")
            .cloned()
            .unwrap_or(Value::Null),
    });
    let mut client = AcpClient::start(fixture.options(), callbacks)
        .await
        .expect("start ACP");
    let events = prompt(&mut client).await;
    client.stop().await;
    let events = events.expect("prompt");
    let call = events
        .iter()
        .find_map(|event| match event {
            AcpEvent::ToolCall(call) => Some(call),
            _ => None,
        })
        .expect("terminal tool call event");
    assert!(observed.load(Ordering::SeqCst));
    let expected = json!({
        "call_id": request_id.to_string(),
        "tool_name": "run_terminal_command",
        "tool_input": expected_input,
        "mcp_server": "grok",
        "pre_tool_checked": true,
    });
    (
        serde_json::to_vec(call).unwrap(),
        serde_json::to_vec(&expected).unwrap(),
    )
}

#[tokio::test]
async fn acp_mutating_methods_require_explicit_allow_during_handshake_and_prompt() {
    let fixture = Fixture::new("grok_handshake_pre_tool_bypass");
    let mut client = AcpClient::start(fixture.options(), AcpCallbacks::default())
        .await
        .expect("denied callback must leave handshake able to finish");
    let events = prompt(&mut client).await;
    client.stop().await;
    events.expect("denied callback must leave prompt able to finish");
    for path in ["handshake.txt", "prompt.txt"] {
        assert!(!fixture.cwd.join(path).exists(), "denied write took effect");
    }
    let capture = fixture.capture();
    for id in [101, 102] {
        let reply = capture["lines"]
            .as_array()
            .unwrap()
            .iter()
            .find(|line| line["dir"] == "stdin" && line["json"]["id"] == id)
            .expect("reply");
        assert_eq!(reply["json"]["error"]["code"], -32000);
        assert_eq!(
            reply["json"]["error"]["message"],
            "Blocked by Gobby before_tool policy"
        );
    }
}

#[tokio::test]
async fn callback_exception_denies_with_python_reason() {
    let fixture = Fixture::new("grok_handshake_pre_tool_bypass");
    let callbacks = AcpCallbacks {
        pre_tool: Some(Arc::new(|_| {
            Box::pin(async { Err(CallbackError("synthetic failure".into())) })
        })),
        ..AcpCallbacks::default()
    };
    let mut client = AcpClient::start(fixture.options(), callbacks)
        .await
        .expect("start ACP");
    let events = prompt(&mut client).await;
    client.stop().await;
    events.expect("prompt");
    assert!(!fixture.cwd.join("handshake.txt").exists());
    assert!(!fixture.cwd.join("prompt.txt").exists());
    let capture = fixture.capture();
    let refusals: Vec<_> = capture["lines"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|line| {
            (line["dir"] == "stdin")
                .then_some(line["json"]["error"]["message"].as_str())
                .flatten()
        })
        .collect();
    assert_eq!(refusals, ["Gobby pre-tool callback failed"; 2]);
}

#[tokio::test]
async fn filesystem_slices_python_universal_lines_and_validates_integers() {
    let fixture = Fixture::new("grok_fs_read_write");
    fs::write(
        fixture.cwd.join("notes.txt"),
        "alpha\r\nbeta\u{c}gamma\u{2028}delta",
    )
    .unwrap();
    let mut expected = fixture.expected.clone();
    let dialogue = expected["lines"].as_array_mut().unwrap();
    let read = dialogue
        .iter_mut()
        .find(|line| line["json"]["method"] == "fs/read_text_file")
        .unwrap();
    read["json"]["params"]["line"] = json!(2.0);
    read["json"]["params"]["limit"] = json!(2);
    let id = read["json"]["id"].clone();
    let reply = dialogue
        .iter_mut()
        .find(|line| line["dir"] == "stdin" && line["json"]["id"] == id)
        .unwrap();
    reply["json"]["result"]["content"] = json!("beta\u{c}gamma\u{2028}");
    let reply = reply.clone();
    fixture.write_script(&expected);
    let mut client = AcpClient::start(
        fixture.options(),
        AcpCallbacks {
            pre_tool: Some(allow()),
            ..AcpCallbacks::default()
        },
    )
    .await
    .expect("start ACP");
    let result = prompt(&mut client).await;
    client.stop().await;
    result.expect("prompt");
    let capture = fixture.capture();
    assert!(
        capture["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| line == &reply)
    );
}

async fn run_requests(fixture: &Fixture, callbacks: AcpCallbacks) -> (Value, Vec<AcpEvent>) {
    let mut client = AcpClient::start(fixture.options(), callbacks)
        .await
        .expect("start ACP");
    let events = prompt(&mut client).await;
    client.stop().await;
    (fixture.capture(), events.expect("finish ACP prompt"))
}

#[tokio::test]
async fn filesystem_rejects_boolean_and_out_of_range_line_and_limit() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let path = fixture.cwd.join("lines.txt");
    fs::write(&path, "first\nsecond\n").unwrap();
    with_requests(
        &fixture,
        &[
            (
                701,
                "fs/read_text_file",
                json!({"sessionId":"session-1","path":path,"line":true}),
            ),
            (
                702,
                "fs/read_text_file",
                json!({"sessionId":"session-1","path":path,"line":0}),
            ),
            (
                703,
                "fs/read_text_file",
                json!({"sessionId":"session-1","path":path,"limit":false}),
            ),
            (
                704,
                "fs/read_text_file",
                json!({"sessionId":"session-1","path":path,"limit":-1}),
            ),
            (
                705,
                "fs/read_text_file",
                json!({"sessionId":"session-1","path":path,"line":1.25}),
            ),
        ],
    );
    let (capture, _) = run_requests(&fixture, AcpCallbacks::default()).await;
    for id in 701..=705 {
        assert_eq!(response(&capture, id)["error"]["code"], -32602);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn filesystem_accepts_only_local_root_uri_forms() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let local = fixture.root.join("local root");
    let remote = fixture.root.join("remote root");
    for root in [&local, &remote] {
        fs::create_dir(root).unwrap();
        fs::write(root.join("notes.txt"), "root fixture").unwrap();
    }
    with_requests(
        &fixture,
        &[
            (
                706,
                "fs/read_text_file",
                json!({"sessionId":"session-1","path":local.join("notes.txt")}),
            ),
            (
                707,
                "fs/read_text_file",
                json!({"sessionId":"session-1","path":remote.join("notes.txt")}),
            ),
        ],
    );
    for authority in ["localhost", ""] {
        let mut options = fixture.options();
        options.roots = vec![
            format!(
                "file://{authority}{}",
                local.display().to_string().replace(' ', "%20")
            )
            .into(),
            format!(
                "file://other-host{}",
                remote.display().to_string().replace(' ', "%20")
            )
            .into(),
        ];
        let mut client = AcpClient::start(options, AcpCallbacks::default())
            .await
            .unwrap();
        let events = prompt(&mut client).await;
        client.stop().await;
        events.unwrap();
        let capture = fixture.capture();
        assert_eq!(response(&capture, 706)["result"]["content"], "root fixture");
        assert_eq!(response(&capture, 707)["error"]["code"], -32602);
    }
}

#[tokio::test]
async fn filesystem_falls_back_to_session_cwd_without_usable_roots() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let target = fixture.cwd.join("cwd-file");
    fs::write(&target, "cwd contents").unwrap();
    with_requests(
        &fixture,
        &[(
            708,
            "fs/read_text_file",
            json!({"sessionId":"session-1","path":target}),
        )],
    );
    let mut options = fixture.options();
    options.roots = vec!["https://example.invalid/ignored".into()];
    let mut client = AcpClient::start(options, AcpCallbacks::default())
        .await
        .unwrap();
    let events = prompt(&mut client).await;
    client.stop().await;
    events.unwrap();
    assert_eq!(
        response(&fixture.capture(), 708)["result"]["content"],
        "cwd contents"
    );
}

#[tokio::test]
async fn terminal_rejects_invalid_request_fields_with_invalid_params() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let cmd = python();
    with_requests(
        &fixture,
        &[
            (711, "terminal/create", json!({"command":""})),
            (
                712,
                "terminal/create",
                json!({"command":cmd,"args":[false]}),
            ),
            (713, "terminal/create", json!({"command":cmd,"env":42})),
            (
                714,
                "terminal/create",
                json!({"command":cmd,"outputByteLimit":false}),
            ),
            (715, "terminal/output", json!({"terminalId":""})),
            (716, "terminal/output", json!({"terminalId":"unknown"})),
        ],
    );
    let (capture, _) = run_requests(
        &fixture,
        AcpCallbacks {
            pre_tool: Some(allow()),
            ..AcpCallbacks::default()
        },
    )
    .await;
    for id in 711..=716 {
        assert_eq!(response(&capture, id)["error"]["code"], -32602);
    }
}

#[tokio::test]
async fn terminal_uses_mapping_or_list_env_and_omits_invalid_utf8() {
    let fixture = Fixture::new("grok_terminal_lifecycle");
    for env in [
        json!({"FIXTURE_VALUE":"present","FIXTURE_EMPTY":""}),
        json!([{"name":"FIXTURE_VALUE","value":"present"},{"name":"FIXTURE_EMPTY"}]),
    ] {
        let mut script = fixture.expected.clone();
        let dialogue = script["lines"].as_array_mut().unwrap();
        let create = dialogue
            .iter_mut()
            .find(|frame| frame["json"]["method"] == "terminal/create")
            .unwrap();
        create["json"]["params"]["env"] = env;
        create["json"]["params"]["args"] = json!([
            "-c",
            "import os, sys; assert sys.stdin.read() == ''; assert os.environ['FIXTURE_EMPTY'] == ''; sys.stdout.buffer.write(os.environ['FIXTURE_VALUE'].encode() + bytes([255]) + b'\\n'); sys.stdout.flush(); sys.stderr.write('stderr\\n')",
        ]);
        fixture.write_script(&script);
        let (capture, _) = run_requests(
            &fixture,
            AcpCallbacks {
                pre_tool: Some(allow()),
                ..AcpCallbacks::default()
            },
        )
        .await;
        assert_eq!(
            response(&capture, 103)["result"]["output"],
            "present\nstderr\n"
        );
        assert_eq!(
            response(&capture, 103)["result"]["exitStatus"],
            json!({"exitCode":0,"signal":null})
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn terminal_uses_final_child_path_and_clamps_negative_output_limit() {
    let fixture = Fixture::new("grok_terminal_lifecycle");
    let bin = fixture.root.join("terminal-bin");
    fs::create_dir(&bin).unwrap();
    symlink(python(), bin.join("fixture-python")).unwrap();
    let mut script = fixture.expected.clone();
    let create = script["lines"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|frame| frame["json"]["method"] == "terminal/create")
        .unwrap();
    create["json"]["params"]["command"] = json!("fixture-python");
    create["json"]["params"]["env"] = json!({"PATH":bin});
    create["json"]["params"]["outputByteLimit"] = json!(-1);
    fixture.write_script(&script);
    let (capture, _) = run_requests(
        &fixture,
        AcpCallbacks {
            pre_tool: Some(allow()),
            ..AcpCallbacks::default()
        },
    )
    .await;
    assert!(response(&capture, 101)["result"]["terminalId"].is_string());
    assert_eq!(response(&capture, 102)["result"]["exitCode"], 0);
    assert_eq!(response(&capture, 103)["result"]["output"], "");
    assert_eq!(response(&capture, 103)["result"]["truncated"], true);
}

#[tokio::test]
async fn terminal_wait_timeout_preserves_wire_status_and_error_code() {
    let fixture = Fixture::new("grok_terminal_lifecycle");
    let mut script = fixture.expected.clone();
    let create = script["lines"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|frame| frame["json"]["method"] == "terminal/create")
        .unwrap();
    // test-quality: allow SLEEP_IN_TEST -- the isolated child must remain alive past the terminal wait timeout
    create["json"]["params"]["args"] = json!(["-c", "import time; time.sleep(20)"]);
    fixture.write_script(&script);
    let mut options = fixture.options();
    options.request_timeout = std::time::Duration::from_secs(2);
    let mut client = AcpClient::start(
        options,
        AcpCallbacks {
            pre_tool: Some(allow()),
            ..AcpCallbacks::default()
        },
    )
    .await
    .expect("start ACP");
    let events = prompt(&mut client).await;
    client.stop().await;
    events.expect("finish ACP prompt");
    let capture = fixture.capture();
    let timeout = &response(&capture, 102)["error"];
    assert_eq!(timeout["code"], -32000);
    let message = timeout["message"].as_str().unwrap();
    assert!(message.contains("terminal/wait_for_exit"));
    assert!(message.contains("2.0s"));
    assert_eq!(response(&capture, 103)["result"]["exitStatus"], Value::Null);
}

#[cfg(unix)]
#[tokio::test]
async fn filesystem_new_file_is_private_and_atomic_replace_preserves_mode() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let existing = fixture.cwd.join("existing.txt");
    let new = fixture.cwd.join("new.txt");
    fs::write(&existing, "before").unwrap();
    fs::set_permissions(&existing, fs::Permissions::from_mode(0o640)).unwrap();
    let old_inode = fs::metadata(&existing).unwrap().ino();
    with_requests(
        &fixture,
        &[
            (
                601,
                "fs/write_text_file",
                json!({
                    "sessionId": "session-1", "path": existing, "content": "é"
                }),
            ),
            (
                602,
                "fs/write_text_file",
                json!({
                    "sessionId": "session-1", "path": new, "content": "new"
                }),
            ),
        ],
    );
    let (capture, events) = run_requests(
        &fixture,
        AcpCallbacks {
            pre_tool: Some(allow()),
            ..AcpCallbacks::default()
        },
    )
    .await;
    for id in [601, 602] {
        assert_eq!(response(&capture, id).get("result"), Some(&Value::Null));
    }
    let metadata = fs::metadata(&existing).unwrap();
    assert_eq!(metadata.permissions().mode() & 0o777, 0o640);
    assert_ne!(metadata.ino(), old_inode);
    assert_eq!(fs::read_to_string(existing).unwrap(), "é");
    assert_eq!(
        fs::metadata(new).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AcpEvent::ToolResult(result) if result["result"]["bytes"] == 2
    )));
}

#[cfg(unix)]
#[tokio::test]
async fn filesystem_refuses_paths_resolved_outside_the_authorized_root() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let outside = fixture.root.join("isolated-sibling.txt");
    fs::write(&outside, "fixture sibling content").unwrap();
    let alias = fixture.cwd.join("local-alias.txt");
    symlink(&outside, &alias).unwrap();
    with_requests(
        &fixture,
        &[(
            603,
            "fs/read_text_file",
            json!({"sessionId":"session-1", "path":alias}),
        )],
    );
    let (capture, _) = run_requests(&fixture, AcpCallbacks::default()).await;
    assert_eq!(response(&capture, 603)["error"]["code"], -32602);
}

#[tokio::test]
async fn permission_prefers_allow_once_and_cancels_without_authorization_or_option() {
    let fixture = Fixture::new("grok_handshake_prompt");
    let request = |options| json!({"sessionId":"sess-grok","toolCall":{"toolCallId":"sample-tool"},"options":options});
    with_requests(
        &fixture,
        &[
            (
                301,
                "session/request_permission",
                request(json!([
                    {"kind":"allow_always","optionId":"always"},
                    {"kind":"allow_once","optionId":"once"},
                    {"kind":"allow_once","optionId":"second"}
                ])),
            ),
            (
                302,
                "session/request_permission",
                request(json!([{"kind":"allow_always","optionId":"always"}])),
            ),
            (
                303,
                "session/request_permission",
                request(json!([{"kind":"reject_once","optionId":"reject"}])),
            ),
        ],
    );
    for (pre_tool, allowed) in [(Some(allow()), true), (Some(deny()), false), (None, false)] {
        let (capture, _) = run_requests(
            &fixture,
            AcpCallbacks {
                pre_tool,
                ..AcpCallbacks::default()
            },
        )
        .await;
        let cancelled = json!({"outcome":"cancelled"});
        let first = if allowed {
            json!({"outcome":"selected","optionId":"once"})
        } else {
            cancelled.clone()
        };
        assert_eq!(response(&capture, 301)["result"]["outcome"], first);
        assert_eq!(response(&capture, 302)["result"]["outcome"], cancelled);
        assert_eq!(response(&capture, 303)["result"]["outcome"], cancelled);
    }
}

async fn scoped_permission_dialogue(params: Vec<Value>, callback: PreToolCallback) -> Vec<Value> {
    scoped_permission_dialogue_for("grok", params, callback).await
}

pub(super) async fn scoped_permission_dialogue_for(
    cli_name: &str,
    params: Vec<Value>,
    callback: PreToolCallback,
) -> Vec<Value> {
    let fixture = Fixture::new("grok_handshake_prompt");
    let requests: Vec<_> = (401..)
        .zip(params)
        .map(|(id, params)| (id, "session/request_permission", params))
        .collect();
    with_requests(&fixture, &requests);
    let mut options = fixture.options();
    options.cli_name = cli_name.into();
    let mut client = AcpClient::start(options, AcpCallbacks::default())
        .await
        .expect("start local ACP fixture");
    let mut turn = client
        .send_with_scoped_permissions(PromptInput::Text(PROMPT.into()), callback)
        .await
        .expect("start scoped prompt");
    while let Some(event) = turn.next().await {
        event.expect("read scoped prompt event");
    }
    drop(turn);
    client.stop().await;
    let capture = fixture.capture();
    requests
        .into_iter()
        .map(|(id, _, _)| response(&capture, id)["result"]["outcome"].clone())
        .collect()
}

fn scoped_permission_request() -> Value {
    json!({
        "sessionId": "session-1",
        "toolCall": {
            "toolCallId": "write-1",
            "name": "write_file",
            "title": "Write fixture",
            "rawInput": {"path": "fixture.txt"},
        },
        "options": [
            {"kind":"allow_always","optionId":"always"},
            {"kind":"allow_once","optionId":"once"},
        ],
    })
}

#[tokio::test]
async fn scoped_permission_passes_original_call_and_both_session_ids() {
    let params = scoped_permission_request();
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let callback: PreToolCallback = {
        let calls = Arc::clone(&calls);
        Arc::new(move |request| {
            calls.lock().unwrap().push(request);
            Box::pin(async {
                Ok(Some(PreToolDecision::Allow {
                    private_payload: None,
                }))
            })
        })
    };
    let outcomes = scoped_permission_dialogue(vec![params.clone()], callback).await;
    assert_eq!(outcomes, [json!({"outcome":"selected","optionId":"once"})]);
    let calls = calls.lock().unwrap();
    let [request] = calls.as_slice() else {
        panic!("expected one pre-tool callback, got {}", calls.len());
    };
    let permission = request
        .permission
        .as_ref()
        .expect("original permission envelope");
    assert_eq!(permission.tool_call, params["toolCall"]);
    assert_eq!(permission.provider_session_id, "session-1");
    assert_eq!(permission.prompt_session_id, "session-1");
    assert_eq!(request.tool_name, "write_file");
    assert_eq!(request.tool_use_id.as_deref(), Some("write-1"));
    assert_eq!(request.tool_input, json!({"path":"fixture.txt"}));
}

#[tokio::test]
async fn scoped_permission_cancels_invalid_requests_before_calling_the_gate() {
    let params = scoped_permission_request();
    let mut missing_session = params.clone();
    missing_session.as_object_mut().unwrap().remove("sessionId");
    let mut stale_session = params.clone();
    stale_session["sessionId"] = json!("other-prompt");
    let mut missing_call = params.clone();
    missing_call.as_object_mut().unwrap().remove("toolCall");
    let mut missing_call_id = params.clone();
    missing_call_id["toolCall"]
        .as_object_mut()
        .unwrap()
        .remove("toolCallId");
    let mut blank_call_id = params.clone();
    blank_call_id["toolCall"]["toolCallId"] = json!(" ");
    let mut guessed_name = params.clone();
    guessed_name["toolCall"]
        .as_object_mut()
        .unwrap()
        .remove("name");
    let mut invalid_input = params.clone();
    invalid_input["toolCall"]["rawInput"] = json!("not structured");
    let mut missing_input = params.clone();
    missing_input["toolCall"]
        .as_object_mut()
        .unwrap()
        .remove("rawInput");
    let mut always_only = params.clone();
    always_only["options"] = json!([{"kind":"allow_always","optionId":"always"}]);
    let mut blank_option = params;
    blank_option["options"] = json!([{"kind":"allow_once","optionId":" "}]);
    let requests = vec![
        missing_session,
        stale_session,
        missing_call,
        missing_call_id,
        blank_call_id,
        guessed_name,
        invalid_input,
        missing_input,
        always_only,
        blank_option,
    ];
    let request_count = requests.len();
    let calls = Arc::new(AtomicUsize::new(0));
    let callback: PreToolCallback = {
        let calls = Arc::clone(&calls);
        Arc::new(move |_| {
            calls.fetch_add(1, Ordering::Relaxed);
            Box::pin(async {
                Ok(Some(PreToolDecision::Allow {
                    private_payload: None,
                }))
            })
        })
    };
    let outcomes = scoped_permission_dialogue(requests, callback).await;
    assert_eq!(
        outcomes,
        vec![json!({"outcome":"cancelled"}); request_count]
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn scoped_permission_routes_recorded_nameless_execute_as_shell() {
    let params = recorded_execute_permission();
    let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let callback: PreToolCallback = {
        let calls = Arc::clone(&calls);
        Arc::new(move |request| {
            calls.lock().unwrap().push(request);
            Box::pin(async {
                Ok(Some(PreToolDecision::Allow {
                    private_payload: None,
                }))
            })
        })
    };
    let outcomes = scoped_permission_dialogue(vec![params.clone()], callback).await;
    assert_eq!(outcomes, [json!({"outcome":"selected","optionId":"allow"})]);
    let calls = calls.lock().unwrap();
    let [request] = calls.as_slice() else {
        panic!("expected one shell gate call, got {}", calls.len());
    };
    assert_eq!(request.tool_name, "Bash");
    assert_eq!(request.tool_use_id.as_deref(), Some("call-1"));
    assert_eq!(request.tool_input, params["toolCall"]["rawInput"]);
    assert_eq!(
        request
            .permission
            .as_ref()
            .expect("original envelope")
            .tool_call,
        params["toolCall"]
    );
}

fn recorded_execute_permission() -> Value {
    let dialogue = document(repo().join("tests/contracts/agent_wire/grok_request_permission.json"));
    dialogue["lines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|line| line["json"]["method"] == "session/request_permission")
        .expect("recorded Grok permission frame")["json"]["params"]
        .clone()
}

#[tokio::test]
async fn scoped_permission_cancels_recorded_nameless_execute_when_gate_refuses() {
    let outcomes = scoped_permission_dialogue(vec![recorded_execute_permission()], deny()).await;
    assert_eq!(outcomes, [json!({"outcome":"cancelled"})]);
}

#[tokio::test]
async fn scoped_permission_cancels_invalid_and_contradictory_execute_frames() {
    let params = recorded_execute_permission();
    let mut missing_kind = params.clone();
    missing_kind["toolCall"]
        .as_object_mut()
        .unwrap()
        .remove("kind");
    let mut unknown_kind = params.clone();
    unknown_kind["toolCall"]["kind"] = json!("other");
    let mut title_only = unknown_kind.clone();
    title_only["toolCall"]["title"] = json!("Bash");
    let mut edit_kind = params.clone();
    edit_kind["toolCall"]["kind"] = json!("edit");
    let mut missing_input = params.clone();
    missing_input["toolCall"]
        .as_object_mut()
        .unwrap()
        .remove("rawInput");
    let mut non_object_input = params.clone();
    non_object_input["toolCall"]["rawInput"] = json!("pytest");
    let mut missing_command = params.clone();
    missing_command["toolCall"]["rawInput"] = json!({});
    let mut blank_command = params.clone();
    blank_command["toolCall"]["rawInput"]["command"] = json!(" ");
    let mut non_string_command = params.clone();
    non_string_command["toolCall"]["rawInput"]["command"] = json!(["pytest"]);
    let mut blank_name = params.clone();
    blank_name["toolCall"]["name"] = json!(" ");
    let mut non_string_name = params.clone();
    non_string_name["toolCall"]["name"] = json!(false);
    let mut non_shell_execute = params.clone();
    non_shell_execute["toolCall"]["name"] = json!("write_file");
    let mut command_as_read = params;
    command_as_read["toolCall"]["kind"] = json!("read");
    command_as_read["toolCall"]["name"] = json!("Read");
    let requests = vec![
        missing_kind,
        unknown_kind,
        title_only,
        edit_kind,
        missing_input,
        non_object_input,
        missing_command,
        blank_command,
        non_string_command,
        blank_name,
        non_string_name,
        non_shell_execute,
        command_as_read,
    ];
    let request_count = requests.len();
    let calls = Arc::new(AtomicUsize::new(0));
    let callback: PreToolCallback = {
        let calls = Arc::clone(&calls);
        Arc::new(move |_| {
            calls.fetch_add(1, Ordering::Relaxed);
            Box::pin(async {
                Ok(Some(PreToolDecision::Allow {
                    private_payload: None,
                }))
            })
        })
    };
    let outcomes = scoped_permission_dialogue(requests, callback).await;
    assert_eq!(
        outcomes,
        vec![json!({"outcome":"cancelled"}); request_count]
    );
    assert_eq!(calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn scoped_permission_cancels_read_only_names_with_mutating_kinds() {
    let requests = ["edit", "delete", "move"]
        .into_iter()
        .map(|kind| {
            let mut params = scoped_permission_request();
            params["toolCall"]["name"] = json!("read_file");
            params["toolCall"]["kind"] = json!(kind);
            params
        })
        .collect();
    let calls = Arc::new(AtomicUsize::new(0));
    let callback: PreToolCallback = {
        let calls = Arc::clone(&calls);
        let allow = allow();
        Arc::new(move |request| {
            calls.fetch_add(1, Ordering::Relaxed);
            allow(request)
        })
    };
    let outcomes = scoped_permission_dialogue(requests, callback).await;
    assert_eq!(outcomes, vec![json!({"outcome":"cancelled"}); 3]);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn scoped_permission_accepts_named_shell_execute() {
    let mut params = recorded_execute_permission();
    params["toolCall"]["name"] = json!("run_shell_command");
    assert_eq!(
        scoped_permission_dialogue(vec![params], allow()).await,
        [json!({"outcome":"selected","optionId":"allow"})]
    );
}

#[tokio::test]
async fn scoped_permission_cancels_on_callback_error_or_no_decision() {
    let error: PreToolCallback =
        Arc::new(|_| Box::pin(async { Err(CallbackError("fixture callback failed".into())) }));
    let no_decision: PreToolCallback = Arc::new(|_| Box::pin(async { Ok(None) }));
    for callback in [error, no_decision] {
        assert_eq!(
            scoped_permission_dialogue(vec![scoped_permission_request()], callback).await,
            [json!({"outcome":"cancelled"})]
        );
    }
}

fn permission_interrupt_dialogue(fixture: &Fixture, finish_before_reply: bool, cancel: bool) {
    let mut script = fixture.expected.clone();
    let lines = script["lines"].as_array_mut().unwrap();
    let prompt = lines
        .iter()
        .position(|line| line["json"]["method"] == "session/prompt")
        .unwrap();
    lines.insert(prompt + 1, json!({
        "dir":"stdout",
        "json":{"jsonrpc":"2.0","id":401,"method":"session/request_permission","params":scoped_permission_request()}
    }));
    let outcome = json!({"dir":"stdin","json":{"jsonrpc":"2.0","id":401,"result":null}});
    if finish_before_reply {
        lines.push(outcome);
    } else {
        lines.insert(prompt + 2, outcome);
    }
    if cancel {
        lines.insert(prompt + 2, json!({
            "dir":"stdin",
            "json":{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"session-1"}}
        }));
    }
    fixture.write_script(&script);
}

#[tokio::test]
async fn scoped_permission_cancels_on_callback_timeout_or_provider_finish() {
    use std::time::Duration;

    for finish_before_reply in [false, true] {
        let fixture = Fixture::new("grok_handshake_prompt");
        permission_interrupt_dialogue(&fixture, finish_before_reply, false);
        let mut options = fixture.options();
        options.prompt_timeout = Some(Duration::from_secs(if finish_before_reply {
            20
        } else {
            1
        }));
        let mut client = AcpClient::start(options, AcpCallbacks::default())
            .await
            .unwrap();
        let callback: PreToolCallback = Arc::new(|_| Box::pin(std::future::pending()));
        let mut turn = client
            .send_with_scoped_permissions(PromptInput::Text(PROMPT.into()), callback)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(event) = turn.next().await {
                event.unwrap();
            }
        })
        .await
        .expect("settle permission and consume prompt result");
        drop(turn);
        client.stop().await;
        assert_eq!(
            response(&fixture.capture(), 401)["result"]["outcome"],
            json!({"outcome":"cancelled"})
        );
    }
}

#[tokio::test]
async fn scoped_permission_cancels_instead_of_accepting_a_late_decision() {
    use tokio::sync::Notify;

    let fixture = Fixture::new("grok_handshake_prompt");
    permission_interrupt_dialogue(&fixture, false, true);
    let mut client = AcpClient::start(fixture.options(), AcpCallbacks::default())
        .await
        .unwrap();
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let callback: PreToolCallback = {
        let started = Arc::clone(&started);
        let release = Arc::clone(&release);
        Arc::new(move |_| {
            let release = Arc::clone(&release);
            started.notify_one();
            Box::pin(async move {
                release.notified().await;
                Ok(Some(PreToolDecision::Allow {
                    private_payload: None,
                }))
            })
        })
    };
    let mut turn = client
        .send_with_scoped_permissions(PromptInput::Text(PROMPT.into()), callback)
        .await
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        tokio::join!(
            async {
                while let Some(event) = turn.next().await {
                    event.unwrap();
                }
            },
            async {
                started.notified().await;
                client.cancel().await.unwrap();
                release.notify_one();
            }
        );
    })
    .await
    .expect("settle permission after cancellation");
    drop(turn);
    client.stop().await;
    assert_eq!(
        response(&fixture.capture(), 401)["result"]["outcome"],
        json!({"outcome":"cancelled"})
    );
}

#[tokio::test]
async fn unknown_or_absent_pre_tool_decision_denies_without_side_effects() {
    let fixture = Fixture::new("grok_handshake_pre_tool_bypass");
    let callback = Arc::new(
        |_| -> gobby_core::acp::CallbackFuture<Option<PreToolDecision>> {
            Box::pin(async { Ok(None) })
        },
    );
    let (capture, _) = run_requests(
        &fixture,
        AcpCallbacks {
            pre_tool: Some(callback),
            ..AcpCallbacks::default()
        },
    )
    .await;
    assert!(!fixture.cwd.join("handshake.txt").exists());
    assert!(!fixture.cwd.join("prompt.txt").exists());
    for id in [101, 102] {
        assert_eq!(response(&capture, id)["error"]["code"], -32000);
    }
}

#[tokio::test]
async fn terminal_gate_denial_wins_over_invalid_cwd() {
    let fixture = Fixture::new("grok_handshake_prompt");
    with_requests(
        &fixture,
        &[
            (
                301,
                "terminal/create",
                json!({"command":"synthetic-fixture-executable","cwd":"relative"}),
            ),
            (
                302,
                "terminal/create",
                json!({"command":"","cwd":"relative"}),
            ),
        ],
    );
    let (capture, _) = run_requests(
        &fixture,
        AcpCallbacks {
            pre_tool: Some(deny()),
            ..AcpCallbacks::default()
        },
    )
    .await;
    assert_eq!(
        response(&capture, 301)["error"],
        json!({"code":-32000,"message":"no shell"})
    );
    assert_eq!(
        response(&capture, 302)["error"],
        json!({"code":-32602,"message":"terminal/create command is required"})
    );
}

#[tokio::test]
async fn filesystem_validates_session_id_and_uses_only_caller_roots() {
    let fixture = Fixture::new("grok_handshake_prompt");
    fs::write(fixture.root.join("outside.txt"), "external").expect("fixture outside file");
    fs::write(fixture.cwd.join("inside.txt"), "local").expect("fixture inside file");
    with_requests(
        &fixture,
        &[
            (
                301,
                "fs/read_text_file",
                json!({"sessionId":"wrong","path":"@ROOT@/work/inside.txt"}),
            ),
            (
                302,
                "fs/read_text_file",
                json!({"path":"@ROOT@/work/inside.txt"}),
            ),
            (
                303,
                "fs/read_text_file",
                json!({"sessionId":"session-1","path":"@ROOT@/outside.txt"}),
            ),
        ],
    );
    let (capture, _) = run_requests(&fixture, AcpCallbacks::default()).await;
    assert_eq!(
        response(&capture, 301)["error"]["message"],
        "sessionId does not match the active ACP session"
    );
    assert_eq!(
        response(&capture, 302)["error"]["message"],
        "sessionId is required"
    );
    assert_eq!(response(&capture, 303)["error"]["code"], -32602);
}

#[cfg(any(target_os = "macos", windows))]
#[tokio::test]
async fn filesystem_refuses_case_variant_git_on_mac_and_windows() {
    let fixture = Fixture::new("grok_handshake_prompt");
    fs::create_dir(fixture.cwd.join(".GiT")).expect("fixture metadata dir");
    fs::write(fixture.cwd.join(".GiT/config"), "sample").expect("fixture metadata file");
    let session_id = fixture.expected["lines"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|line| line["json"]["result"]["sessionId"].as_str())
        .expect("recorded session id");
    with_requests(
        &fixture,
        &[(
            301,
            "fs/read_text_file",
            json!({
                "sessionId":session_id,"path":"@ROOT@/work/.GiT/config"
            }),
        )],
    );
    let (capture, _) = run_requests(&fixture, AcpCallbacks::default()).await;
    assert_eq!(response(&capture, 301)["error"]["code"], -32602);
    assert!(
        response(&capture, 301)["error"]["message"]
            .as_str()
            .unwrap()
            .contains(".git")
    );
}

pub(super) fn agy_scoped_permission_request(id: &str, name: &str, input: Value) -> Value {
    json!({
        "sessionId": "session-1",
        "toolCall": {
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "name": name,
            "kind": "execute",
            "status": "pending",
            "title": "Fixture operation",
            "args": input,
            "rawInput": input,
        },
        "options": [
            {"kind": "allow_once", "optionId": "allow"},
            {"kind": "reject_once", "optionId": "reject"},
        ],
    })
}

#[tokio::test]
async fn agy_recorded_shell_permission_uses_the_command_line_as_policy_input() {
    let params = agy_scoped_permission_request(
        "child-session:call_shell",
        "run_command",
        json!({"CommandLine": "touch fixture-marker", "WaitMsBeforeAsync": 100,
               "toolSummary": "Create a marker"}),
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let recorded = Arc::clone(&calls);
    let callback: PreToolCallback = Arc::new(move |request| {
        recorded.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move {
            assert_eq!(
                request.tool_use_id.as_deref(),
                Some("child-session:call_shell")
            );
            assert_eq!(request.tool_input["command"], "touch fixture-marker");
            Ok(Some(PreToolDecision::Allow {
                private_payload: None,
            }))
        })
    });
    let outcomes = scoped_permission_dialogue_for("agy", vec![params], callback).await;
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        outcomes,
        [json!({"outcome": "selected", "optionId": "allow"})]
    );
}

#[tokio::test]
async fn agy_recorded_mcp_permission_can_be_explicitly_denied() {
    let params = agy_scoped_permission_request(
        "call_mcp",
        "call_mcp_tool",
        json!({"ServerName": "fixture-server", "ToolName": "fixture-tool",
               "Arguments": {"value": "fixture"}}),
    );
    let calls = Arc::new(AtomicUsize::new(0));
    let recorded = Arc::clone(&calls);
    let callback: PreToolCallback = Arc::new(move |request| {
        recorded.fetch_add(1, Ordering::Relaxed);
        Box::pin(async move {
            assert_eq!(request.tool_use_id.as_deref(), Some("call_mcp"));
            assert_eq!(request.tool_input["server_name"], "fixture-server");
            assert_eq!(request.tool_input["tool_name"], "fixture-tool");
            assert_eq!(request.tool_input["arguments"], json!({"value": "fixture"}));
            Ok(Some(PreToolDecision::Deny { reason: None }))
        })
    });
    let outcomes = scoped_permission_dialogue_for("agy", vec![params], callback).await;
    assert_eq!(calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        outcomes,
        [json!({"outcome": "selected", "optionId": "reject"})]
    );
}
