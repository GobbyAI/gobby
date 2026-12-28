use std::sync::Arc;

use super::{
    Duration, ID, Ordering, Path, ProviderHost, Rig, TURN, Value, assert_internal_chat_error,
    chat_error_text, fixture, fs, json, send_turn, target,
};
use crate::acp_lifecycle::LifecycleError;
use crate::hosts::StopOutcome;
use crate::hosts::tests::storage;
use crate::ws_turn::TurnHost;
use gobby_core::family::websocket::WsClaimPort;
use gobby_sessions::chat_rows;
use gobby_sessions::register::{WebChatRegistration, register_web_chat_in};
use gobby_test_support::full_daemon::pid_alive;
use tokio::time::timeout;
use uuid::Uuid;

async fn outcome(rig: &Rig, request_id: &str) -> Vec<Value> {
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| {
        frame["request_id"] == request_id
            && (frame["type"] == "chat_error" || frame["done"] == true)
    })
    .await
    .expect("turn outcome");
    frames
}

fn launches(root: &Path) -> Vec<String> {
    fs::read_to_string(root.join("launches"))
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn prompts(root: &Path) -> usize {
    fs::read_to_string(root.join("provider-input.jsonl"))
        .unwrap()
        .lines()
        .filter(|line| line.contains("\"method\":\"session/prompt\""))
        .count()
}

fn release_turn(root: &Path) {
    fs::write(root.join("send-result"), "").unwrap();
    fs::write(root.join("send-content"), "").unwrap();
}

async fn lose_provider_during_turn(root: &Path, rig: &Rig) {
    fs::write(root.join("die-after-prompt"), "").unwrap();
    send_turn(rig, "provider-exit").await;
    let frames = outcome(rig, "provider-exit").await;
    chat_error_text(&frames, "CONNECTION_ERROR");
    fs::remove_file(root.join("die-after-prompt")).unwrap();
}

pub(super) async fn wait_for_record(path: &Path) -> String {
    wait_for_record_within(path, Duration::from_secs(4)).await
}

pub(super) async fn wait_for_record_within(path: &Path, limit: Duration) -> String {
    timeout(limit, async {
        loop {
            if let Ok(record) = fs::read_to_string(path)
                && !record.trim().is_empty()
            {
                return record;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("missing fixture record {path:?}"))
}

#[tokio::test]
async fn provider_death_does_not_replay_and_next_turn_launches() {
    let (workspace, rig, host, port) = fixture(false);
    let root = &workspace.0;
    fs::write(root.join("can-resume"), "").unwrap();
    fs::write(root.join("die-after-prompt"), "").unwrap();
    send_turn(&rig, TURN).await;
    release_turn(root);
    let first = outcome(&rig, TURN).await;
    chat_error_text(&first, "CONNECTION_ERROR");
    assert_eq!(port.acknowledgements.load(Ordering::SeqCst), 0);
    assert_eq!(launches(root).len(), 1);
    assert_eq!(prompts(root), 1);

    fs::remove_file(root.join("die-after-prompt")).unwrap();
    send_turn(&rig, "after-death").await;
    let second = outcome(&rig, "after-death").await;
    host.stop(&target()).await.unwrap();
    assert!(second.iter().any(|frame| frame["done"] == true));
    assert_eq!(launches(root).len(), 2);
    assert_eq!(prompts(root), 2);
    let requests = fs::read_to_string(root.join("provider-input.jsonl")).unwrap();
    assert!(requests.contains("\"method\":\"session/resume\""));
}

#[tokio::test]
async fn unapproved_tool_retires_the_peer_and_next_turn_launches() {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    fs::write(root.join("can-resume"), "").unwrap();
    *rig.fake.system_prompt_override.lock().unwrap() = Some("fresh session context".into());
    let report = json!({
        "jsonrpc":"2.0","method":"_x.ai/session_notification",
        "params":{"sessionId":"local-acp","update":{
            "sessionUpdate":"tool_call","toolCallId":"unapproved","title":"run_terminal_command",
            "rawInput":{"command":"fixture-only"},
        }},
    });
    fs::write(root.join("tool-events.jsonl"), format!("{report}\n")).unwrap();
    send_turn(&rig, TURN).await;
    release_turn(root);
    let first = outcome(&rig, TURN).await;
    assert_internal_chat_error(&first);
    let starts = launches(root);
    assert_eq!(starts.len(), 1);
    let first_pid = starts[0].split_whitespace().next().unwrap();
    let exits = fs::read_to_string(root.join("exits")).unwrap();
    assert!(exits.lines().any(|pid| pid == first_pid));

    fs::remove_file(root.join("tool-events.jsonl")).unwrap();
    send_turn(&rig, "after-tool-refusal").await;
    let second = outcome(&rig, "after-tool-refusal").await;
    host.stop(&target()).await.unwrap();
    assert!(second.iter().any(|frame| frame["done"] == true));
    assert_eq!(launches(root).len(), 2);
    assert_eq!(prompts(root), 2);
    let requests = fs::read_to_string(root.join("provider-input.jsonl")).unwrap();
    assert_eq!(requests.matches("fresh session context").count(), 1);
    assert!(requests.contains("\"method\":\"session/resume\""));
}

#[tokio::test]
async fn exit_before_first_prompt_can_start_fresh_with_the_system_context() {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    *rig.fake.system_prompt_override.lock().unwrap() = Some("first context after restart".into());
    fs::write(root.join("can-resume"), "").unwrap();
    fs::write(root.join("refuse-history"), "").unwrap();
    fs::write(root.join("die-after-attach"), "").unwrap();
    rig.hosts
        .prepare(&super::super::super::request("grok"))
        .await
        .unwrap();
    let exited = wait_for_record(&root.join("exits")).await;
    let pid = exited.lines().next().unwrap().parse().unwrap();
    // The fixture records its PID from an EXIT trap, before the process has ended.
    timeout(Duration::from_secs(4), async {
        while pid_alive(pid) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("first provider exits before the next prepare");
    assert_eq!(prompts(root), 0);
    fs::remove_file(root.join("die-after-attach")).unwrap();
    rig.hosts
        .prepare(&super::super::super::request("grok"))
        .await
        .unwrap();

    release_turn(root);
    send_turn(&rig, TURN).await;
    let frames = outcome(&rig, TURN).await;
    host.stop(&target()).await.unwrap();
    assert!(frames.iter().any(|frame| frame["done"] == true));
    let requests = fs::read_to_string(root.join("provider-input.jsonl")).unwrap();
    assert_eq!(requests.matches("\"method\":\"session/new\"").count(), 2);
    assert!(!requests.contains("\"method\":\"session/resume\""));
    assert!(!requests.contains("\"method\":\"session/load\""));
    assert_eq!(requests.matches("first context after restart").count(), 1);
    assert_eq!(prompts(root), 1);
}

#[tokio::test]
async fn switch_model_before_first_prompt_creates_fresh_session_with_system_context() {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    *rig.fake.system_prompt_override.lock().unwrap() = Some("first context after switch".into());
    fs::write(root.join("can-resume"), "").unwrap();
    fs::write(root.join("refuse-history"), "").unwrap();
    rig.hosts
        .prepare(&super::super::super::request("grok"))
        .await
        .unwrap();
    assert_eq!(prompts(root), 0);

    rig.hosts
        .switch_model(&target(), "new-model")
        .await
        .unwrap();
    release_turn(root);
    send_turn(&rig, TURN).await;
    let frames = outcome(&rig, TURN).await;
    host.stop(&target()).await.unwrap();
    assert!(frames.iter().any(|frame| frame["done"] == true));
    assert_eq!(launches(root).len(), 2);
    assert_eq!(prompts(root), 1);

    let requests = fs::read_to_string(root.join("provider-input.jsonl")).unwrap();
    assert_eq!(requests.matches("\"method\":\"session/new\"").count(), 2);
    assert!(requests.lines().any(|line| {
        line.contains("\"method\":\"session/new\"") && line.contains("\"model\":\"new-model\"")
    }));
    assert!(!requests.contains("\"method\":\"session/resume\""));
    assert!(!requests.contains("\"method\":\"session/load\""));
    assert_eq!(requests.matches("first context after switch").count(), 1);
}

#[tokio::test]
async fn switch_model_after_first_prompt_does_not_replace_refused_history() {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    fs::write(root.join("can-resume"), "").unwrap();
    fs::write(root.join("refuse-history"), "").unwrap();
    release_turn(root);
    send_turn(&rig, TURN).await;
    let frames = outcome(&rig, TURN).await;
    assert!(frames.iter().any(|frame| frame["done"] == true));
    assert_eq!(prompts(root), 1);

    assert!(
        rig.hosts
            .switch_model(&target(), "new-model")
            .await
            .is_err()
    );
    host.stop(&target()).await.unwrap();
    assert_eq!(launches(root).len(), 2);
    let requests = fs::read_to_string(root.join("provider-input.jsonl")).unwrap();
    assert_eq!(requests.matches("\"method\":\"session/new\"").count(), 1);
    assert_eq!(requests.matches("\"method\":\"session/resume\"").count(), 1);
    assert!(!requests.contains("\"method\":\"session/load\""));
}

#[tokio::test]
async fn failed_first_prompt_write_does_not_replace_refused_history() {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    fs::write(root.join("can-resume"), "").unwrap();
    fs::write(root.join("refuse-history"), "").unwrap();
    let interrupt = root.join("interrupt-prompt-write");
    fs::write(&interrupt, "").unwrap();
    let frame = json!({
        "type": "chat_message", "conversation_id": ID, "request_id": TURN,
        "content": "x".repeat(1024 * 1024), "provider": "grok"
    });
    rig.runtime
        .handle(&rig.connection, "chat_message", frame)
        .await
        .unwrap();
    let first = outcome(&rig, TURN).await;
    chat_error_text(&first, "CONNECTION_ERROR");
    assert_eq!(fs::read(root.join("prompt-write-byte")).unwrap(), b"{");
    assert_eq!(prompts(root), 0);
    fs::remove_file(interrupt).unwrap();

    release_turn(root);
    send_turn(&rig, "after-write-failed").await;
    let second = outcome(&rig, "after-write-failed").await;
    host.stop(&target()).await.unwrap();

    assert_eq!(launches(root).len(), 2);
    let requests = fs::read_to_string(root.join("provider-input.jsonl")).unwrap();
    assert_eq!(requests.matches("\"method\":\"session/new\"").count(), 1);
    assert_eq!(requests.matches("\"method\":\"session/resume\"").count(), 1);
    assert!(!requests.contains("\"method\":\"session/load\""));
    chat_error_text(&second, "INTERNAL_ERROR");
    assert_eq!(prompts(root), 0);
}

#[tokio::test]
async fn lost_provider_cannot_replace_completed_history_with_an_empty_session() {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    fs::write(root.join("can-resume"), "").unwrap();
    release_turn(root);
    send_turn(&rig, TURN).await;
    assert!(
        outcome(&rig, TURN)
            .await
            .iter()
            .any(|frame| frame["done"] == true)
    );
    lose_provider_during_turn(root, &rig).await;
    fs::remove_file(root.join("can-resume")).unwrap();

    send_turn(&rig, "history-unavailable").await;
    let frames = outcome(&rig, "history-unavailable").await;
    host.stop(&target()).await.unwrap();
    chat_error_text(&frames, "INTERNAL_ERROR");
    let requests = fs::read_to_string(root.join("provider-input.jsonl")).unwrap();
    assert_eq!(launches(root).len(), 2);
    assert_eq!(requests.matches("\"method\":\"session/new\"").count(), 1);
    assert_eq!(prompts(root), 2);
}

#[tokio::test]
async fn provider_death_after_first_dispatch_cannot_replace_history() {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    release_turn(root);
    lose_provider_during_turn(root, &rig).await;
    assert_eq!(prompts(root), 1);

    send_turn(&rig, "history-unavailable").await;
    let frames = outcome(&rig, "history-unavailable").await;
    host.stop(&target()).await.unwrap();
    chat_error_text(&frames, "INTERNAL_ERROR");
    let requests = fs::read_to_string(root.join("provider-input.jsonl")).unwrap();
    assert_eq!(launches(root).len(), 2);
    assert_eq!(requests.matches("\"method\":\"session/new\"").count(), 1);
    assert_eq!(prompts(root), 1);
}

#[tokio::test]
async fn lifecycle_rpc_refusal_allows_a_new_turn_after_confirmed_stop() {
    for method in ["session/close", "session/delete"] {
        let (workspace, rig, host, _) = fixture(false);
        let root = &workspace.0;
        fs::write(root.join("can-resume"), "").unwrap();
        release_turn(root);
        send_turn(&rig, TURN).await;
        assert!(
            outcome(&rig, TURN)
                .await
                .iter()
                .any(|frame| frame["done"] == true)
        );
        let identity = target();
        let lease = host.reserve_lifecycle(&identity.session_id).unwrap();
        let result = host
            .operate(
                identity,
                host.config.options(root, None),
                host.config.callbacks(0, 0),
                async { Ok(()) },
                method,
                json!({"sessionId":"local-acp"}),
            )
            .await;
        assert!(matches!(result, Err(LifecycleError::Internal)));
        drop(lease);
        let requests = fs::read_to_string(root.join("provider-input.jsonl")).unwrap();
        assert!(requests.contains(&format!("\"method\":\"{method}\"")));
        assert_eq!(launches(root).len(), 2);

        send_turn(&rig, "after-lifecycle-refusal").await;
        let next = outcome(&rig, "after-lifecycle-refusal").await;
        host.stop(&target()).await.unwrap();
        assert!(next.iter().any(|frame| frame["done"] == true));
        assert_eq!(launches(root).len(), 3);
        assert_eq!(prompts(root), 2);
    }
}

#[tokio::test]
async fn unconfirmed_lifecycle_peer_blocks_chat_with_a_different_conversation_id() {
    for cached in [false, true] {
        let (workspace, rig, host, _) = fixture(false);
        let root = &workspace.0;
        fs::write(root.join("can-resume"), "").unwrap();
        release_turn(root);
        if cached {
            send_turn(&rig, TURN).await;
            assert!(
                outcome(&rig, TURN)
                    .await
                    .iter()
                    .any(|frame| frame["done"] == true)
            );
        }
        let mut identity = target();
        identity.conversation_id.clear();
        let lease = host.reserve_lifecycle(&identity.session_id).unwrap();
        host.fail_operation_stops(2);
        let operation = host
            .operate(
                identity,
                host.config.options(root, None),
                host.config.callbacks(0, 0),
                async { Ok(()) },
                "session/close",
                json!({"sessionId":"local-acp"}),
            )
            .await;
        drop(lease);
        assert!(matches!(operation, Err(LifecycleError::Internal)));
        let starts = usize::from(cached) + 1;
        assert_eq!(launches(root).len(), starts);

        send_turn(&rig, "operation-unconfirmed").await;
        let refused = outcome(&rig, "operation-unconfirmed").await;
        chat_error_text(&refused, "INTERNAL_ERROR");
        assert_eq!(launches(root).len(), starts);

        send_turn(&rig, "operation-confirmed").await;
        let next = outcome(&rig, "operation-confirmed").await;
        host.stop(&target()).await.unwrap();
        assert!(next.iter().any(|frame| frame["done"] == true));
        assert_eq!(launches(root).len(), starts + 1);
    }
}

#[tokio::test]
async fn unconfirmed_lifecycle_peer_of_another_session_does_not_block_chat() {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    release_turn(root);
    let mut foreign = target();
    foreign.conversation_id.clear();
    foreign.session_id = uuid::Uuid::new_v4().to_string();
    let lease = host.reserve_lifecycle(&foreign.session_id).unwrap();
    host.fail_operation_stops(2);
    let args = json!({"sessionId":"other-provider-session"});
    let result = host
        .operate(
            foreign.clone(),
            host.config.options(root, None),
            host.config.callbacks(0, 0),
            async { Ok(()) },
            "session/close",
            args.clone(),
        )
        .await;
    assert!(matches!(result, Err(LifecycleError::Internal)));
    drop(lease);

    send_turn(&rig, TURN).await;
    let frames = outcome(&rig, TURN).await;
    host.stop(&target()).await.unwrap();
    assert!(frames.iter().any(|frame| frame["done"] == true));
    assert_eq!(launches(root).len(), 2);
    host.fail_operation_stops(0);
    let _lease = host.reserve_lifecycle(&foreign.session_id).unwrap();
    let _ = host
        .operate(
            foreign,
            host.config.options(root, None),
            host.config.callbacks(0, 0),
            async { Ok(()) },
            "session/close",
            args,
        )
        .await;
}

#[tokio::test]
async fn unconfirmed_lifecycle_peer_blocks_switch_and_retry_until_confirmed() {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    fs::write(root.join("resume-only"), "").unwrap();
    release_turn(root);
    send_turn(&rig, TURN).await;
    assert!(
        outcome(&rig, TURN)
            .await
            .iter()
            .any(|frame| frame["done"] == true)
    );

    let mut identity = target();
    identity.conversation_id.clear();
    let lease = host.reserve_lifecycle(&identity.session_id).unwrap();
    host.fail_operation_stops(3);
    let operate = |identity| {
        host.operate(
            identity,
            host.config.options(root, None),
            host.config.callbacks(0, 0),
            async { Ok(()) },
            "session/close",
            json!({"sessionId":"local-acp"}),
        )
    };
    assert!(matches!(
        operate(identity).await,
        Err(LifecycleError::Internal)
    ));
    drop(lease);
    assert_eq!(launches(root).len(), 2);

    assert!(
        rig.hosts
            .switch_model(&target(), "new-model")
            .await
            .is_err()
    );
    assert_eq!(rig.hosts.live_model(&target()).as_deref(), Some("old"));
    assert_eq!(launches(root).len(), 2);

    let identity = target();
    let lease = host.reserve_lifecycle(&identity.session_id).unwrap();
    assert!(matches!(
        operate(identity).await,
        Err(LifecycleError::Internal)
    ));
    drop(lease);
    assert_eq!(launches(root).len(), 2);

    rig.hosts
        .switch_model(&target(), "new-model")
        .await
        .unwrap();
    host.stop(&target()).await.unwrap();
    assert_eq!(
        rig.hosts.live_model(&target()).as_deref(),
        Some("new-model")
    );
    let starts = launches(root);
    assert_eq!(starts.len(), 3);
    assert!(starts[2].contains("--model new-model"));
}

#[tokio::test]
async fn switch_model_without_resume_or_load_keeps_old_peer() {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    release_turn(root);
    send_turn(&rig, TURN).await;
    assert!(
        outcome(&rig, TURN)
            .await
            .iter()
            .any(|frame| frame["done"] == true)
    );

    let switched = host.switch_model(&target(), "new-model").await;
    send_turn(&rig, "after-refused-switch").await;
    let next = outcome(&rig, "after-refused-switch").await;
    host.stop(&target()).await.unwrap();
    assert!(switched.is_err());
    assert!(next.iter().any(|frame| frame["done"] == true));
    assert_eq!(launches(root).len(), 1);
    assert_eq!(prompts(root), 2);
}

#[tokio::test]
async fn change_effort_without_resume_or_load_keeps_old_peer() -> anyhow::Result<()> {
    let (_database, pool) = storage::fixture().await?.expect("isolated chat database");
    let pool = Arc::new(pool);
    let (workspace, mut rig, host, _) = fixture(false);
    let root = &workspace.0;
    let mut identity = target();
    let project = Uuid::parse_str(&identity.project_id)?;
    let session = pool
        .transaction(None, async |tx| {
            register_web_chat_in(
                tx,
                WebChatRegistration {
                    machine_id: Uuid::parse_str("fa891f34-4c7d-40e9-9257-ba4a0f340dea").unwrap(),
                    project_id: project,
                    source: "grok",
                    model: Some("old"),
                    is_local: true,
                    sandbox_policy_hash: "fixture-policy",
                },
            )
            .await
        })
        .await?;
    let read_chat = async || {
        let row = pool
            .transaction(None, async |tx| chat_rows::read(tx, session, project).await)
            .await?
            .expect("registered Grok web chat");
        Ok::<_, anyhow::Error>(row)
    };
    let registered = read_chat().await?;
    assert_eq!(registered.source, "grok");
    assert_eq!(registered.reasoning_effort, None);
    identity.session_id = session.to_string();
    *rig.fake.row.lock().unwrap() = Some(identity.clone());
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    release_turn(root);

    let send_effort = async |request_id: &str, effort: &str| {
        rig.runtime
            .handle(
                &rig.connection,
                "chat_message",
                json!({
                    "type": "chat_message", "conversation_id": ID, "request_id": request_id,
                    "content": request_id, "provider": "grok", "reasoning_effort": effort,
                }),
            )
            .await
            .unwrap();
        outcome(&rig, request_id).await
    };
    let first = send_effort(TURN, "high").await;
    assert!(first.iter().any(|frame| frame["done"] == true), "{first:?}");
    assert_eq!(read_chat().await?.reasoning_effort.as_deref(), Some("high"));
    let initial_launches = launches(root);
    assert_eq!(initial_launches.len(), 1);
    assert!(initial_launches[0].contains("--reasoning-effort high"));

    let refused = send_effort("effort-change", "low").await;
    assert!(
        refused.iter().any(|frame| frame["type"] == "chat_error"),
        "{refused:?}"
    );
    let after_refusal = read_chat().await?.reasoning_effort;
    let next = send_effort("after-effort-refusal", "high").await;
    host.stop(&identity).await.unwrap();

    assert_eq!(after_refusal.as_deref(), Some("high"));
    assert_eq!(
        launches(root),
        initial_launches,
        "effort refusal retired the original peer"
    );
    assert!(next.iter().any(|frame| frame["done"] == true), "{next:?}");
    assert_eq!(prompts(root), 2);
    assert_eq!(read_chat().await?.reasoning_effort.as_deref(), Some("high"));
    Ok(())
}

#[tokio::test]
async fn change_effort_after_the_acp_peer_is_gone_relaunches_with_history() {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    fs::write(root.join("resume-only"), "").unwrap();
    release_turn(root);
    send_turn(&rig, TURN).await;
    let first = outcome(&rig, TURN).await;
    assert!(first.iter().any(|frame| frame["done"] == true), "{first:?}");
    assert_eq!(launches(root).len(), 1);
    assert!(matches!(
        host.stop(&target()).await.unwrap(),
        StopOutcome::Stopped
    ));
    assert!(matches!(
        host.stop(&target()).await.unwrap(),
        StopOutcome::AlreadyGone
    ));
    *rig.fake.launch_resume_id.lock().unwrap() = Some("local-acp".into());

    let request = "effort-change-after-stop";
    rig.runtime
        .handle(
            &rig.connection,
            "chat_message",
            json!({
                "type": "chat_message", "conversation_id": ID, "request_id": request,
                "content": "send once", "provider": "grok", "reasoning_effort": "low",
            }),
        )
        .await
        .unwrap();
    let next = outcome(&rig, request).await;
    host.stop(&target()).await.unwrap();
    assert!(next.iter().any(|frame| frame["done"] == true), "{next:?}");
    let starts = launches(root);
    assert_eq!(starts.len(), 2);
    assert!(starts[1].contains("--reasoning-effort low"));
    let requests = fs::read_to_string(root.join("provider-input.jsonl")).unwrap();
    assert_eq!(requests.matches("\"method\":\"session/new\"").count(), 1);
    assert_eq!(requests.matches("\"method\":\"session/resume\"").count(), 1);
    assert_eq!(prompts(root), 2);
}

#[tokio::test]
async fn switch_model_on_resume_only_provider_reuses_history() {
    let frames = switch_model_reuses_history(false).await;
    assert!(frames.iter().any(|frame| frame["done"] == true));
}

#[tokio::test]
async fn switch_model_reuses_history_after_provider_loss() {
    let frames = switch_model_reuses_history(true).await;
    assert!(frames.iter().any(|frame| frame["done"] == true));
}

async fn switch_model_reuses_history(lose_provider: bool) -> Vec<Value> {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    fs::write(root.join("resume-only"), "").unwrap();
    release_turn(root);
    send_turn(&rig, TURN).await;
    assert!(
        outcome(&rig, TURN)
            .await
            .iter()
            .any(|frame| frame["done"] == true)
    );

    if lose_provider {
        lose_provider_during_turn(root, &rig).await;
    }
    rig.hosts
        .switch_model(&target(), "new-model")
        .await
        .unwrap();
    assert_eq!(launches(root).len(), 2);
    send_turn(&rig, "after-switch").await;
    let next = outcome(&rig, "after-switch").await;
    host.stop(&target()).await.unwrap();
    let starts = launches(root);
    assert_eq!(starts.len(), 2);
    assert!(starts[1].contains("--model new-model"));
    let requests = fs::read_to_string(root.join("provider-input.jsonl")).unwrap();
    assert_eq!(requests.matches("\"method\":\"session/new\"").count(), 1);
    assert!(requests.contains("\"method\":\"session/resume\""));
    assert!(requests.contains("\"model\":\"new-model\""));
    next
}

#[tokio::test]
async fn switch_model_refuses_replacement_that_cannot_attach_and_keeps_old_model() {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    fs::write(root.join("resume-only"), "").unwrap();
    release_turn(root);
    send_turn(&rig, TURN).await;
    assert!(
        outcome(&rig, TURN)
            .await
            .iter()
            .any(|frame| frame["done"] == true)
    );

    fs::remove_file(root.join("resume-only")).unwrap();
    assert!(
        rig.hosts
            .switch_model(&target(), "new-model")
            .await
            .is_err()
    );
    assert_eq!(launches(root).len(), 2);
    assert_eq!(prompts(root), 1);
    let requests = fs::read_to_string(root.join("provider-input.jsonl")).unwrap();
    assert_eq!(requests.matches("\"method\":\"session/new\"").count(), 1);

    fs::write(root.join("resume-only"), "").unwrap();
    send_turn(&rig, "old-model").await;
    let next = outcome(&rig, "old-model").await;
    host.stop(&target()).await.unwrap();
    assert!(next.iter().any(|frame| frame["done"] == true));
    let starts = launches(root);
    assert_eq!(starts.len(), 3);
    assert!(starts[2].contains("--model old"));
    assert_eq!(prompts(root), 2);
}

#[tokio::test]
async fn stop_waits_for_the_relaunch_to_be_owned_and_reaped() {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    fs::write(root.join("can-resume"), "").unwrap();
    release_turn(root);
    send_turn(&rig, TURN).await;
    assert!(
        outcome(&rig, TURN)
            .await
            .iter()
            .any(|frame| frame["done"] == true)
    );
    lose_provider_during_turn(root, &rig).await;

    fs::write(root.join("hold-initialize"), "").unwrap();
    send_turn(&rig, "relaunch").await;
    let marker = root.join("initializing");
    let pid = wait_for_record_within(&marker, Duration::from_secs(12)).await;
    let stop_frame = json!({"type":"stop_chat","conversation_id":ID,"request_id":"stop"});
    let mut stop = std::pin::pin!(rig.runtime.handle(&rig.connection, "stop_chat", stop_frame));
    let still_waiting = timeout(Duration::from_millis(150), &mut stop)
        .await
        .is_err();
    fs::write(root.join("release-initialize"), "").unwrap();
    if still_waiting {
        timeout(Duration::from_secs(6), stop)
            .await
            .unwrap()
            .unwrap();
    }
    assert!(
        still_waiting,
        "stop returned while the replacement was still initializing"
    );
    let exits = fs::read_to_string(root.join("exits")).unwrap();
    assert!(exits.lines().any(|exit| exit == pid.trim()));
    let launches = launches(root);
    assert_eq!(launches.len(), 2);
    assert!(launches[1].contains("--model old"));
    assert_eq!(prompts(root), 2);
    host.stop(&target()).await.unwrap();
}

#[tokio::test]
async fn stop_joins_a_cancelled_model_switch_and_reaps_the_replacement() {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    fs::write(root.join("can-resume"), "").unwrap();
    release_turn(root);
    send_turn(&rig, TURN).await;
    assert!(
        outcome(&rig, TURN)
            .await
            .iter()
            .any(|frame| frame["done"] == true)
    );

    fs::write(root.join("hold-initialize"), "").unwrap();
    let hosts = rig.hosts.clone();
    let switch = tokio::spawn(async move { hosts.switch_model(&target(), "new-model").await });
    let pid = wait_for_record_within(&root.join("initializing"), Duration::from_secs(12)).await;
    switch.abort();
    assert!(switch.await.unwrap_err().is_cancelled());
    let identity = target();
    let mut stop = host.stop(&identity);
    let waited = timeout(Duration::from_millis(150), &mut stop)
        .await
        .is_err();
    fs::write(root.join("release-initialize"), "").unwrap();
    if waited {
        timeout(Duration::from_secs(6), stop)
            .await
            .unwrap()
            .unwrap();
    }
    assert!(waited);
    let exits = fs::read_to_string(root.join("exits")).unwrap();
    assert!(exits.lines().any(|exit| exit == pid.trim()));
    assert_eq!(launches(root).len(), 2);
    assert_eq!(prompts(root), 1);
}

#[tokio::test]
async fn next_turn_retires_cancelled_switch_and_resumes_with_old_model() {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    fs::write(root.join("resume-only"), "").unwrap();
    release_turn(root);
    send_turn(&rig, TURN).await;
    assert!(
        outcome(&rig, TURN)
            .await
            .iter()
            .any(|frame| frame["done"] == true)
    );

    fs::write(root.join("hold-initialize"), "").unwrap();
    let hosts = rig.hosts.clone();
    let switch = tokio::spawn(async move { hosts.switch_model(&target(), "new-model").await });
    let pid = wait_for_record_within(&root.join("initializing"), Duration::from_secs(12)).await;
    switch.abort();
    assert!(switch.await.unwrap_err().is_cancelled());
    fs::write(root.join("release-initialize"), "").unwrap();

    send_turn(&rig, "after-cancelled-switch").await;
    let frames = outcome(&rig, "after-cancelled-switch").await;
    host.stop(&target()).await.unwrap();
    assert!(frames.iter().any(|frame| frame["done"] == true));
    assert_eq!(rig.hosts.live_model(&target()).as_deref(), Some("old"));
    let starts = launches(root);
    assert_eq!(starts.len(), 3);
    assert!(starts[1].contains("--model new-model"));
    assert!(starts[2].contains("--model old"));
    let exits = fs::read_to_string(root.join("exits")).unwrap();
    assert!(exits.lines().any(|exit| exit == pid.trim()));
    let requests = fs::read_to_string(root.join("provider-input.jsonl")).unwrap();
    assert_eq!(requests.matches("\"method\":\"session/new\"").count(), 1);
    assert_eq!(requests.matches("\"method\":\"session/resume\"").count(), 2);
    assert_eq!(prompts(root), 2);
}

#[tokio::test]
async fn handshake_refusal_with_confirmed_stop_allows_one_fresh_start() {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    fs::write(root.join("fail-initialize"), "").unwrap();
    send_turn(&rig, TURN).await;
    let first = outcome(&rig, TURN).await;
    chat_error_text(&first, "INTERNAL_ERROR");
    assert_eq!(launches(root).len(), 1);
    assert_eq!(prompts(root), 0);
    let first_exit = fs::read_to_string(root.join("exits"));
    assert!(
        first_exit.is_ok(),
        "the old peer exits before the next start"
    );

    fs::remove_file(root.join("fail-initialize")).unwrap();
    release_turn(root);
    send_turn(&rig, "after-handshake-refusal").await;
    let next = outcome(&rig, "after-handshake-refusal").await;
    host.stop(&target()).await.unwrap();
    assert!(next.iter().any(|frame| frame["done"] == true));
    assert_eq!(launches(root).len(), 2);
    assert_eq!(prompts(root), 1);
}

#[tokio::test]
async fn unconfirmed_handshake_stop_keeps_the_provider_slot() {
    let (workspace, rig, _host, _) = fixture(false);
    let root = &workspace.0;
    fs::write(root.join("fail-initialize"), "").unwrap();
    fs::write(root.join("lose-watchdog"), "").unwrap();
    send_turn(&rig, TURN).await;
    let first = outcome(&rig, TURN).await;
    chat_error_text(&first, "INTERNAL_ERROR");
    assert_eq!(launches(root).len(), 1);

    fs::remove_file(root.join("fail-initialize")).unwrap();
    release_turn(root);
    send_turn(&rig, "after-unconfirmed-handshake").await;
    let next = outcome(&rig, "after-unconfirmed-handshake").await;
    chat_error_text(&next, "INTERNAL_ERROR");
    assert_eq!(launches(root).len(), 1);
    assert_eq!(prompts(root), 0);
}

#[tokio::test]
async fn unconfirmed_attach_stop_blocks_start_switch_and_delete_until_confirmation() {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    fs::write(root.join("fail-attach"), "").unwrap();
    host.stop_failures.store(4, Ordering::SeqCst);
    send_turn(&rig, TURN).await;
    let first = outcome(&rig, TURN).await;
    chat_error_text(&first, "INTERNAL_ERROR");
    assert_eq!(launches(root).len(), 1);

    fs::remove_file(root.join("fail-attach")).unwrap();
    release_turn(root);
    send_turn(&rig, "while-stopping").await;
    let refused = outcome(&rig, "while-stopping").await;
    chat_error_text(&refused, "INTERNAL_ERROR");
    assert_eq!(host.stop_failures.load(Ordering::SeqCst), 2);
    assert_eq!(launches(root).len(), 1);

    let identity = target();
    assert!(host.switch_model(&identity, "new-model").await.is_err());
    assert_eq!(host.stop_failures.load(Ordering::SeqCst), 1);
    let lease = host.reserve_lifecycle(&identity.session_id).unwrap();
    let result = host
        .operate(
            identity,
            host.config.options(root, None),
            host.config.callbacks(0, 0),
            async { Ok(()) },
            "session/delete",
            json!({"sessionId":"local-acp"}),
        )
        .await;
    drop(lease);
    assert!(matches!(result, Err(LifecycleError::Internal)));
    assert_eq!(host.stop_failures.load(Ordering::SeqCst), 0);
    assert_eq!(launches(root).len(), 1);
    assert_eq!(prompts(root), 0);

    send_turn(&rig, "after-confirmation").await;
    let next = outcome(&rig, "after-confirmation").await;
    host.stop(&target()).await.unwrap();
    assert!(next.iter().any(|frame| frame["done"] == true));
    assert_eq!(launches(root).len(), 2);
    assert_eq!(prompts(root), 1);
}
