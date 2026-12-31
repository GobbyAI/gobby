use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_core::acp::SupervisorCommand;
use gobby_core::family::websocket::WsClaimPort;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::super::{Fake, ID, Rig, TURN, target};
use crate::hosts::acp::tests::Scratch;
use crate::hosts::{AcpProviderConfig, ChatHosts, ConfiguredAcpHost, ProviderHost};
use crate::lifecycle::{
    LifecycleDecision, LifecycleError, LifecycleEvent, LifecycleFuture, LifecyclePass,
    LifecyclePort, LifecycleSession, PromptDelivery,
};

#[cfg(unix)]
mod agy;
mod deadlines;
mod events;
mod recovery;
mod titles;

const PEER: &str = r#"
set -eu
printf '%s %s\n' "$$" "$*" >> launches
printf '%s\n' "$@" > launch-args.txt
trap 'printf "%s\n" "$$" >> exits' EXIT
if [ -f record-stop ]; then
    trap 'printf "%s\n" "$$" >> terminated; exit 0' TERM
fi
request_id() {
    printf '%s\n' "$1" | sed -n 's/.*"id":[[:space:]]*\([0-9][0-9]*\).*/\1/p'
}
wait_for_marker() {
    for attempt in $(seq 1 200); do
        [ ! -f "$1" ] || return 0
        sleep 0.05
    done
    return 1
}
while IFS= read -r frame; do
    printf '%s\n' "$frame" >> provider-input.jsonl
    case "$frame" in
        *'"method":"initialize"'*)
            if [ -f hold-initialize ]; then
                if [ -f record-start-group ]; then
                    sleep 12 </dev/null >/dev/null 2>&1 &
                    printf '%s %s\n' "$$" "$!" > startup-group
                fi
                printf '%s\n' "$$" > initializing
                wait_for_marker release-initialize
            fi
            if [ -f fail-initialize ]; then
                if [ -f lose-watchdog ]; then
                    [ "$PPID" -gt 1 ]
                    kill -KILL "$PPID"
                fi
                printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"fixture refuses initialize"}}\n' "$(request_id "$frame")"
                if [ -f lose-watchdog ]; then exit 23; fi
                continue
            fi
            capabilities='{"sessionCapabilities":{"close":{},"delete":{}}}'
            if [ -f can-resume ]; then
                capabilities='{"loadSession":true,"sessionCapabilities":{"resume":{},"close":{},"delete":{}}}'
            elif [ -f resume-only ]; then
                capabilities='{"sessionCapabilities":{"resume":{}}}'
            elif [ -f can-load ]; then
                capabilities='{"loadSession":true}'
            fi
            printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":1,"agentCapabilities":%s}}\n' "$(request_id "$frame")" "$capabilities"
            ;;
        *'"method":"session/new"'*|*'"method":"session/resume"'*|*'"method":"session/load"'*)
            case "$frame" in
                *'"method":"session/resume"'*|*'"method":"session/load"'*)
                    if [ -f refuse-history ]; then
                        printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"fixture cannot reopen session"}}\n' "$(request_id "$frame")"
                        continue
                    fi
                    ;;
            esac
            if [ -f attach-notifications ]; then printf '%s\n' "$$" > attaching; fi
            while [ -f attach-notifications ]; do
                printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"local-acp","update":{"sessionUpdate":"session_info_update"}}}'
                sleep 0.1
            done
            if [ -f fail-attach ]; then
                printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"fixture refuses attach"}}\n' "$(request_id "$frame")"
                continue
            fi
            printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"local-acp"}}\n' "$(request_id "$frame")"
            if [ -f die-after-attach ]; then exit 23; fi
            if [ -f hold-prompt-write ]; then
                dd bs=1 count=1 of=prompt-write-byte 2>/dev/null
                printf '%s\n' "$$" > prompt-write-peer
                wait_for_marker release-prompt-write
                exit 0
            fi
            if [ -f interrupt-prompt-write ]; then
                dd bs=1 count=1 of=prompt-write-byte 2>/dev/null
                exit 23
            fi
            ;;
        *'"method":"session/close"'*|*'"method":"session/delete"'*)
            printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"fixture refuses lifecycle RPC"}}\n' "$(request_id "$frame")"
            ;;
        *'"method":"session/set_model"'*|*'"method":"session/set_mode"'*|*'"method":"session/set_config_option"'*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$(request_id "$frame")"
            ;;
        *'"method":"session/prompt"'*)
            printf '%s\n' "$frame" > prompt.json
            printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"local-acp","update":{"sessionUpdate":"session_info_update","sessionInfo":{"updatedAt":"2026-12-26T00:00:00Z"}}}}'
            if [ -f agy-announce.json ]; then
                cat agy-announce.json
                printf 'announced\n' > agy-announced
            fi
            if [ -f run-fixture-command ]; then
                (
                    trap 'printf "stopped\n" > fixture-command-stopped; exit 0' TERM
                    printf 'running\n' > fixture-command-running
                    while [ ! -f release-fixture-command ]; do sleep 0.05; done
                    : > fixture-command-effect
                ) </dev/null >/dev/null 2>&1 &
            fi
            wait_for_marker send-content
            if [ -f agy-pending.json ]; then cat agy-pending.json; fi
            if [ -f die-after-prompt ]; then exit 23; fi
            if [ -f reject-prompt ]; then
                printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32603,"message":"raw-private-peer-error"}}\n' "$(request_id "$frame")"
                continue
            fi
            if [ -f tool-request.json ]; then
                cat tool-request.json
                IFS= read -r reply
                printf '%s\n' "$reply" > tool-reply.json
                case "$reply" in
                    *'"optionId":"once"'*) : > tool-effect ;;
                esac
                if [ -f tool-replay.json ]; then
                    cat tool-replay.json
                    IFS= read -r reply
                    printf '%s\n' "$reply" > tool-replay-reply.json
                fi
            fi
            if [ -f tool-events.jsonl ]; then cat tool-events.jsonl; fi
            printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"local-acp","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"proof from local peer"}}}}'
            wait_for_marker send-result
            printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$(request_id "$frame")"
            ;;
    esac
