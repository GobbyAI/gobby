use std::sync::{Arc, Mutex};

use chrono::Utc;
use gobby_chat::ws_heartbeat::{ChatRuntime, LiveConversation};
use gobby_chat::ws_reconnect::{ReconnectHost, ReconnectPlan, ReconnectSnapshot};
use gobby_chat::ws_turn::TurnIdentity;
use gobby_core::admission::{AgentClaims, Caller, Confinement};
use gobby_core::family::websocket::{
    WsConnection, WsConnectionId, WsConversationIds, WsFrame, WsHandlerError, WsLifecyclePort,
    WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};

const PROJECT: &str = "fixture-project";
const CONVERSATION: &str = "fixture-conversation";
const SESSION: &str = "fixture-session";

fn register(runtime: &ChatRuntime, conversation: &str, session: &str) {
    runtime.register_conversation(
        conversation.into(),
        LiveConversation {
            project_id: PROJECT.into(),
            session_id: session.into(),
            last_activity: Utc::now(),
        },
    );
}

#[derive(Default)]
struct Sender {
    frames: Mutex<Vec<Value>>,
    refuse: bool,
}

impl WsSender for Sender {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async move {
            if self.refuse {
                return Err(WsSendRefused);
            }
            if let WsFrame::Text(body) = frame {
                self.frames
                    .lock()
                    .expect("frames")
                    .push(serde_json::from_str(&body).expect("JSON"));
            }
            Ok(())
        })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

fn connection(caller: Caller, sender: Arc<Sender>) -> WsConnection {
    WsConnection {
        id: WsConnectionId::new(1),
        caller,
        sender,
    }
}

#[derive(Default)]
struct Host {
    lookups: Mutex<Vec<TurnIdentity>>,
    stale: bool,
}

fn tool() -> Value {
    json!({"kind":"tool", "interaction_id":"tool-1", "tool_name":"fixture_tool", "arguments":{"n":1}})
}

fn question() -> Value {
    json!({"kind":"question", "interaction_id":"ask-1", "questions":["Continue?"]})
}

impl ReconnectHost for Host {
    fn pending<'a>(&'a self, requested: &'a TurnIdentity) -> BoxFut<'a, Option<ReconnectSnapshot>> {
        Box::pin(async move {
            self.lookups
                .lock()
                .expect("lookups")
                .push(requested.clone());
            if requested.session_id != SESSION {
                return None;
            }
            let mut target = requested.clone();
            if self.stale {
                target.session_id = "previous-session".into();
            }
            Some(ReconnectSnapshot {
                target,
                plan: Some(ReconnectPlan {
                    content: "A plan".into(),
                    allowed_prompts: json!(["Build"]),
                    source: Some("fixture-provider".into()),
                    options: vec![json!({"id":"accept"})],
                }),
                interactions: vec![
                    tool(),
                    json!({"kind":"tool","interaction_id":""}),
                    question(),
                ],
            })
        })
    }
}

#[test]
fn welcome_reads_current_conversation_ids_in_a_stable_order() {
    let runtime = ChatRuntime::default();
    assert!(runtime.conversation_ids().is_empty());
    register(&runtime, "z-conversation", SESSION);
    register(&runtime, "a-conversation", "other-session");
    assert_eq!(
        runtime.conversation_ids(),
        ["a-conversation", "z-conversation"]
    );
}

#[tokio::test]
async fn unrestricted_reconnect_sends_plan_tool_and_question_after_welcome() {
    let host = Arc::new(Host::default());
    let runtime = ChatRuntime::default().with_reconnect_host(host.clone());
    register(&runtime, CONVERSATION, SESSION);
    register(&runtime, "without-pending", "other-session");
    let sender = Arc::new(Sender::default());
    let conn = connection(Caller::BreakGlass, sender.clone());
    runtime.connected(&conn).await.expect("connect");
    assert_eq!(
        *sender.frames.lock().expect("frames"),
        [
            json!({"type":"plan_pending_approval", "conversation_id":CONVERSATION,
                "plan_content":"A plan", "allowed_prompts":["Build"], "source":"fixture-provider",
                "options":[{"id":"accept"}]}),
            json!({"type":"tool_status", "conversation_id":CONVERSATION, "interaction":tool(),
                "message_id":"pending-interaction-tool-1", "tool_call_id":"tool-1",
                "status":"pending_approval", "tool_name":"fixture_tool", "arguments":{"n":1}}),
            json!({"type":"pending_interaction", "conversation_id":CONVERSATION,
                "interaction":question(), "message_id":"pending-interaction-ask-1",
                "tool_call_id":"ask-1", "status":"pending_approval", "tool_name":null, "arguments":{}}),
        ],
    );
    assert_eq!(
        *host.lookups.lock().expect("lookups"),
        [
            TurnIdentity {
                conversation_id: CONVERSATION.into(),
                project_id: PROJECT.into(),
                session_id: SESSION.into()
            },
            TurnIdentity {
                conversation_id: "without-pending".into(),
                project_id: PROJECT.into(),
                session_id: "other-session".into()
            },
        ],
    );
}

