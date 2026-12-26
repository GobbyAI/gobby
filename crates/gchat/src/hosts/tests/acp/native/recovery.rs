use super::{
    Duration, ID, Ordering, Path, ProviderHost, Rig, TURN, Value, fixture, fs, json, send_turn,
    target,
};
use crate::acp_lifecycle::LifecycleError;
use gobby_core::family::websocket::WsClaimPort;
use tokio::time::timeout;

async fn outcome(rig: &Rig, request_id: &str) -> Vec<Value> {
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| {
        frame["request_id"] == request_id && (frame["type"] == "error" || frame["done"] == true)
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

#[tokio::test]
async fn provider_death_does_not_replay_and_next_turn_launches() {
    let (workspace, rig, host, port) = fixture(false);
    let root = &workspace.0;
    fs::write(root.join("can-resume"), "").unwrap();
    fs::write(root.join("die-after-prompt"), "").unwrap();
    send_turn(&rig, TURN).await;
    release_turn(root);
    let first = outcome(&rig, TURN).await;
    assert!(first.iter().any(|frame| frame["type"] == "error"));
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
    assert!(first.iter().any(|frame| frame["type"] == "error"));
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
    assert_eq!(requests.matches("fresh session context").count(), 2);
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
async fn switch_model_on_resume_only_provider_reuses_history() {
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

    host.switch_model(&target(), "new-model").await.unwrap();
    send_turn(&rig, "after-switch").await;
    let next = outcome(&rig, "after-switch").await;
    host.stop(&target()).await.unwrap();
    assert!(next.iter().any(|frame| frame["done"] == true));
    let starts = launches(root);
    assert_eq!(starts.len(), 2);
    assert!(starts[1].contains("--model new-model"));
    let requests = fs::read_to_string(root.join("provider-input.jsonl")).unwrap();
    assert_eq!(requests.matches("\"method\":\"session/new\"").count(), 1);
    assert!(requests.contains("\"method\":\"session/resume\""));
    assert!(requests.contains("\"model\":\"new-model\""));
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

    host.switch_model(&target(), "new-model").await.unwrap();
    fs::remove_file(root.join("resume-only")).unwrap();
    send_turn(&rig, "capabilities-lost").await;
    let refused = outcome(&rig, "capabilities-lost").await;
    assert!(refused.iter().any(|frame| frame["type"] == "error"));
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
    host.switch_model(&target(), "new-model").await.unwrap();

    fs::write(root.join("hold-initialize"), "").unwrap();
    send_turn(&rig, "relaunch").await;
    let marker = root.join("initializing");
    timeout(Duration::from_secs(4), async {
        while !marker.is_file() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("replacement initializes");
    let pid = fs::read_to_string(marker).unwrap();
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
    assert!(launches[1].contains("--model new-model"));
    assert_eq!(prompts(root), 1);
}

#[tokio::test]
async fn handshake_refusal_with_confirmed_stop_allows_one_fresh_start() {
    let (workspace, rig, host, _) = fixture(false);
    let root = &workspace.0;
    fs::write(root.join("fail-initialize"), "").unwrap();
    send_turn(&rig, TURN).await;
    let first = outcome(&rig, TURN).await;
    assert!(first.iter().any(|frame| frame["type"] == "error"));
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
    assert!(first.iter().any(|frame| frame["type"] == "error"));
    assert_eq!(launches(root).len(), 1);

    fs::remove_file(root.join("fail-initialize")).unwrap();
    release_turn(root);
    send_turn(&rig, "after-unconfirmed-handshake").await;
    let next = outcome(&rig, "after-unconfirmed-handshake").await;
    assert!(next.iter().any(|frame| frame["type"] == "error"));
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
    assert!(first.iter().any(|frame| frame["type"] == "error"));
    assert_eq!(launches(root).len(), 1);

    fs::remove_file(root.join("fail-attach")).unwrap();
    release_turn(root);
    send_turn(&rig, "while-stopping").await;
    let refused = outcome(&rig, "while-stopping").await;
    assert!(refused.iter().any(|frame| frame["type"] == "error"));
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