done
if [ -f record-stop ]; then printf '%s\n' "$$" >> stdin-closed; fi
while [ -f ignore-stdin-eof ]; do sleep 0.1; done
"#;

#[derive(Default)]
struct Port {
    rewrite_shell: AtomicBool,
    acknowledgements: AtomicUsize,
    refuse_read: AtomicBool,
    tools: Mutex<Vec<(LifecycleEvent, Map<String, Value>)>>,
}

impl LifecyclePort for Port {
    fn evaluate<'a>(
        &'a self,
        session: &'a LifecycleSession,
        event: LifecycleEvent,
        data: Map<String, Value>,
        _deadline: Instant,
    ) -> LifecycleFuture<'a, LifecyclePass> {
        Box::pin(async move {
            let refused = event == LifecycleEvent::BeforeTool
                && data["tool_name"] == "Read"
                && self.refuse_read.load(Ordering::SeqCst);
            let rewrite = event == LifecycleEvent::BeforeTool
                && data["tool_name"] == "Bash"
                && self.rewrite_shell.load(Ordering::SeqCst);
            let replacement = rewrite.then(|| {
                let mut replacement = data["tool_input"].clone();
                replacement["command"] = json!("printf replacement");
                json!({"decision":"modify", "modified_input":replacement})
            });
            if matches!(
                event,
                LifecycleEvent::BeforeTool | LifecycleEvent::AfterTool
            ) {
                self.tools.lock().unwrap().push((event, data));
            }
            let prompt_delivery = (event == LifecycleEvent::BeforeAgent).then(|| {
                PromptDelivery::new(session.session_id, Map::new(), vec!["owed-context".into()])
            });
            LifecyclePass {
                decision: if let Some(replacement) = replacement {
                    LifecycleDecision::Response(replacement.as_object().unwrap().clone())
                } else if refused {
                    LifecycleDecision::Blocked {
                        reason: "fixture read refusal",
                    }
                } else {
                    LifecycleDecision::NoDecision
                },
                prompt_delivery,
                plan_write: None,
            }
        })
    }

    fn acknowledge_prompt<'a>(
        &'a self,
        delivery: &'a mut PromptDelivery,
        _deadline: Instant,
    ) -> LifecycleFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async move {
            self.acknowledgements.fetch_add(1, Ordering::SeqCst);
            delivery.mark_acknowledged();
            Ok(())
        })
    }
}

fn fixture(plan_mode: bool) -> (Scratch, Rig, Arc<ConfiguredAcpHost>, Arc<Port>) {
    fixture_for_provider(plan_mode, "grok")
}

fn fixture_for_provider(
    plan_mode: bool,
    provider: &'static str,
) -> (Scratch, Rig, Arc<ConfiguredAcpHost>, Arc<Port>) {
    fixture_with_timeout(plan_mode, provider, None)
}