#[tokio::test]
async fn confined_browser_does_not_rebroadcast_pending_frames() {
    let host = Arc::new(Host::default());
    let runtime = ChatRuntime::default().with_reconnect_host(host.clone());
    register(&runtime, CONVERSATION, SESSION);
    let sender = Arc::new(Sender::default());
    let conn = connection(
        Caller::BrowserConfined(Confinement {
            user_id: "fixture-user".into(),
            project_id: PROJECT.into(),
            session_id: Some(SESSION.into()),
            run_id: None,
            expires_at: i64::MAX,
        }),
        sender.clone(),
    );
    runtime.connected(&conn).await.expect("confined connect");
    assert!(sender.frames.lock().expect("frames").is_empty());
    assert!(host.lookups.lock().expect("lookups").is_empty());
}

#[tokio::test]
async fn agent_reconnect_looks_up_only_its_project_and_session() {
    let host = Arc::new(Host::default());
    let runtime = ChatRuntime::default().with_reconnect_host(host.clone());
    register(&runtime, CONVERSATION, SESSION);
    register(&runtime, "other-conversation", "other-session");
    runtime.register_conversation(
        "foreign-conversation".into(),
        LiveConversation {
            project_id: "other-project".into(),
            session_id: SESSION.into(),
            last_activity: Utc::now(),
        },
    );
    let sender = Arc::new(Sender::default());
    let conn = connection(
        Caller::Agent(AgentClaims {
            kind: "session".into(),
            session_id: SESSION.into(),
            project_id: PROJECT.into(),
            machine_id: "20000000-0000-4000-8000-000000000002".into(),
            agent_run_id: None,
            managed_execution_id: None,
            iat: 0,
            exp: i64::MAX,
        }),
        sender.clone(),
    );
    runtime.connected(&conn).await.expect("agent connect");
    assert_eq!(
        *host.lookups.lock().expect("lookups"),
        [TurnIdentity {
            conversation_id: CONVERSATION.into(),
            project_id: PROJECT.into(),
            session_id: SESSION.into(),
        }],
    );
    let frames = sender.frames.lock().expect("frames");
    assert_eq!(frames.len(), 3);
    assert!(
        frames
            .iter()
            .all(|frame| frame["conversation_id"] == CONVERSATION)
    );
}

#[tokio::test]
async fn previous_session_snapshot_cannot_replay_on_current_conversation() {
    let host = Arc::new(Host {
        stale: true,
        ..Host::default()
    });
    let runtime = ChatRuntime::default().with_reconnect_host(host.clone());
    register(&runtime, CONVERSATION, SESSION);
    let sender = Arc::new(Sender::default());
    let conn = connection(Caller::BreakGlass, sender.clone());
    runtime
        .connected(&conn)
        .await
        .expect("stale snapshot was skipped");
    assert_eq!(host.lookups.lock().expect("lookups").len(), 1);
    assert!(sender.frames.lock().expect("frames").is_empty());
}

#[tokio::test]
async fn refused_socket_write_reaches_the_lifecycle_caller() {
    let runtime = ChatRuntime::default().with_reconnect_host(Arc::new(Host::default()));
    register(&runtime, CONVERSATION, SESSION);
    let sender = Arc::new(Sender {
        refuse: true,
        ..Sender::default()
    });
    let conn = connection(Caller::BreakGlass, sender);
    assert_eq!(runtime.connected(&conn).await, Err(WsHandlerError));
}
