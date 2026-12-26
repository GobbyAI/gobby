use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::Utc;
use gobby_chat::turn_output::TurnStreamError;
use gobby_chat::ws_config::LiveConfig;
use gobby_chat::ws_handoff::{
    FinishedHandoff, HandoffCompaction, HandoffCompactor, WebChatHandoffDispatcher,
};
use gobby_chat::ws_heartbeat::{ChatRuntime, LiveConversation};
use gobby_chat::ws_turn::{
    TurnCompletion, TurnEnd, TurnHost, TurnIdentity, TurnOutput, TurnRequest, TurnSession,
};
use gobby_core::admission::{Caller, Confinement};
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFrame, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

const CONVERSATION: &str = "fixture-conversation";
const PROJECT: &str = "fixture-project";
const SESSION: Uuid = Uuid::from_u128(1);
const REPLACEMENT: Uuid = Uuid::from_u128(2);
const RECORD: Uuid = Uuid::from_u128(3);
const ATTEMPT: &str = "fixture-attempt";
const REFUSAL: &str = "fixture compaction failed";

#[derive(Default)]
struct Compactor {
    requests: Mutex<Vec<HandoffCompaction>>,
    failure: Option<&'static str>,
}

impl HandoffCompactor for Compactor {
    fn compact(&self, request: &HandoffCompaction) -> Result<(), String> {
        self.requests
            .lock()
            .expect("requests")
            .push(request.clone());
        self.failure.map_or(Ok(()), |reason| Err(reason.into()))
    }
}

fn register(runtime: &ChatRuntime, session: Uuid) {
    runtime.register_conversation(
        CONVERSATION.into(),
        LiveConversation {
            project_id: PROJECT.into(),
            session_id: session.to_string(),
            last_activity: Utc::now(),
        },
    );
}

fn identity(session: Uuid) -> TurnIdentity {
    TurnIdentity {
        conversation_id: CONVERSATION.into(),
        project_id: PROJECT.into(),
        session_id: session.to_string(),
    }
}

fn request() -> HandoffCompaction {
    HandoffCompaction {
        predecessor: identity(SESSION),
        session_id: SESSION,
        attempt_id: ATTEMPT.into(),
        handoff_id: RECORD,
    }
}

fn compacted(queued: bool) -> Value {
    json!({
        "compacted": true, "command": "/compact", "via": "web_chat",
        "queued": queued, "handoff_delivered": false,
    })
}

#[test]
fn idle_dispatch_compacts_the_exact_durable_session_without_a_receipt() {
    let runtime = ChatRuntime::default();
    register(&runtime, SESSION);
    let compactor = Compactor::default();
    let dispatcher = WebChatHandoffDispatcher::new(&runtime, &compactor);
    let target = dispatcher.web_chat_target(SESSION).expect("live target");
    assert!(!target.queued);
    assert_eq!(
        dispatcher.dispatch_web_chat(target.target, SESSION, ATTEMPT, RECORD),
        Ok(compacted(false)),
    );
    assert_eq!(*compactor.requests.lock().expect("requests"), [request()]);
}

#[test]
fn missing_session_does_not_resolve_to_another_conversation() {
    let runtime = ChatRuntime::default();
    register(&runtime, REPLACEMENT);
    let compactor = Compactor::default();
    let dispatcher = WebChatHandoffDispatcher::new(&runtime, &compactor);
    assert!(dispatcher.web_chat_target(SESSION).is_none());
    assert!(compactor.requests.lock().expect("requests").is_empty());
}

#[tokio::test]
async fn stale_target_cannot_compact_the_replacement() {
    let fixture = TurnFixture::default();
    let compactor = Compactor::default();
    let dispatcher = WebChatHandoffDispatcher::new(&fixture.runtime, &compactor);
    let target = dispatcher
        .web_chat_target(SESSION)
        .expect("original target");
    fixture.send("delete_chat").await;
    register(&fixture.runtime, REPLACEMENT);
    assert_eq!(
        fixture
            .runtime
            .conversation(CONVERSATION)
            .expect("replacement")
            .session_id,
        REPLACEMENT.to_string()
    );
    let replacement = dispatcher
        .web_chat_target(REPLACEMENT)
        .expect("replacement target");
    assert!(
        dispatcher
            .dispatch_web_chat(replacement.target, SESSION, ATTEMPT, RECORD)
            .is_err()
    );
    assert!(
        dispatcher
            .dispatch_web_chat(target.target, SESSION, ATTEMPT, RECORD)
            .is_err()
    );
    assert!(compactor.requests.lock().expect("requests").is_empty());
}

#[tokio::test]
async fn active_turn_compacts_once_after_explicit_finish() {
    let fixture = TurnFixture::default();
    fixture.start().await;
    let compactor = Compactor::default();
    let dispatcher = WebChatHandoffDispatcher::new(&fixture.runtime, &compactor);
    let target = dispatcher.web_chat_target(SESSION).expect("active target");
    assert!(target.queued);
    assert_eq!(
        dispatcher.dispatch_web_chat(target.target, SESSION, ATTEMPT, RECORD),
        Ok(compacted(true)),
    );
    assert!(dispatcher.turn_finished(target.target, SESSION).is_none());
    fixture.finish().await;
    assert!(compactor.requests.lock().expect("requests").is_empty());
    assert!(
        dispatcher
            .turn_finished(target.target, REPLACEMENT)
            .is_none()
    );
    assert_eq!(
        dispatcher.turn_finished(target.target, SESSION),
        Some(FinishedHandoff {
            request: request(),
            result: Ok(())
        }),
    );
    assert!(dispatcher.turn_finished(target.target, SESSION).is_none());
    assert_eq!(*compactor.requests.lock().expect("requests"), [request()]);
}