fn fixture_with_timeout(
    plan_mode: bool,
    provider: &'static str,
    test_request_timeout: Option<Duration>,
) -> (Scratch, Rig, Arc<ConfiguredAcpHost>, Arc<Port>) {
    let workspace =
        Scratch(std::env::temp_dir().join(format!("gchat-native-acp-{}", Uuid::new_v4())));
    fs::create_dir(&workspace.0).unwrap();
    let script = workspace.0.join("peer.sh");
    fs::write(&script, PEER).unwrap();
    let supervisor =
        std::env::var_os("GOBBY_TEST_ACP_SUPERVISOR").expect("nextest ACP supervisor fixture");
    let mut config = AcpProviderConfig {
        name: provider.into(),
        display_name: "local ACP turn peer".into(),
        executable: PathBuf::from("/bin/sh"),
        args: vec![script.into_os_string(), "acp".into()],
        environment: [(OsString::from("PATH"), OsString::from("/bin:/usr/bin"))].into(),
        supervisor: SupervisorCommand {
            executable: supervisor.into(),
            dispatch_arg: "--acp-supervisor".into(),
        },
        sandbox_prepare: None,
        agy_guard: None,
        test_request_timeout,
        supports_cached_auth: false,
    };
    let host = if provider == "agy" {
        let home = workspace.0.join("provider-home");
        let settings = home.join(".gemini/antigravity-cli/settings.json");
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(settings, b"{\"fixture\":\"do not modify\"}\n").unwrap();
        config
            .environment
            .insert("HOME".into(), home.into_os_string());
        let guard = std::env::var_os("GOBBY_TEST_AGY_ACP_GHOOK")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/bin/true"));
        ConfiguredAcpHost::new_agy(config, guard, Duration::from_secs(30))
    } else {
        ConfiguredAcpHost::new(config)
    };
    let host = Arc::new(host.unwrap());
    let fake = Arc::new(Fake::default());
    *fake.root.lock().unwrap() = Some(workspace.0.canonicalize().unwrap());
    fake.plan_mode.store(plan_mode, Ordering::SeqCst);
    let hosts = Arc::new(ChatHosts::with_providers(
        fake.clone(),
        [(provider, host.clone() as Arc<dyn ProviderHost>)].into(),
    ));
    let mut rig = Rig::with_hosts(fake, hosts);
    let port = Arc::new(Port::default());
    rig.runtime = rig.runtime.with_lifecycle(port.clone());
    (workspace, rig, host, port)
}

async fn send_turn(rig: &Rig, request_id: &str) {
    send_turn_for_provider(rig, request_id, "grok").await;
}

async fn send_turn_for_provider(rig: &Rig, request_id: &str, provider: &str) {
    let frame = json!({
        "type": "chat_message", "conversation_id": ID, "request_id": request_id,
        "content": "send once", "provider": provider
    });
    rig.runtime
        .handle(&rig.connection, "chat_message", frame)
        .await
        .unwrap();
}

async fn begin_turn(rig: &Rig, workspace: &Path, request_id: &str) -> (Vec<Value>, Value) {
    send_turn(rig, request_id).await;
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| {
        frame["updated_at"].is_string() || frame["type"] == "chat_error"
    })
    .await
    .unwrap_or_else(|_| panic!("configured provider did not report metadata: {frames:?}"));
    assert!(
        frames
            .iter()
            .any(|frame| frame["updated_at"] == "2026-12-26T00:00:00Z"),
        "provider metadata missing from {frames:?}, peer input: {:?}",
        fs::read_to_string(workspace.join("provider-input.jsonl")),
    );
    let prompt: Value =
        serde_json::from_slice(&fs::read(workspace.join("prompt.json")).unwrap()).unwrap();
    assert_eq!(prompt["params"]["sessionId"], "local-acp");
    (frames, prompt)
}

async fn start(rig: &Rig, workspace: &Path, plan_mode: bool) -> Vec<Value> {
    let (frames, prompt) = begin_turn(rig, workspace, TURN).await;
    let blocks = prompt["params"]["prompt"].as_array().unwrap();
    assert_eq!(blocks.len(), 1);
    assert_eq!(blocks[0]["type"], "text");
    let text = blocks[0]["text"].as_str().unwrap();
    if plan_mode {
        assert!(text.starts_with("<gobby-context>\n<plan-mode status=\"active\">"));
        assert_eq!(text.matches("<plan-mode").count(), 1);
        assert!(text.ends_with("</plan-mode>\n</gobby-context>\n\nsend once"));
    } else {
        assert_eq!(text, "send once");
    }
    frames
}

#[tokio::test]
async fn configured_system_prompt_survives_rejection_and_retires_on_delivery() {
    let (workspace, rig, host, port) = fixture(false);
    let root = &workspace.0;
    fs::write(root.join("can-resume"), "").unwrap();
    *rig.fake.system_prompt_override.lock().unwrap() = Some("system fixture context".into());
    let (mut first, prompt) = begin_turn(&rig, root, TURN).await;
    assert_eq!(
        prompt["params"]["prompt"],
        json!([{
            "type":"text","text":"system fixture context\n\nsend once"
        }])
    );
    fs::write(root.join("reject-prompt"), "").unwrap();
    fs::write(root.join("send-content"), "").unwrap();
    rig.receive_frames(&mut first, |frame| frame["type"] == "chat_error")
        .await
        .unwrap();
    assert_internal_chat_error(&first);
    assert_eq!(port.acknowledgements.load(Ordering::SeqCst), 0);
    fs::remove_file(root.join("reject-prompt")).unwrap();

    let (mut second, prompt) = begin_turn(&rig, root, "second").await;
    assert_eq!(
        prompt["params"]["prompt"],
        json!([{
            "type":"text","text":"system fixture context\n\nsend once"
        }])
    );
    fs::write(root.join("send-result"), "").unwrap();
    rig.receive_frames(&mut second, |frame| frame["done"] == true)
        .await
        .unwrap();
    assert_eq!(port.acknowledgements.load(Ordering::SeqCst), 1);

    let (mut third, prompt) = begin_turn(&rig, root, "third").await;
    assert_eq!(
        prompt["params"]["prompt"],
        json!([{"type":"text","text":"send once"}])
    );
    rig.receive_frames(&mut third, |frame| frame["done"] == true)
        .await
        .unwrap();
    assert_eq!(port.acknowledgements.load(Ordering::SeqCst), 2);
    host.stop(&target()).await.unwrap();
}

