use std::future::pending;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use super::{CALL, PERMISSION_TIMEOUT, Rig, TURN, permission_callback, start_grok, target};
use crate::hosts::acp::tests::permission_exchange;
use crate::lifecycle::{
    LifecycleDecision, LifecycleError, LifecycleEvent, LifecycleFuture, LifecyclePass,
    LifecyclePort, LifecycleSession, PromptDelivery,
};

#[derive(Clone, Copy)]
enum Hook {
    Allow,
    Replace,
    Deny,
    Ask,
    Failure,
    Timeout,
}

struct Port {
    hook: Hook,
    events: Mutex<Vec<LifecycleEvent>>,
}

pub(super) fn replacing_port() -> Arc<dyn LifecyclePort> {
    Arc::new(Port {
        hook: Hook::Replace,
        events: Mutex::default(),
    })
}

impl LifecyclePort for Port {
    fn evaluate<'a>(
        &'a self,
        _: &'a LifecycleSession,
        event: LifecycleEvent,
        data: Map<String, Value>,
        _: Instant,
    ) -> LifecycleFuture<'a, LifecyclePass> {
        Box::pin(async move {
            let decision = if event == LifecycleEvent::BeforeTool {
                self.events.lock().unwrap().push(event);
                assert_eq!(data["tool_name"], "Read");
                assert_eq!(data["tool_input"], json!({"path":"original.txt"}));
                assert_eq!(data["tool_use_id"], CALL);
                match self.hook {
                    Hook::Failure => LifecycleDecision::Blocked {
                        reason: "fixture hook failed",
                    },
                    Hook::Timeout => pending().await,
                    hook => {
                        let response = match hook {
                            Hook::Allow => json!({"decision":"allow"}),
                            Hook::Replace => {
                                json!({"decision":"modify","modified_input":{"path":"changed.txt"}})
                            }
                            Hook::Deny => json!({"decision":"deny","reason":"fixture denial"}),
                            Hook::Ask => json!({"decision":"ask"}),
                            Hook::Failure | Hook::Timeout => unreachable!(),
                        };
                        LifecycleDecision::Response(response.as_object().unwrap().clone())
                    }
                }
            } else {
                LifecycleDecision::NoDecision
            };
            LifecyclePass {
                decision,
                prompt_delivery: None,
                plan_write: None,
            }
        })
    }

    fn acknowledge_prompt<'a>(
        &'a self,
        _: &'a mut PromptDelivery,
        _: Instant,
    ) -> LifecycleFuture<'a, Result<(), LifecycleError>> {
        panic!("a tool permission does not acknowledge a prompt")
    }
}

async fn exchange(hook: Hook, offer_once: bool) -> (Value, Vec<LifecycleEvent>) {
    let port = Arc::new(Port {
        hook,
        events: Mutex::default(),
    });
    let mut rig = Rig::new();
    rig.runtime = rig.runtime.with_lifecycle(port.clone());
    let callbacks = start_grok(&rig).await;
    rig.hosts
        .session(&target())
        .expect("live fixture host")
        .state()
        .approved
        .push("tool:Read".into());
    let callback = permission_callback(callbacks, TURN.into());
    let timeout = if matches!(hook, Hook::Ask | Hook::Timeout) {
        Duration::from_secs(1)
    } else {
        PERMISSION_TIMEOUT
    };
    let outcome = permission_exchange(callback, offer_once, timeout).await;
    assert!(rig.pending().await.is_none(), "approval must have retired");
    rig.fake.finish.notify_one();
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| frame["done"] == true)
        .await
        .expect("fixture turn finishes");
    if matches!(hook, Hook::Ask) {
        assert_eq!(
            frames
                .iter()
                .filter(|frame| frame["status"] == "pending_approval")
                .map(|frame| &frame["tool_call_id"])
                .collect::<Vec<_>>(),
            [&json!(CALL)]
        );
    }
    let events = port.events.lock().unwrap().clone();
    (outcome, events)
}