#[tokio::test]
async fn finished_handle_is_idle_on_new_dispatch() {
    let fixture = TurnFixture::default();
    fixture.start().await;
    fixture.finish().await;
    let compactor = Compactor::default();
    let dispatcher = WebChatHandoffDispatcher::new(&fixture.runtime, &compactor);
    let target = dispatcher
        .web_chat_target(SESSION)
        .expect("finished target");
    assert!(!target.queued);
    assert_eq!(
        dispatcher.dispatch_web_chat(target.target, SESSION, ATTEMPT, RECORD),
        Ok(compacted(false)),
    );
    assert_eq!(*compactor.requests.lock().expect("requests"), [request()]);
}

#[test]
fn idle_compaction_failure_reaches_sessions_with_original_identity() {
    let runtime = ChatRuntime::default();
    register(&runtime, SESSION);
    let compactor = Compactor {
        failure: Some(REFUSAL),
        ..Compactor::default()
    };
    let dispatcher = WebChatHandoffDispatcher::new(&runtime, &compactor);
    let target = dispatcher.web_chat_target(SESSION).expect("live target");
    assert_eq!(
        dispatcher.dispatch_web_chat(target.target, SESSION, ATTEMPT, RECORD),
        Err(REFUSAL.into()),
    );
    assert_eq!(*compactor.requests.lock().expect("requests"), [request()]);
}

#[tokio::test]
async fn queued_compaction_failure_preserves_attempt_record_and_predecessor() {
    let fixture = TurnFixture::default();
    fixture.start().await;
    let compactor = Compactor {
        failure: Some(REFUSAL),
        ..Compactor::default()
    };
    let dispatcher = WebChatHandoffDispatcher::new(&fixture.runtime, &compactor);
    let target = dispatcher.web_chat_target(SESSION).expect("active target");
    assert_eq!(
        dispatcher.dispatch_web_chat(target.target, SESSION, ATTEMPT, RECORD),
        Ok(compacted(true)),
    );
    fixture.finish().await;
    assert_eq!(
        dispatcher.turn_finished(target.target, SESSION),
        Some(FinishedHandoff {
            request: request(),
            result: Err(REFUSAL.into())
        }),
    );
    assert_eq!(*compactor.requests.lock().expect("requests"), [request()]);
    assert!(dispatcher.turn_finished(target.target, SESSION).is_none());
}

#[derive(Default)]
struct ControlledTurn {
    started: Notify,
    release: Notify,
    done: Notify,
}

impl TurnHost for ControlledTurn {
    fn resolve<'a>(
        &'a self,
        _conversation: &'a str,
        _session_hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<TurnIdentity>, String>> {
        Box::pin(async move { Ok(None) })
    }

    fn prepare<'a>(&'a self, _request: &'a TurnRequest) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            Ok(TurnSession {
                config: LiveConfig::default(),
                message_id: "fixture-message".into(),
                session_ref: "fixture-project#1".into(),
                current_branch: None,
                worktree_path: None,
                plan_auto_switch: false,
                available_commands: None,
            })
        })
    }

    fn stream<'a>(
        &'a self,
        _request: &'a TurnRequest,
        _output: &'a mut TurnOutput<'_>,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        Box::pin(async {
            self.started.notify_one();
            self.release.notified().await;
            Ok(TurnCompletion {
                sdk_session_id: "fixture-sdk-session".into(),
                tool_calls_count: 0,
                usage: None,
                context_window: None,
                duration_ms: None,
            })
        })
    }

    fn end<'a>(
        &'a self,
        _target: &'a TurnIdentity,
        _reason: TurnEnd,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move { Ok(()) })
    }
}

impl WsSender for ControlledTurn {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async move {
            if let WsFrame::Text(text) = frame {
                let frame: Value = serde_json::from_str(&text).expect("JSON reply");
                if frame["type"] == "chat_stream" && frame["done"] == true {
                    self.done.notify_one();
                }
            }
            Ok(())
        })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

struct TurnFixture {
    runtime: ChatRuntime,
    connection: WsConnection,
    turn: Arc<ControlledTurn>,
}

impl Default for TurnFixture {
    fn default() -> Self {
        let turn = Arc::new(ControlledTurn::default());
        let runtime = ChatRuntime::default().with_turn_host(turn.clone());
        register(&runtime, SESSION);
        let connection = WsConnection {
            id: WsConnectionId::new(1),
            caller: Caller::BrowserConfined(Confinement {
                user_id: "fixture-user".into(),
                project_id: PROJECT.into(),
                session_id: Some(SESSION.to_string()),
                run_id: None,
                expires_at: i64::MAX,
            }),
            sender: turn.clone(),
        };
        Self {
            runtime,
            connection,
            turn,
        }
    }
}

impl TurnFixture {
    async fn send(&self, kind: &'static str) {
        self.runtime
            .handle(
                &self.connection,
                kind,
                json!({
                    "type": kind, "conversation_id": CONVERSATION, "request_id": "fixture-request",
                    "provider": "codex", "content": "fixture content",
                }),
            )
            .await
            .expect("fixture websocket dispatch");
    }

    async fn start(&self) {
        self.send("chat_message").await;
        tokio::time::timeout(Duration::from_secs(2), self.turn.started.notified())
            .await
            .expect("fixture turn started");
    }

    async fn finish(&self) {
        self.turn.release.notify_one();
        tokio::time::timeout(Duration::from_secs(2), self.turn.done.notified())
            .await
            .expect("fixture turn finished");
    }
}