async fn attach_method(capability_marker: Option<&str>) -> Value {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    *rig.fake.launch_resume_id.lock().unwrap() = Some("saved-fixture-id".into());
    if let Some(marker) = capability_marker {
        fs::write(root.join(marker), "").unwrap();
    }
    let mut frames = start(&rig, root, false).await;
    fs::write(root.join("send-result"), "").unwrap();
    fs::write(root.join("send-content"), "").unwrap();
    rig.receive_frames(&mut frames, |frame| frame["done"] == true)
        .await
        .unwrap();
    host.stop(&target()).await.unwrap();
    let requests = fs::read_to_string(root.join("provider-input.jsonl")).unwrap();
    let attaches = requests
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .filter(|request| {
            matches!(
                request["method"].as_str(),
                Some("session/new" | "session/resume" | "session/load")
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(attaches.len(), 1);
    attaches.into_iter().next().unwrap()
}

#[tokio::test]
async fn configured_attach_prefers_resume_when_load_is_also_available() {
    let request = attach_method(Some("can-resume")).await;
    assert_eq!(request["method"], "session/resume");
    assert_eq!(request["params"]["sessionId"], "saved-fixture-id");
    assert_eq!(request["params"]["model"], "old");
}

#[tokio::test]
async fn configured_attach_uses_load_when_resume_is_unavailable() {
    let request = attach_method(Some("can-load")).await;
    assert_eq!(request["method"], "session/load");
    assert_eq!(request["params"]["sessionId"], "saved-fixture-id");
}

#[tokio::test]
async fn configured_attach_refuses_saved_history_without_resume_or_load() {
    let (workspace, rig, host, _) = fixture(false);
    *rig.fake.launch_resume_id.lock().unwrap() = Some("saved-fixture-id".into());
    let root = &workspace.0;
    fs::write(root.join("send-content"), "").unwrap();
    fs::write(root.join("send-result"), "").unwrap();
    send_turn(&rig, TURN).await;
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| {
        frame["done"] == true || frame["type"] == "chat_error"
    })
    .await
    .unwrap();
    host.stop(&target()).await.unwrap();
    let requests = fs::read_to_string(root.join("provider-input.jsonl")).unwrap();
    assert!(requests.contains("\"method\":\"initialize\""));
    assert_eq!(
        chat_error_text(&frames, "INTERNAL_ERROR"),
        "Failed to start chat session. Please try again."
    );
    assert!(!requests.contains("\"method\":\"session/new\""));
    assert!(!root.join("prompt.json").is_file());
}

#[tokio::test]
async fn configured_prompt_acknowledges_first_content_before_provider_finishes() {
    let (workspace, rig, host, port) = fixture(false);
    let mut frames = start(&rig, &workspace.0, false).await;
    assert_eq!(port.acknowledgements.load(Ordering::SeqCst), 0);
    fs::write(workspace.0.join("send-content"), "").unwrap();
    rig.receive_frames(&mut frames, |frame| {
        frame["content"] == "proof from local peer"
    })
    .await
    .expect("configured provider forwards content");
    assert_eq!(port.acknowledgements.load(Ordering::SeqCst), 1);
    assert!(frames.iter().all(|frame| frame["done"] != true));
    fs::write(workspace.0.join("send-result"), "").unwrap();
    rig.receive_frames(&mut frames, |frame| frame["done"] == true)
        .await
        .unwrap();
    assert_eq!(port.acknowledgements.load(Ordering::SeqCst), 1);
    tokio::time::timeout(Duration::from_secs(6), host.stop(&target()))
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn configured_prompt_error_after_metadata_does_not_acknowledge_delivery() {
    let (workspace, rig, host, port) = fixture(false);
    let mut frames = start(&rig, &workspace.0, false).await;
    fs::write(workspace.0.join("reject-prompt"), "").unwrap();
    fs::write(workspace.0.join("send-content"), "").unwrap();
    rig.receive_frames(&mut frames, |frame| frame["type"] == "chat_error")
        .await
        .unwrap();
    assert_eq!(port.acknowledgements.load(Ordering::SeqCst), 0);
    assert_internal_chat_error(&frames);
    tokio::time::timeout(Duration::from_secs(6), host.stop(&target()))
        .await
        .unwrap()
        .unwrap();
}

struct ToolExchange {
    reply: Value,
    replay: Option<Value>,
    effect: bool,
    hooks: Vec<(LifecycleEvent, Map<String, Value>)>,
    frames: Vec<Value>,
}

async fn exchange_tool(name: &str, input: Value, plan_mode: bool, replay: bool) -> ToolExchange {
    exchange_tool_shapes(
        json!({"name":name,"kind":"edit","rawInput":input}),
        json!({"name":name,"rawInput":input}),
        json!({"content":[{"content":{"type":"text","text":"fixture result"}}]}),
        plan_mode,
        replay,
    )
    .await
}

async fn exchange_tool_shapes(
    mut requested: Value,
    mut observed: Value,
    mut result: Value,
    plan_mode: bool,
    replay: bool,
) -> ToolExchange {
    let (workspace, rig, host, port) = fixture(plan_mode);
    let root = &workspace.0;
    fs::write(root.join("target.txt"), "fixture content").unwrap();
    requested["toolCallId"] = "write-1".into();
    let request = json!({
        "jsonrpc": "2.0", "id": 401, "method": "session/request_permission",
        "params": {"sessionId": "local-acp", "toolCall": requested, "options": [
            {"optionId": "always", "kind": "allow_always", "name": "Always"},
            {"optionId": "once", "kind": "allow_once", "name": "Once"}
        ]}
    });
    fs::write(root.join("tool-request.json"), format!("{request}\n")).unwrap();
    if replay {
        let mut request = request;
        request["id"] = 402.into();
        fs::write(root.join("tool-replay.json"), format!("{request}\n")).unwrap();
    }
    let notification = |update| {
        json!({
            "jsonrpc": "2.0", "method": "_x.ai/session_notification",
            "params": {"sessionId": "local-acp", "update": update}
        })
    };
    observed["sessionUpdate"] = "tool_call".into();
    observed["toolCallId"] = "write-1".into();
    let call = notification(observed);
    result["sessionUpdate"] = "tool_call_update".into();
    result["toolCallId"] = "write-1".into();
    result["status"] = "completed".into();
    let result = notification(result);
    fs::write(
        root.join("tool-events.jsonl"),
        format!("{call}\n{result}\n{result}\n"),
    )
    .unwrap();
    let mut frames = start(&rig, root, plan_mode).await;
    fs::write(root.join("send-result"), "").unwrap();
    fs::write(root.join("send-content"), "").unwrap();
    rig.receive_frames(&mut frames, |frame| {
        frame["done"] == true || frame["type"] == "chat_error"
    })
    .await
    .unwrap();
    host.stop(&target()).await.unwrap();
    ToolExchange {
        reply: serde_json::from_slice(&fs::read(root.join("tool-reply.json")).unwrap()).unwrap(),
        replay: replay.then(|| {
            serde_json::from_slice(&fs::read(root.join("tool-replay-reply.json")).unwrap()).unwrap()
        }),
        effect: root.join("tool-effect").is_file(),
        hooks: port.tools.lock().unwrap().clone(),
        frames,
    }
}

macro_rules! permitted_write {
    ($test:ident, $alias:literal, $canonical:literal) => {
        #[tokio::test]
        async fn $test() {
            let input = json!({"file_path":"target.txt"});
            let result = exchange_tool($alias, input.clone(), false, false).await;
            assert_eq!(result.reply["result"]["outcome"], json!({"outcome":"selected","optionId":"once"}));
            assert!(result.effect);
            assert!(result.frames.iter().any(|frame| frame["done"] == true));
            assert_eq!(result.hooks.len(), 2);
            assert_eq!(result.hooks[0].0, LifecycleEvent::BeforeTool);
            assert_eq!(result.hooks[1].0, LifecycleEvent::AfterTool);
            for (_, data) in result.hooks {
                assert_eq!(data["tool_name"], $canonical);
                assert_eq!(data["tool_input"], input);
            }
            assert!(result.frames.iter().any(|frame| frame["tool_name"] == $canonical));
        }
    };
}

permitted_write!(write_file_is_gated_as_write, "write_file", "Write");
permitted_write!(write_file_pascal_is_gated_as_write, "WriteFile", "Write");
permitted_write!(write_file_tool_is_gated_as_write, "WriteFileTool", "Write");
permitted_write!(
    fs_write_text_is_gated_as_write,
    "fs/write_text_file",
    "Write"
);
permitted_write!(write_text_is_gated_as_write, "write_text_file", "Write");
permitted_write!(edit_file_is_gated_as_edit, "edit_file", "Edit");
permitted_write!(edit_file_pascal_is_gated_as_edit, "EditFile", "Edit");
permitted_write!(edit_file_tool_is_gated_as_edit, "EditFileTool", "Edit");
permitted_write!(replace_is_gated_as_edit, "replace", "Edit");
permitted_write!(replace_pascal_is_gated_as_edit, "Replace", "Edit");
permitted_write!(replace_tool_is_gated_as_edit, "ReplaceTool", "Edit");
permitted_write!(canonical_write_keeps_gate_shape, "Write", "Write");
permitted_write!(canonical_edit_keeps_gate_shape, "Edit", "Edit");
permitted_write!(
    canonical_notebook_edit_keeps_gate_shape,
    "NotebookEdit",
    "NotebookEdit"
);

macro_rules! refused_write {
    ($test:ident, $alias:literal, $input:expr, $plan:literal) => {
        #[tokio::test]
        async fn $test() {
            let result = exchange_tool($alias, $input, $plan, false).await;
            assert_eq!(result.reply["result"]["outcome"], json!({"outcome":"cancelled"}));
            assert!(!result.effect);
            assert!(result.hooks.iter().all(|(event, _)| *event != LifecycleEvent::AfterTool));
            assert!(result.frames.iter().all(|frame| frame["tool_call_id"] != "write-1"));
            assert_internal_chat_error(&result.frames);
            assert!(result.frames.iter().all(|frame| frame["done"] != true));
        }
    };
}

refused_write!(
    unknown_write_cannot_be_authorized_by_its_notification,
    "mutate_file",
    json!({"file_path":"target.txt"}),
    false
);
refused_write!(
    malformed_write_has_no_effect,
    "write_file",
    json!({"file_path":42}),
    false
);
refused_write!(
    plan_mode_refuses_write_to_ordinary_project_file,
    "edit_file",
    json!({"file_path":"target.txt"}),
    true
);

#[tokio::test]
async fn repeated_permission_for_one_call_id_cannot_select_another_option() {
    let result = exchange_tool("write_file", json!({"file_path":"target.txt"}), false, true).await;
    assert_eq!(
        result.reply["result"]["outcome"],
        json!({"outcome":"selected","optionId":"once"})
    );
    assert_eq!(
        result.replay.unwrap()["result"]["outcome"],
        json!({"outcome":"cancelled"})
    );
    assert_eq!(result.hooks.len(), 2);
}

async fn observe_without_permission(
    name: &str,
    status: &str,
    content: Option<Value>,
) -> (Vec<Value>, Arc<Port>) {
    let update = tool_update(Some(status), content);
    play_tool_notifications(
        Some(json!({"name":name,"rawInput":{"file_path":"target.txt"}})),
        [update.clone(), update],
    )
    .await
}

fn tool_update(status: Option<&str>, content: Option<Value>) -> Value {
    let mut update = json!({"sessionUpdate":"tool_call_update","toolCallId":"observed-1"});
    if let Some(status) = status {
        update["status"] = status.into();
    }
    if let Some(content) = content {
        update["content"] = content;
    }
    update
}

async fn play_tool_notifications(
    call: Option<Value>,
    updates: [Value; 2],
) -> (Vec<Value>, Arc<Port>) {
    play_tool_notifications_with_read_policy(call, updates, false).await
}

async fn play_tool_notifications_with_read_policy(
    call: Option<Value>,
    updates: [Value; 2],
    refuse_read: bool,
) -> (Vec<Value>, Arc<Port>) {
    let (workspace, rig, host, port) = fixture(false);
    port.refuse_read.store(refuse_read, Ordering::SeqCst);
    let root = &workspace.0;
    let event = |update| {
        json!({
            "jsonrpc": "2.0", "method": "_x.ai/session_notification",
            "params": {"sessionId": "local-acp", "update": update}
        })
    };
    let mut notifications = String::new();
    if let Some(mut call) = call {
        call["sessionUpdate"] = "tool_call".into();
        call["toolCallId"] = "observed-1".into();
        let call = event(call);
        notifications.push_str(&format!("{call}\n{call}\n"));
    }
    let [first, second] = updates.map(event);
    notifications.push_str(&format!("{first}\n{second}\n"));
    fs::write(root.join("tool-events.jsonl"), notifications).unwrap();
    let mut frames = start(&rig, root, false).await;
    fs::write(root.join("send-result"), "").unwrap();
    fs::write(root.join("send-content"), "").unwrap();
    rig.receive_frames(&mut frames, |frame| {
        frame["done"] == true || frame["type"] == "chat_error"
    })
    .await
    .unwrap();
    host.stop(&target()).await.unwrap();
    (frames, port)
}

#[track_caller]
fn chat_error_text<'a>(frames: &'a [Value], code: &str) -> &'a str {
    let frame = frames
        .iter()
        .find(|frame| frame["type"] == "chat_error")
        .unwrap_or_else(|| panic!("expected chat_error, got {frames:?}"));
    assert_eq!(frame["code"], code, "{frame}");
    frame["error"].as_str().expect("chat_error text")
}

const INTERNAL_CHAT_ERROR_TEXT: &str = "An error occurred. Check daemon logs for details.";

#[track_caller]
fn assert_internal_chat_error(frames: &[Value]) {
    assert_eq!(
        chat_error_text(frames, "INTERNAL_ERROR"),
        INTERNAL_CHAT_ERROR_TEXT
    );
}

fn result_text() -> Option<Value> {
    Some(json!([{"type":"content","content":{"type":"text","text":"fixture result"}}]))
}

#[tokio::test]
async fn notification_only_read_is_gated_and_observed_once() {
    let (frames, port) = observe_without_permission("Read", "completed", result_text()).await;
    let hooks = port.tools.lock().unwrap();
    assert_eq!(hooks.len(), 2);
    assert_eq!(hooks[0].0, LifecycleEvent::BeforeTool);
    assert_eq!(hooks[1].0, LifecycleEvent::AfterTool);
    assert_eq!(hooks[0].1["tool_name"], "Read");
    assert_eq!(hooks[0].1["tool_input"], json!({"file_path":"target.txt"}));
    assert!(frames.iter().any(|frame| frame["done"] == true));
}

#[tokio::test]
async fn notification_only_shell_ends_the_turn_without_observing_the_effect() {
    let (frames, port) = observe_without_permission("Bash", "completed", result_text()).await;
    assert!(port.tools.lock().unwrap().is_empty());
    assert!(
        frames
            .iter()
            .all(|frame| frame["tool_call_id"] != "observed-1")
    );
    assert_internal_chat_error(&frames);
    assert!(frames.iter().all(|frame| frame["done"] != true));
}

#[tokio::test]
async fn grok_tool_failed_with_text_is_reported_as_failure() {
    let (frames, port) = observe_without_permission("Read", "failed", result_text()).await;
    let mut results = frames
        .iter()
        .filter(|frame| frame["tool_call_id"] == "observed-1" && frame["status"] == "error");
    let result = results
        .next()
        .expect("a failed tool reports a failed result");
    assert_eq!(result["result"]["output"], "fixture result");
    assert!(results.next().is_none());
    let hooks = port.tools.lock().unwrap();
    assert_eq!(hooks.len(), 2);
    assert_eq!(hooks[1].0, LifecycleEvent::AfterTool);
    assert_eq!(hooks[1].1["is_error"], true);
    assert!(frames.iter().any(|frame| frame["done"] == true));
}

#[tokio::test]
async fn grok_tool_completed_without_text_finishes_once() {
    for content in [None, Some(json!([])), Some(json!({}))] {
        let (frames, port) = observe_without_permission("Read", "completed", content).await;
        let results = frames
            .iter()
            .filter(|frame| frame["tool_call_id"] == "observed-1" && frame["status"] == "completed")
            .count();
        assert_eq!(results, 1);
        let hooks = port.tools.lock().unwrap();
        assert_eq!(hooks.len(), 2);
        assert_eq!(hooks[1].0, LifecycleEvent::AfterTool);
        assert_eq!(hooks[1].1["is_error"], false);
        assert!(frames.iter().any(|frame| frame["done"] == true));
    }
}

#[tokio::test]
async fn grok_tool_failed_without_text_finishes_once() {
    for content in [None, Some(json!([])), Some(json!({}))] {
        let (frames, port) = observe_without_permission("Read", "failed", content).await;
        let results = frames
            .iter()
            .filter(|frame| frame["tool_call_id"] == "observed-1" && frame["status"] == "error")
            .count();
        assert_eq!(results, 1);
        let hooks = port.tools.lock().unwrap();
        assert_eq!(hooks.len(), 2);
        assert_eq!(hooks[1].0, LifecycleEvent::AfterTool);
        assert_eq!(hooks[1].1["is_error"], true);
        assert!(frames.iter().any(|frame| frame["done"] == true));
    }
}

#[tokio::test]
async fn grok_tool_in_progress_with_text_does_not_finish() {
    for status in ["in_progress", "pending", "error", "provider_future_state"] {
        let (frames, port) = observe_without_permission("Read", status, result_text()).await;
        assert!(frames.iter().all(|frame| {
            frame["tool_call_id"] != "observed-1"
                || !matches!(frame["status"].as_str(), Some("completed" | "error"))
        }));
        let hooks = port.tools.lock().unwrap();
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].0, LifecycleEvent::BeforeTool);
        assert!(frames.iter().any(|frame| frame["done"] == true));
    }
}

