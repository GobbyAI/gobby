use super::*;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;

fn update(call: &Value, event: &str, status: &str) -> Value {
    let mut call = call.clone();
    call["sessionUpdate"] = json!(event);
    call["status"] = json!(status);
    json!({"jsonrpc":"2.0", "method":"session/update", "params": {
        "sessionId":"local-acp", "update":call,
    }})
}

fn write_frame(root: &Path, file: &str, frame: Value) {
    fs::write(root.join(file), format!("{frame}\n")).unwrap();
}

async fn guarded_shell(next_prompt: Option<(&str, bool)>) {
    let rewrite = next_prompt.is_some();
    let (workspace, rig, host, port) = fixture_for_provider(false, "agy");
    port.rewrite_shell.store(rewrite, Ordering::SeqCst);
    let root = &workspace.0;
    let args =
        json!({"CommandLine":"printf original","WaitMsBeforeAsync":100,"toolSummary":"Fixture"});
    let call = json!({"toolCallId":"call_shell", "name":"run_command", "kind":"execute", "rawInput":args, "args":args});
    write_frame(
        root,
        "agy-announce.json",
        update(&call, "tool_call", "in_progress"),
    );
    write_frame(
        root,
        "agy-pending.json",
        update(&call, "tool_call_update", "pending"),
    );
    write_frame(
        root,
        "tool-request.json",
        json!({
            "jsonrpc":"2.0", "id":401, "method":"session/request_permission", "params": {
                "sessionId":"local-acp", "toolCall":call, "options":[
                    {"optionId":"once", "kind":"allow_once"}, {"optionId":"no", "kind":"reject_once"},
                ],
            },
        }),
    );
    if !rewrite {
        write_frame(
            root,
            "tool-events.jsonl",
            update(&call, "tool_call_update", "completed"),
        );
    }
    send_turn_for_provider(&rig, TURN, "agy").await;
    recovery::wait_for_record(&root.join("agy-announced")).await;
    let args = fs::read_to_string(root.join("launch-args.txt")).unwrap();
    let mut argv = args.lines();
    let settings = argv
        .find(|arg| *arg == "--settings")
        .and_then(|_| argv.next())
        .unwrap();
    let registration: Value = serde_json::from_slice(&fs::read(settings).unwrap()).unwrap();
    let handler = &registration["hooks"]["PreToolUse"][0];
    assert_eq!(handler["matcher"], "*");
    assert_eq!(handler["hooks"][0]["timeout"], 45);
    let command = handler["hooks"][0]["command"].as_str().unwrap();
    let mut guard = tokio::process::Command::new("/bin/sh")
        .args(["-c", command])
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("launch the registered guard against the managed receipt socket");
    let hook_input = json!({
        "hookEventName":"PreToolUse", "conversationId":"local-acp", "rootConversationId":"local-acp",
        "toolCall":{"id":"call_shell", "name":"run_command", "args":call["args"]},
    });
    guard
        .stdin
        .take()
        .unwrap()
        .write_all(hook_input.to_string().as_bytes())
        .await
        .unwrap();
    let output = guard.wait_with_output().await.unwrap();
    assert!(output.status.success());
    let decision: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(decision["decision"], "force_ask");
    assert!(
        port.tools.lock().unwrap().is_empty(),
        "announcement and hook receipt cannot run policy"
    );

    fs::write(root.join("send-content"), "").unwrap();
    fs::write(root.join("send-result"), "").unwrap();
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| {
        frame["done"] == true || frame["type"] == "chat_error"
    })
    .await
    .unwrap();
    assert!(
        frames.iter().any(|frame| frame["done"] == true),
        "{frames:?}"
    );
    let reply: Value =
        serde_json::from_slice(&fs::read(root.join("tool-reply.json")).unwrap()).unwrap();
    assert_eq!(
        reply["result"]["outcome"]["optionId"],
        if rewrite { "no" } else { "once" }
    );
    assert_eq!(root.join("tool-effect").exists(), !rewrite);
    let policy_calls = port
        .tools
        .lock()
        .unwrap()
        .iter()
        .filter(|(event, _)| *event == LifecycleEvent::BeforeTool)
        .count();
    assert_eq!(policy_calls, 1);
    if let Some((content, offers_rewrite)) = next_prompt {
        assert!(
            frames
                .iter()
                .any(|frame| frame.to_string().contains("printf replacement")),
            "{frames:?}"
        );
        for file in [
            "agy-announce.json",
            "agy-pending.json",
            "tool-request.json",
            "prompt.json",
        ] {
            fs::remove_file(root.join(file)).unwrap();
        }
        rig.runtime
            .handle(
                &rig.connection,
                "chat_message",
                json!({
                    "type": "chat_message", "conversation_id": ID, "request_id": "agy-retry",
                    "content": content, "provider": "agy",
                }),
            )
            .await
            .unwrap();
        let prompt = recovery::wait_for_record(&root.join("prompt.json")).await;
        assert_eq!(
            prompt.contains("printf replacement"),
            offers_rewrite,
            "{prompt}"
        );
    }
    host.stop(&target()).await.unwrap();
}