#[tokio::test]
async fn real_hook_allows_unchanged_input_once() {
    let (outcome, events) = exchange(Hook::Allow, true).await;
    assert_eq!(events, [LifecycleEvent::BeforeTool]);
    assert_eq!(outcome, json!({"outcome":"selected","optionId":"once"}));
}

#[tokio::test]
async fn real_hook_replacement_is_cancelled() {
    let (outcome, events) = exchange(Hook::Replace, true).await;
    assert_eq!(events, [LifecycleEvent::BeforeTool]);
    assert_eq!(outcome, json!({"outcome":"cancelled"}));
}

#[tokio::test]
async fn real_hook_denial_is_cancelled() {
    let (outcome, events) = exchange(Hook::Deny, true).await;
    assert_eq!(events, [LifecycleEvent::BeforeTool]);
    assert_eq!(outcome, json!({"outcome":"cancelled"}));
}

#[tokio::test]
async fn real_hook_ask_without_confirmation_is_cancelled() {
    let (outcome, events) = exchange(Hook::Ask, true).await;
    assert_eq!(events, [LifecycleEvent::BeforeTool]);
    assert_eq!(outcome, json!({"outcome":"cancelled"}));
}

#[tokio::test]
async fn real_hook_failure_is_cancelled() {
    let (outcome, events) = exchange(Hook::Failure, true).await;
    assert_eq!(events, [LifecycleEvent::BeforeTool]);
    assert_eq!(outcome, json!({"outcome":"cancelled"}));
}

#[tokio::test]
async fn real_hook_timeout_is_cancelled() {
    let (outcome, events) = exchange(Hook::Timeout, true).await;
    assert_eq!(events, [LifecycleEvent::BeforeTool]);
    assert_eq!(outcome, json!({"outcome":"cancelled"}));
}

#[tokio::test]
async fn allow_always_alone_is_cancelled_before_the_hook() {
    let (outcome, events) = exchange(Hook::Allow, false).await;
    assert!(events.is_empty());
    assert_eq!(outcome, json!({"outcome":"cancelled"}));
}

#[tokio::test]
async fn agy_registered_edit_obeys_gobby_plan_mode() {
    use gobby_core::acp::{AgyReceipts, PermissionRequest, PreToolDecision, PreToolRequest};

    let rig = Rig::new();
    let project = tempfile::tempdir().unwrap();
    *rig.fake.root.lock().unwrap() = Some(project.path().canonicalize().unwrap());
    let callbacks = start_grok(&rig).await;
    rig.hosts
        .session(&target())
        .unwrap()
        .state()
        .approved
        .push("tool:Write".into());
    let receipts = Arc::new(AgyReceipts::default());
    let _turn = receipts
        .begin_turn("local-acp")
        .expect("trusted test session");
    let gate = receipts.permission_callback(permission_callback(callbacks.clone(), TURN.into()));
    for (call_id, plan_mode) in [("normal-edit", false), ("plan-edit", true)] {
        if plan_mode {
            callbacks.enter_plan(TURN).expect("Gobby enters plan mode");
        }
        let arguments = json!({"Path": "target.txt", "Content": "fixture"});
        assert!(receipts.register(&json!({
            "hookEventName": "PreToolUse",
            "rootConversationId": "local-acp",
            "conversationId": "local-acp",
            "toolCall": {"id": call_id, "name": "write_file", "args": arguments},
        })));
        let reply = gate(PreToolRequest {
            tool_name: "Write".into(),
            tool_input: json!({"file_path": "target.txt", "content": "fixture"}),
            tool_use_id: Some(call_id.into()),
            permission: Some(PermissionRequest {
                tool_call: json!({"toolCallId": call_id, "kind": "edit", "name": "write_file",
                                 "rawInput": arguments}),
                provider_session_id: "local-acp".into(),
                prompt_session_id: "local-acp".into(),
            }),
        })
        .await
        .expect("Gobby returns a permission decision");
        assert_eq!(
            matches!(reply, Some(PreToolDecision::Allow { .. })),
            !plan_mode
        );
    }
    rig.fake.finish.notify_one();
}