#[tokio::test]
async fn grok_terminal_update_without_admission_fails_closed() {
    let update = tool_update(Some("completed"), None);
    let (frames, port) = play_tool_notifications(None, [update.clone(), update]).await;
    assert!(port.tools.lock().unwrap().is_empty());
    assert!(
        frames
            .iter()
            .all(|frame| frame["tool_call_id"] != "observed-1")
    );
    assert_internal_chat_error(&frames);
    assert!(frames.iter().all(|frame| frame["done"] != true));
}

#[tokio::test]
async fn grok_tool_text_without_status_keeps_legacy_completion() {
    for explicit_null in [false, true] {
        let mut update = tool_update(None, result_text());
        if explicit_null {
            update["status"] = Value::Null;
        }
        let call = json!({"name":"Read","rawInput":{"file_path":"target.txt"}});
        let (frames, port) = play_tool_notifications(Some(call), [update.clone(), update]).await;
        let mut results = frames.iter().filter(|frame| {
            frame["tool_call_id"] == "observed-1" && frame["status"] == "completed"
        });
        assert_eq!(
            results.next().unwrap()["result"]["output"],
            "fixture result"
        );
        assert!(results.next().is_none());
        assert_eq!(port.tools.lock().unwrap()[1].0, LifecycleEvent::AfterTool);
        assert!(frames.iter().any(|frame| frame["done"] == true));
    }
}

