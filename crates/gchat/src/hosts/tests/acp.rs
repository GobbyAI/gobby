use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gobby_core::acp::{PreToolCallback, PreToolDecision};
use serde_json::{Value, json};
use uuid::Uuid;

use super::super::acp::{
    permission_reply,
    tests::{Scratch, permission_exchange, replacing_port},
};
use super::{Rig, TURN, request, target};
use crate::turn_hooks::{ToolCall, ToolGate, ToolInput, ToolRefusal, TurnHooks};
use crate::turn_output::TurnNotifications;
use crate::ws_decisions::{ChatDecision, DecisionOutcome, ToolDecision};
use crate::ws_heartbeat::ChatState;

const CALL: &str = "read-1";
const PERMISSION_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Clone, Copy)]
enum Interaction {
    Confirm,
    Reject,
    PolicyChanged,
    Replaced,
    NoAnswer,
}

#[derive(Debug, PartialEq, Eq)]
enum Settlement {
    Unchanged,
    Replaced,
    Refused,
    PolicyChanged,
}

fn tool_decision(decision: ToolDecision) -> ChatDecision<'static> {
    ChatDecision::Tool {
        tool_call_id: CALL,
        decision,
    }
}

async fn approval_exchange(interaction: Interaction) -> (Value, Option<Settlement>) {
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
    let observed = Arc::new(Mutex::new(None));
    let seen = observed.clone();
    let callback: PreToolCallback = Arc::new(move |permission| {
        assert_eq!(permission.tool_use_id.as_deref(), Some(CALL));
        assert_eq!(permission.tool_input, json!({"path":"original.txt"}));
        let hooks = hooks.clone();
        let seen = seen.clone();
        let callbacks = callbacks.clone();
        Box::pin(async move {
            let original = permission.tool_input.as_object().unwrap().clone();
            let gate = hooks
                .before_tool(ToolCall {
                    name: permission.tool_name.clone(),
                    input: permission.tool_input,
                    tool_use_id: permission.tool_use_id,
                })
                .await;
            let ToolGate::Ask(ask) = gate.gate else {
                panic!(
                    "the tool must enter the shared approval path: {:?}",
                    gate.gate
                );
            };
            let deny = PreToolDecision::Deny { reason: None };
            let (settlement, reply) = match callbacks
                .approval_without_call(TURN, CALL, &permission.tool_name, original)
                .await
            {
                Ok(()) => match ask.confirm().await {
                    Ok(input @ ToolInput::Unchanged(_)) => {
                        (Settlement::Unchanged, permission_reply(input))
                    }
                    Ok(input @ ToolInput::Replaced(_)) => {
                        (Settlement::Replaced, permission_reply(input))
                    }
                    Err(ToolRefusal::Metadata) => (Settlement::PolicyChanged, deny),
                    Err(refusal) => panic!("unexpected confirmation refusal: {refusal:?}"),
                },
                Err(ToolRefusal::Stopped) => (Settlement::Refused, deny),
                Err(refusal) => panic!("unexpected approval refusal: {refusal:?}"),
            };
            assert!(seen.lock().unwrap().replace(settlement).is_none());
            Ok(Some(reply))
        })
    });
    let changed_project =
        Scratch(std::env::temp_dir().join(format!("acp-policy-{}", Uuid::new_v4())));
    let decision = async {
        let mut frames = Vec::new();
        rig.receive_frames(&mut frames, |frame| frame["status"] == "pending_approval")
            .await
            .expect("real approval is pending");
        let pending = frames
            .iter()
            .find(|frame| frame["status"] == "pending_approval")
            .expect("pending approval frame");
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
        let decision = if matches!(interaction, Interaction::Reject) {
            ToolDecision::Reject
        } else {
            ToolDecision::Approve
        };
        assert_eq!(
            rig.decide(&target(), tool_decision(decision)).await,
            DecisionOutcome::Quiet
        );
    };
    let (outcome, ()) = tokio::join!(
        permission_exchange(callback, true, PERMISSION_TIMEOUT),
        decision
    );
    assert!(rig.pending().await.is_none(), "approval must have retired");
    assert_eq!(
        rig.decide(&target(), tool_decision(ToolDecision::Approve))
            .await,
        DecisionOutcome::NotPending
    );
    assert!(
        rig.pending().await.is_none(),
        "a late answer must not recreate approval"
    );
    rig.fake.finish.notify_one();
    rig.receive_frames(&mut Vec::new(), |frame| frame["done"] == true)
        .await
        .expect("fixture turn finishes");
    let settled = observed.lock().unwrap().take();
    (outcome, settled)
}

#[tokio::test]
async fn confirmed_unchanged_call_selects_one_permission() {
    let (outcome, settlement) = approval_exchange(Interaction::Confirm).await;
    assert_eq!(settlement, Some(Settlement::Unchanged));
    assert_eq!(outcome, json!({"outcome":"selected","optionId":"once"}));
}

#[tokio::test]
async fn rejected_call_cancels_one_permission() {
    let (outcome, settlement) = approval_exchange(Interaction::Reject).await;
    assert_eq!(settlement, Some(Settlement::Refused));
    assert_eq!(outcome, json!({"outcome":"cancelled"}));
}

#[tokio::test]
async fn authority_changed_while_waiting_cancels_one_permission() {
    let (outcome, settlement) = approval_exchange(Interaction::PolicyChanged).await;
    assert_eq!(settlement, Some(Settlement::PolicyChanged));
    assert_eq!(outcome, json!({"outcome":"cancelled"}));
}

#[tokio::test]
async fn approved_replacement_cancels_one_permission() {
    let (outcome, settlement) = approval_exchange(Interaction::Replaced).await;
    assert_eq!(settlement, Some(Settlement::Replaced));
    assert_eq!(outcome, json!({"outcome":"cancelled"}));
}

#[tokio::test]
async fn unanswered_call_cancels_once_and_ignores_late_confirmation() {
    let (outcome, settlement) = approval_exchange(Interaction::NoAnswer).await;
    assert_eq!(settlement, None);
    assert_eq!(outcome, json!({"outcome":"cancelled"}));
}
