use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use uuid::Uuid;

use super::super::acp::{
    permission_callback,
    tests::{Scratch, permission_exchanges, replacing_port},
};
use super::{Rig, TURN, request, target};
use crate::turn_hooks::TurnHooks;
use crate::turn_output::TurnNotifications;
use crate::ws_decisions::{ChatDecision, DecisionOutcome, ToolDecision};
use crate::ws_heartbeat::ChatState;

const CALL: &str = "read-1";
const PERMISSION_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Clone, Copy)]
enum Interaction {
    Confirm,
    Always,
    Reject,
    PolicyChanged,
    Replaced,
    NoAnswer,
}

fn tool_decision(decision: ToolDecision) -> ChatDecision<'static> {
    ChatDecision::Tool {
        tool_call_id: CALL,
        decision,
    }
}

async fn approval_exchange(interaction: Interaction) -> Vec<Value> {
    let rig = Rig::new();
    let callbacks = rig.start().await;
    let request = request("grok");
    let port = matches!(interaction, Interaction::Replaced).then(replacing_port);
    let hooks = TurnHooks::new(
        Arc::new(Mutex::new(ChatState::default())),
        rig.hosts.clone(),
        port,
        target(),
        "grok".into(),
        Arc::new(Mutex::default()),
        TurnNotifications::new(rig.output.clone(), &request, "fixture-message".into()),
    );
    let callback = permission_callback(hooks, Some(callbacks), TURN.into());
    let changed_project =
        Scratch(std::env::temp_dir().join(format!("acp-policy-{}", Uuid::new_v4())));
    let decision = async {
        if matches!(interaction, Interaction::Replaced) {
            return;
        }
        let mut frames = Vec::new();
        rig.receive_frames(&mut frames, |frame| frame["status"] == "pending_approval")
            .await
            .expect("real approval is pending");
        let mut prompts = frames
            .iter()
            .filter(|frame| frame["status"] == "pending_approval");
        let pending = prompts.next().expect("pending approval frame");
        assert!(prompts.next().is_none(), "one approval for the first call");
        assert_eq!(pending["tool_call_id"], CALL);
        assert_eq!(pending["arguments"], json!({"path":"original.txt"}));
        if matches!(interaction, Interaction::NoAnswer) {
            return;
        }
        if matches!(interaction, Interaction::PolicyChanged) {
            let config = changed_project.0.join(".gobby");
            fs::create_dir_all(&config).expect("create isolated project metadata directory");
            fs::write(config.join("project.json"), "invalid project metadata")
                .expect("make the changed policy unreadable");
            let session = rig.hosts.session(&target()).expect("live fixture host");
            session.state().root = Some(changed_project.0.clone());
        }
        let decision = match interaction {
            Interaction::Reject => ToolDecision::Reject,
            Interaction::Always => ToolDecision::ApproveAlways,
            _ => ToolDecision::Approve,
        };
        assert_eq!(
            rig.decide(&target(), tool_decision(decision)).await,
            DecisionOutcome::Quiet
        );
    };
    let after_first = async {
        assert!(rig.pending().await.is_none(), "approval must have retired");
        if matches!(interaction, Interaction::Always) {
            let calls = rig.fake.calls();
            assert_eq!(
                calls
                    .iter()
                    .filter(|call| *call == "persist tool:Read")
                    .count(),
                1
            );
            assert!(calls.iter().any(|call| call == "persisted"));
        }
        assert_eq!(
            rig.decide(&target(), tool_decision(ToolDecision::Approve))
                .await,
            DecisionOutcome::NotPending
        );
    };
    let count = if matches!(interaction, Interaction::Always) {
        2
    } else {
        1
    };
    let (outcomes, ()) = tokio::join!(
        permission_exchanges(callback, true, PERMISSION_TIMEOUT, count, after_first),
        decision
    );
    assert!(
        rig.pending().await.is_none(),
        "a late answer must not recreate approval"
    );
    rig.fake.finish.notify_one();
    let mut remaining_frames = Vec::new();
    rig.receive_frames(&mut remaining_frames, |frame| frame["done"] == true)
        .await
        .expect("fixture turn finishes");
    assert!(
        remaining_frames
            .iter()
            .all(|frame| frame["status"] != "pending_approval"),
        "no additional approval requested: {remaining_frames:?}"
    );
    outcomes
}

#[tokio::test]
async fn confirmed_unchanged_call_selects_one_permission() {
    let outcomes = approval_exchange(Interaction::Confirm).await;
    assert_eq!(outcomes, [json!({"outcome":"selected","optionId":"once"})]);
}

#[tokio::test]
async fn approve_always_persists_without_selecting_always_on_the_wire() {
    let outcomes = approval_exchange(Interaction::Always).await;
    let once = json!({"outcome":"selected","optionId":"once"});
    assert_eq!(outcomes, [once.clone(), once]);
}

#[tokio::test]
async fn rejected_call_cancels_one_permission() {
    let outcomes = approval_exchange(Interaction::Reject).await;
    assert_eq!(outcomes, [json!({"outcome":"cancelled"})]);
}

#[tokio::test]
async fn authority_changed_while_waiting_cancels_one_permission() {
    let outcomes = approval_exchange(Interaction::PolicyChanged).await;
    assert_eq!(outcomes, [json!({"outcome":"cancelled"})]);
}

#[tokio::test]
async fn replacement_cancels_one_permission_without_a_user_prompt() {
    let outcomes = approval_exchange(Interaction::Replaced).await;
    assert_eq!(outcomes, [json!({"outcome":"cancelled"})]);
}

#[tokio::test]
async fn unanswered_call_cancels_once_and_ignores_late_confirmation() {
    let outcomes = approval_exchange(Interaction::NoAnswer).await;
    assert_eq!(outcomes, [json!({"outcome":"cancelled"})]);
}