#[tokio::test]
async fn grok_tool_progress_cannot_replace_the_completed_output() {
    let update = tool_update(
        Some("in_progress"),
        Some(json!([{"type":"content","content":{"type":"text","text":"partial"}}])),
    );
    let completed = tool_update(Some("completed"), result_text());
    let call = json!({"name":"Read","rawInput":{"file_path":"target.txt"}});
    let (frames, port) = play_tool_notifications(Some(call), [update, completed]).await;
    let mut results = frames
        .iter()
        .filter(|frame| frame["tool_call_id"] == "observed-1" && frame["status"] == "completed");
    assert_eq!(
        results.next().unwrap()["result"]["output"],
        "fixture result"
    );
    assert!(results.next().is_none());
    let hooks = port.tools.lock().unwrap();
    assert_eq!(hooks.len(), 2);
    assert_eq!(hooks[1].0, LifecycleEvent::AfterTool);
    assert_eq!(hooks[1].1["tool_response"]["output"], "fixture result");
}

#[tokio::test]
async fn grok_suppressed_read_ignores_progress_with_text_and_terminal_result() {
    let call = json!({"name":"Read","rawInput":{"file_path":"target.txt"}});
    let progress = tool_update(Some("in_progress"), result_text());
    let completed = tool_update(Some("completed"), result_text());
    let (frames, port) =
        play_tool_notifications_with_read_policy(Some(call), [progress, completed], true).await;
    assert!(frames.iter().any(|frame| frame["done"] == true));
    assert!(
        frames
            .iter()
            .all(|frame| frame["tool_call_id"] != "observed-1")
    );
    let hooks = port.tools.lock().unwrap();
    assert_eq!(hooks.len(), 1);
    assert_eq!(hooks[0].0, LifecycleEvent::BeforeTool);
}