#[tokio::test]
#[ignore = "requires GOBBY_TEST_AGY_ACP_GHOOK pointing to the built guard"]
async fn agy_managed_hook_and_permission_gate_one_policy_evaluation() {
    guarded_shell(None).await;
}

#[tokio::test]
#[ignore = "requires GOBBY_TEST_AGY_ACP_GHOOK pointing to the built guard"]
async fn agy_refused_rewrite_is_shown_and_only_offered_on_the_next_prompt() {
    guarded_shell(Some(("Retry rewritten command", true))).await;
}

#[tokio::test]
#[ignore = "requires GOBBY_TEST_AGY_ACP_GHOOK pointing to the built guard"]
async fn agy_unrelated_next_prompt_does_not_inherit_the_rewrite() {
    guarded_shell(Some(("Tell me about this workspace", false))).await;
}

#[tokio::test]
async fn agy_unauthorized_completion_retires_without_running_policy() {
    let (workspace, rig, host, port) = fixture_for_provider(false, "agy");
    let call = json!({"toolCallId":"unapproved", "name":"run_command", "kind":"execute",
                      "rawInput":{"CommandLine":"printf fixture"}, "rawOutput":{"effect":true}});
    write_frame(
        &workspace.0,
        "tool-events.jsonl",
        update(&call, "tool_call_update", "completed"),
    );
    fs::write(workspace.0.join("send-content"), "").unwrap();
    fs::write(workspace.0.join("send-result"), "").unwrap();
    send_turn_for_provider(&rig, TURN, "agy").await;
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| frame["type"] == "chat_error")
        .await
        .unwrap();
    assert!(port.tools.lock().unwrap().is_empty());
    recovery::wait_for_record(&workspace.0.join("exits")).await;
    host.stop(&target()).await.unwrap();
}

#[tokio::test]
async fn agy_reloads_the_same_acp_session_after_interrupt() {
    let (workspace, rig, host, _) = fixture_for_provider(false, "agy");
    let root = &workspace.0;
    for name in ["can-load", "send-content", "send-result"] {
        fs::write(root.join(name), "").unwrap();
    }
    send_turn_for_provider(&rig, TURN, "agy").await;
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| frame["done"] == true)
        .await
        .unwrap();
    host.interrupt(&target()).await.unwrap();
    fs::remove_file(root.join("prompt.json")).unwrap();
    send_turn_for_provider(&rig, "agy-after-load", "agy").await;
    let prompt: Value =
        serde_json::from_str(&recovery::wait_for_record(&root.join("prompt.json")).await).unwrap();
    assert_eq!(prompt["params"]["sessionId"], "local-acp");
    let provider_input = fs::read_to_string(root.join("provider-input.jsonl")).unwrap();
    assert!(provider_input.lines().any(|line| {
        serde_json::from_str::<Value>(line).is_ok_and(|frame| {
            frame["method"] == "session/load" && frame["params"]["sessionId"] == "local-acp"
        })
    }));
    host.stop(&target()).await.unwrap();
}
