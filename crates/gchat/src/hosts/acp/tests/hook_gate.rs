use std::future::pending;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gobby_core::acp::{PreToolCallback, PreToolDecision};
use gobby_core::family::websocket::{WsFrame, WsSendRefused, WsSender};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};

use super::{TIMEOUT, permission_exchange, permission_reply};
use crate::lifecycle::{
    LifecycleDecision, LifecycleError, LifecycleEvent, LifecycleFuture, LifecyclePass,
    LifecyclePort, LifecycleSession, PromptDelivery,
};
use crate::turn_hooks::{ToolCall, ToolGate, ToolInput, ToolRefusal, TurnHooks, TurnPolicy};
use crate::turn_output::{TurnNotifications, TurnStreamError};
use crate::ws_heartbeat::ChatState;
use crate::ws_turn::{
    TurnCompletion, TurnEnd, TurnHost, TurnIdentity, TurnOutput, TurnRequest, TurnSession,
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

#[derive(Debug, PartialEq, Eq)]
enum Gate {
    Unchanged,
    Replaced,
    Denied,
    Asked,
    Failed,
}

struct Port {
    hook: Hook,
    events: Mutex<Vec<LifecycleEvent>>,
}

pub(in crate::hosts) fn replacing_port() -> Arc<dyn LifecyclePort> {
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
            self.events.lock().unwrap().push(event);
            let decision = if event == LifecycleEvent::BeforeTool {
                assert_eq!(data["tool_name"], "Read");
                assert_eq!(data["tool_input"], json!({"path":"original.txt"}));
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

struct ReadPolicy;

impl TurnHost for ReadPolicy {
    fn resolve<'a>(
        &'a self,
        _: &'a str,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<TurnIdentity>, String>> {
        panic!("permission test does not resolve a conversation")
    }

    fn prepare<'a>(&'a self, _: &'a TurnRequest) -> BoxFut<'a, Result<TurnSession, String>> {
        panic!("permission test does not prepare a turn")
    }

    fn stream<'a>(
        &'a self,
        _: &'a TurnRequest,
        _: &'a mut TurnOutput<'_>,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        panic!("permission test uses the local ACP exchange")
    }

    fn end<'a>(&'a self, _: &'a TurnIdentity, _: TurnEnd) -> BoxFut<'a, Result<(), String>> {
        panic!("permission test does not end a conversation")
    }

    fn tool_policy(&self, _: &TurnIdentity) -> TurnPolicy {
        TurnPolicy {
            approved_tools: vec!["tool:Read".into()],
            ..TurnPolicy::default()
        }
    }
}

impl WsSender for ReadPolicy {
    fn send(&self, _: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _: u16, _: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

async fn exchange(hook: Hook, offer_once: bool) -> (Value, Vec<LifecycleEvent>, Option<Gate>) {
    let request = TurnRequest {
        target: TurnIdentity {
            conversation_id: "fixture-conversation".into(),
            project_id: "fixture-project".into(),
            session_id: "22222222-0000-4000-8000-000000000001".into(),
        },
        request_id: "fixture-turn".into(),
        message_id: None,
        provider: Some("grok".into()),
        model: None,
        content: "read".into(),
        content_blocks: Vec::new(),
        pending: None,
        live_config: None,
        injected_context: None,
    };
    let port = Arc::new(Port {
        hook,
        events: Mutex::default(),
    });
    let hooks = TurnHooks::new(
        Arc::new(Mutex::new(ChatState::default())),
        Arc::new(ReadPolicy),
        Some(port.clone()),
        request.target.clone(),
        "grok".into(),
        Arc::new(Mutex::default()),
        TurnNotifications::new(Arc::new(ReadPolicy), &request, "fixture-message".into()),
    );
    let observed = Arc::new(Mutex::new(None));
    let seen = observed.clone();
    let callback: PreToolCallback = Arc::new(move |request| {
        assert_eq!(request.tool_use_id.as_deref(), Some("read-1"));
        assert!(request.permission.is_some());
        let hooks = hooks.clone();
        let seen = seen.clone();
        Box::pin(async move {
            let answer = hooks
                .before_tool(ToolCall {
                    name: request.tool_name,
                    input: request.tool_input,
                    tool_use_id: request.tool_use_id,
                })
                .await;
            let (gate, reply) = match answer.gate {
                ToolGate::Allow(input @ ToolInput::Unchanged(_)) => {
                    (Gate::Unchanged, permission_reply(input))
                }
                ToolGate::Allow(input @ ToolInput::Replaced(_)) => {
                    (Gate::Replaced, permission_reply(input))
                }
                ToolGate::Ask(_) => (Gate::Asked, PreToolDecision::Deny { reason: None }),
                ToolGate::Refuse(ToolRefusal::Hook(_)) => {
                    (Gate::Denied, PreToolDecision::Deny { reason: None })
                }
                ToolGate::Refuse(ToolRefusal::HookFailed) => {
                    (Gate::Failed, PreToolDecision::Deny { reason: None })
                }
                ToolGate::Refuse(other) => panic!("unexpected tool refusal: {other:?}"),
            };
            assert!(seen.lock().unwrap().replace(gate).is_none());
            Ok(Some(reply))
        })
    });
    let timeout = if matches!(hook, Hook::Timeout) {
        Duration::from_secs(1)
    } else {
        TIMEOUT
    };
    let outcome = permission_exchange(callback, offer_once, timeout).await;
    let events = port.events.lock().unwrap().clone();
    let gate = observed.lock().unwrap().take();
    (outcome, events, gate)
}

#[tokio::test]
async fn real_hook_allows_unchanged_input_once() {
    let (outcome, events, gate) = exchange(Hook::Allow, true).await;
    assert_eq!(events, [LifecycleEvent::BeforeTool]);
    assert_eq!(gate, Some(Gate::Unchanged));
    assert_eq!(outcome, json!({"outcome":"selected","optionId":"once"}));
}

#[tokio::test]
async fn real_hook_replacement_is_cancelled() {
    let (outcome, events, gate) = exchange(Hook::Replace, true).await;
    assert_eq!(events, [LifecycleEvent::BeforeTool]);
    assert_eq!(gate, Some(Gate::Replaced));
    assert_eq!(outcome, json!({"outcome":"cancelled"}));
}

#[tokio::test]
async fn real_hook_denial_is_cancelled() {
    let (outcome, events, gate) = exchange(Hook::Deny, true).await;
    assert_eq!(events, [LifecycleEvent::BeforeTool]);
    assert_eq!(gate, Some(Gate::Denied));
    assert_eq!(outcome, json!({"outcome":"cancelled"}));
}

#[tokio::test]
async fn real_hook_ask_without_confirmation_is_cancelled() {
    let (outcome, events, gate) = exchange(Hook::Ask, true).await;
    assert_eq!(events, [LifecycleEvent::BeforeTool]);
    assert_eq!(gate, Some(Gate::Asked));
    assert_eq!(outcome, json!({"outcome":"cancelled"}));
}

#[tokio::test]
async fn real_hook_failure_is_cancelled() {
    let (outcome, events, gate) = exchange(Hook::Failure, true).await;
    assert_eq!(events, [LifecycleEvent::BeforeTool]);
    assert_eq!(gate, Some(Gate::Failed));
    assert_eq!(outcome, json!({"outcome":"cancelled"}));
}

#[tokio::test]
async fn real_hook_timeout_is_cancelled() {
    let (outcome, events, gate) = exchange(Hook::Timeout, true).await;
    assert_eq!(events, [LifecycleEvent::BeforeTool]);
    assert_eq!(gate, None);
    assert_eq!(outcome, json!({"outcome":"cancelled"}));
}

#[tokio::test]
async fn allow_always_alone_is_cancelled_before_the_hook() {
    let (outcome, events, gate) = exchange(Hook::Allow, false).await;
    assert!(events.is_empty());
    assert_eq!(gate, None);
    assert_eq!(outcome, json!({"outcome":"cancelled"}));
}