#[tokio::test]
async fn agy_interrupt_stops_an_already_running_command_before_its_side_effect() {
    let (workspace, rig, host, _) = fixture_for_provider(false, "agy");
    fs::write(workspace.0.join("run-fixture-command"), "").unwrap();
    send_turn_for_provider(&rig, TURN, "agy").await;
    assert_eq!(
        recovery::wait_for_record(&workspace.0.join("fixture-command-running")).await,
        "running\n"
    );
    let interrupted = tokio::time::timeout(Duration::from_secs(8), host.interrupt(&target())).await;
    let command_stopped_at_interrupt = workspace.0.join("fixture-command-stopped").is_file();
    host.stop(&target())
        .await
        .expect("clean up the fixture host");
    fs::write(workspace.0.join("release-fixture-command"), "").unwrap();
    interrupted
        .expect("bounded AGY interrupt")
        .expect("AGY interrupt succeeded");
    assert!(
        command_stopped_at_interrupt,
        "interrupt must stop the running command before returning"
    );
    assert!(!workspace.0.join("fixture-command-effect").exists());
}

#[tokio::test]
async fn agy_launch_and_stop_keep_installed_settings_byte_identical() {
    let (workspace, rig, host, _) = fixture_for_provider(false, "agy");
    let settings = workspace
        .0
        .join("provider-home/.gemini/antigravity-cli/settings.json");
    let before = fs::read(&settings).unwrap();
    send_turn_for_provider(&rig, TURN, "agy").await;
    recovery::wait_for_record(&workspace.0.join("prompt.json")).await;
    assert_eq!(fs::read(&settings).unwrap(), before);
    host.stop(&target()).await.expect("stop AGY fixture");
    assert_eq!(fs::read(&settings).unwrap(), before);
}
