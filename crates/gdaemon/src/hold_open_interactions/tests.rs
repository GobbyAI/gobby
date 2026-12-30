//! Pure rows: the pending-tool frame and its best-effort publish to Python's recipients, the
//! turn-wait resolution table, and the recording turn reducer the hub rows share.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use chrono::Utc;
use gobby_agents::turn::{
    TurnDisposition, TurnError, TurnEvidence, TurnReducer, TurnSnapshot, TurnTransition, WaitKind,
    WaitResolution,
};
use gobby_chat::ws_heartbeat::{ChatRuntime, LiveConversation};
use gobby_core::admission::{Caller, Confinement};
use gobby_core::family::PublishRefused;
use gobby_core::family::websocket::{
    WsClaimPort, WsConnection, WsConnectionId, WsFrame, WsLifecyclePort, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

use super::{
    ConnectionFrames, ConversationLookup, PendingToolFrames, pending_tool_frame, wait_resolution,
};

const SESSION: Uuid = Uuid::from_u128(0x1111_1111_1111_4111_8111_1111_1111_1111);
const OTHER_SESSION: Uuid = Uuid::from_u128(0x3333_3333_3333_4333_8333_3333_3333_3333);
const INTERACTION: Uuid = Uuid::from_u128(0x2222_2222_2222_4222_8222_2222_2222_2222);

pub(super) const UNSET: WsConnectionId = WsConnectionId::new(1);
pub(super) const EQUAL: WsConnectionId = WsConnectionId::new(2);
const OTHER: WsConnectionId = WsConnectionId::new(3);

/// The broker double: three connected clients. Records each publish and the clients its
/// selector kept, or refuses every publish.
pub(super) struct Connections {
    refuse: bool,
    published: Mutex<Vec<(String, Vec<WsConnectionId>)>>,
}

impl Connections {
    pub(super) fn new(refuse: bool) -> Arc<Self> {
        Arc::new(Self {
            refuse,
            published: Mutex::new(Vec::new()),
        })
    }

    pub(super) fn published(&self) -> Vec<(String, Vec<WsConnectionId>)> {
        self.published
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl ConnectionFrames for Connections {
    fn publish_where(
        &self,
        frame: String,
        selects: &dyn Fn(WsConnectionId) -> bool,
    ) -> Result<(), PublishRefused> {
        if self.refuse {
            return Err(PublishRefused);
        }
        let kept = [UNSET, EQUAL, OTHER]
            .into_iter()
            .filter(|id| selects(*id))
            .collect();
        self.published
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((frame, kept));
        Ok(())
    }
}

/// The chat runtime double: one client unbound, one on the session, one on another session.
pub(super) struct Bindings(HashMap<WsConnectionId, String>);

impl Bindings {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self(HashMap::from([
            (EQUAL, SESSION.to_string()),
            (OTHER, OTHER_SESSION.to_string()),
        ])))
    }
}

impl ConversationLookup for Bindings {
    fn conversation(&self, connection: WsConnectionId) -> Option<String> {
        self.0.get(&connection).cloned()
    }

    fn knows(&self, _connection: WsConnectionId) -> bool {
        true
    }
}

pub(super) fn arguments() -> Map<String, Value> {
    let Value::Object(arguments) = json!({"command": "ls", "timeout": 5}) else {
        unreachable!("an object literal");
    };
    arguments
}

fn frame() -> Value {
    pending_tool_frame(SESSION, INTERACTION, "Bash", &arguments())
}

/// Python hook_hold_open.py:126-136: the exact keys, values and key order of the frame.
#[test]
fn pending_tool_frame_carries_pythons_keys_in_order() {
    let frame = frame();
    assert_eq!(
        frame,
        json!({
            "type": "tool_status",
            "conversation_id": SESSION.to_string(),
            "message_id": format!("pending-interaction-{INTERACTION}"),
            "tool_call_id": INTERACTION.to_string(),
            "status": "pending_approval",
            "tool_name": "Bash",
            "arguments": {"command": "ls", "timeout": 5},
        })
    );
    let keys: Vec<&str> = frame
        .as_object()
        .map(|frame| frame.keys().map(String::as_str).collect())
        .unwrap_or_default();
    assert_eq!(
        keys,
        [
            "type",
            "conversation_id",
            "message_id",
            "tool_call_id",
            "status",
            "tool_name",
            "arguments"
        ]
    );
}

/// N3 parity, Python :137-139: one publish of the frame, kept for the unset and the equal
/// conversation and never for another conversation.
#[test]
fn publish_reaches_unset_and_equal_conversations_only() {
    let connections = Connections::new(false);
    let lookup: Arc<dyn ConversationLookup> = Bindings::new();
    let frames = PendingToolFrames::new(connections.clone(), Some(lookup));
    let frame = frame();
    frames.publish(SESSION, &frame);
    assert_eq!(
        connections.published(),
        vec![(frame.to_string(), vec![UNSET, EQUAL])]
    );
}

/// No conversation lookup bound: nothing is published, with no all-client fallback.
#[test]
fn unbound_lookup_publishes_nothing() {
    let connections = Connections::new(false);
    let frames = PendingToolFrames::new(connections.clone(), None);
    frames.publish(SESSION, &frame());
    assert_eq!(connections.published(), Vec::new());
}

/// Python :123-145: a refused publish is best effort; the call returns and fails nothing.
#[test]
fn refused_publish_is_best_effort() {
    let connections = Connections::new(true);
    let lookup: Arc<dyn ConversationLookup> = Bindings::new();
    let frames = PendingToolFrames::new(connections.clone(), Some(lookup));
    frames.publish(SESSION, &frame());
    assert_eq!(connections.published(), Vec::new());
}

/// One call the store made on the turn reducer, with the evidence that names it.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum TurnCall {
    Enter {
        session: Uuid,
        kind: WaitKind,
        token: String,
        source: String,
        request_id: Option<String>,
    },
    Resolve {
        session: Uuid,
        token: String,
        resolution: WaitResolution,
        source: String,
        request_id: Option<String>,
    },
}

impl TurnCall {
    pub(super) fn token(&self) -> &str {
        match self {
            Self::Enter { token, .. } | Self::Resolve { token, .. } => token,
        }
    }
}

/// Which reducer call a [`Pause`] holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Op {
    Enter,
    Resolve,
}

/// A barrier on one reducer call: `arrived` fires when the call reaches the reducer, which then
/// waits for `release` before it records and answers.
#[derive(Clone, Default)]
pub(super) struct Pause {
    pub(super) arrived: Arc<Notify>,
    pub(super) release: Arc<Notify>,
}

type Observer = Box<dyn Fn(&TurnCall) + Send + Sync>;

/// The turn reducer double: records every `enter_wait` and `resolve_wait` the store makes, in
/// order, and can refuse either call, hold one call on a barrier, or observe each call as it
/// arrives. The store never asks it for `current` or `end_turn`.
#[derive(Default)]
pub(super) struct RecordingTurns {
    calls: Mutex<Vec<TurnCall>>,
    refuse_enter: AtomicBool,
    refuse_resolve: AtomicBool,
    pause: Mutex<Option<(Op, Pause)>>,
    observer: Mutex<Option<Observer>>,
}

impl RecordingTurns {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(super) fn calls(&self) -> Vec<TurnCall> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn refuse_enter(&self) {
        self.refuse_enter.store(true, Ordering::SeqCst);
    }

    pub(super) fn refuse_resolve(&self) {
        self.refuse_resolve.store(true, Ordering::SeqCst);
    }

    /// Holds the next `op` call until the returned barrier is released. The interaction id is
    /// not known before its create, so the barrier takes the next call of that kind.
    pub(super) fn pause(&self, op: Op) -> Pause {
        let pause = Pause::default();
        *self.pause.lock().unwrap_or_else(PoisonError::into_inner) = Some((op, pause.clone()));
        pause
    }

    pub(super) fn observe(&self, observer: impl Fn(&TurnCall) + Send + Sync + 'static) {
        *self.observer.lock().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(observer));
    }

    async fn arrive(&self, op: Op, call: TurnCall) {
        if let Some(observer) = self
            .observer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
        {
            observer(&call);
        }
        let held = {
            let mut pause = self.pause.lock().unwrap_or_else(PoisonError::into_inner);
            match pause.as_ref() {
                Some((paused, _)) if *paused == op => pause.take().map(|(_, pause)| pause),
                _ => None,
            }
        };
        if let Some(pause) = held {
            pause.arrived.notify_one();
            pause.release.notified().await;
        }
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }

    fn transition(session_id: Uuid) -> TurnTransition {
        TurnTransition {
            applied: true,
            session_id,
            generation: 0,
            status: None,
            reason: None,
            queued_prompt_adopted: false,
        }
    }
}

impl TurnReducer for RecordingTurns {
    fn current(&self, _session_id: Uuid) -> BoxFut<'_, Result<Option<TurnSnapshot>, TurnError>> {
        Box::pin(async { Err(TurnError::SeamUnavailable) })
    }

    fn end_turn(
        &self,
        _session_id: Uuid,
        _disposition: TurnDisposition,
        _evidence: TurnEvidence,
    ) -> BoxFut<'_, Result<TurnTransition, TurnError>> {
        Box::pin(async { Err(TurnError::SeamUnavailable) })
    }

    fn enter_wait<'a>(
        &'a self,
        session_id: Uuid,
        kind: WaitKind,
        token: &'a str,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, Result<TurnTransition, TurnError>> {
        Box::pin(async move {
            if self.refuse_enter.load(Ordering::SeqCst) {
                return Err(TurnError::Storage("refused by the test".into()));
            }
            let call = TurnCall::Enter {
                session: session_id,
                kind,
                token: token.to_owned(),
                source: evidence.source,
                request_id: evidence.request_id,
            };
            self.arrive(Op::Enter, call).await;
            Ok(Self::transition(session_id))
        })
    }

    fn resolve_wait<'a>(
        &'a self,
        session_id: Uuid,
        token: &'a str,
        resolution: WaitResolution,
        evidence: TurnEvidence,
    ) -> BoxFut<'a, Result<TurnTransition, TurnError>> {
        Box::pin(async move {
            if self.refuse_resolve.load(Ordering::SeqCst) {
                return Err(TurnError::Storage("refused by the test".into()));
            }
            let call = TurnCall::Resolve {
                session: session_id,
                token: token.to_owned(),
                resolution,
                source: evidence.source,
                request_id: evidence.request_id,
            };
            self.arrive(Op::Resolve, call).await;
            Ok(Self::transition(session_id))
        })
    }
}

/// Python pending_interactions.py:261-283, `_resolve_lifecycle_wait`: a timeout, or a refused
/// plan, abandons; a known answer resumes, a plain deny included; anything else is ambiguous.
#[test]
fn resolution_follows_pythons_table() {
    use WaitResolution::{Abandoned, Ambiguous, Resumed};
    let table = [
        ("tool", "timeout", Abandoned),
        ("ask_user", "timeout", Abandoned),
        ("plan", "timeout", Abandoned),
        ("plan", "abandon", Abandoned),
        ("plan", "cancel", Abandoned),
        ("plan", "decline", Abandoned),
        ("plan", "deny", Abandoned),
        ("plan", "reject", Abandoned),
        ("plan", "approve", Resumed),
        ("plan", "request_changes", Resumed),
        ("tool", "answer", Resumed),
        ("tool", "approve", Resumed),
        ("tool", "approve_always", Resumed),
        ("tool", "allow", Resumed),
        ("tool", "decline", Resumed),
        ("tool", "deny", Resumed),
        ("tool", "reject", Resumed),
        ("tool", "request_changes", Resumed),
        ("ask_user", "submit", Resumed),
        ("tool", "abandon", Ambiguous),
        ("tool", "cancel", Ambiguous),
        ("tool", "something_else", Ambiguous),
        ("ask_user", "", Ambiguous),
    ];
    for (kind, decision, expected) in table {
        assert_eq!(
            wait_resolution(kind, decision),
            expected,
            "kind {kind}, decision {decision}"
        );
    }
}

/// A sender that accepts and drops every frame.
struct Discard;

impl WsSender for Discard {
    fn send(&self, _frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

/// Connects a client and binds it to `conversation` the way its heartbeat does.
async fn heartbeat(runtime: &ChatRuntime, connection: WsConnectionId, conversation: &str) {
    runtime.register_conversation(
        conversation.to_owned(),
        LiveConversation {
            project_id: "10000000-0000-4000-8000-000000000001".to_owned(),
            session_id: SESSION.to_string(),
            last_activity: Utc::now(),
        },
    );
    let connection = WsConnection {
        id: connection,
        caller: Caller::BreakGlass,
        sender: Arc::new(Discard),
    };
    assert!(runtime.connected(&connection).await.is_ok());
    runtime
        .handle(
            &connection,
            "heartbeat",
            json!({"type": "heartbeat", "conversation_id": conversation}),
        )
        .await
        .expect("heartbeat dispatch completes");
}

/// Connects a client that is bound to no conversation yet.
async fn connect(runtime: &ChatRuntime, connection: WsConnectionId, caller: Caller) {
    let connection = WsConnection {
        id: connection,
        caller,
        sender: Arc::new(Discard),
    };
    assert!(runtime.connected(&connection).await.is_ok());
}

/// As in Python (`server.py` `_handle_connection`), a confined browser starts bound to the
/// session of its credential. One confined to a project alone is unbound and hears every session.
#[tokio::test]
async fn held_tool_frame_follows_the_session_of_a_confined_browser() {
    const PROJECT: &str = "10000000-0000-4000-8000-000000000001";
    const OTHER_PROJECT: &str = "20000000-0000-4000-8000-000000000002";
    let runtime = Arc::new(ChatRuntime::default());
    runtime.register_conversation(
        SESSION.to_string(),
        LiveConversation {
            project_id: PROJECT.to_owned(),
            session_id: SESSION.to_string(),
            last_activity: Utc::now(),
        },
    );
    let confined = |project: &str, session: Option<Uuid>| {
        Caller::BrowserConfined(Confinement {
            user_id: "user".to_owned(),
            project_id: project.to_owned(),
            session_id: session.map(|session| session.to_string()),
            run_id: None,
            expires_at: i64::MAX,
        })
    };
    // The three clients of the broker double; none has opened a conversation.
    connect(&runtime, UNSET, confined(OTHER_PROJECT, None)).await;
    connect(&runtime, EQUAL, confined(PROJECT, Some(SESSION))).await;
    connect(&runtime, OTHER, confined(PROJECT, Some(OTHER_SESSION))).await;

    let connections = Connections::new(false);
    let lookup: Arc<dyn ConversationLookup> = runtime;
    let frames = PendingToolFrames::new(connections.clone(), Some(lookup));
    let frame = frame();
    frames.publish(SESSION, &frame);
    assert_eq!(
        connections.published(),
        vec![(frame.to_string(), vec![UNSET, EQUAL])]
    );
}

/// The broker can send to a client before the runtime knows its caller. Such a client gets no
/// frame: it could be confined to another session.
#[tokio::test]
async fn held_tool_frame_skips_a_client_the_runtime_does_not_know() {
    let runtime = Arc::new(ChatRuntime::default());
    connect(&runtime, UNSET, Caller::BreakGlass).await;

    let connections = Connections::new(false);
    let lookup: Arc<dyn ConversationLookup> = runtime;
    let frames = PendingToolFrames::new(connections.clone(), Some(lookup));
    let frame = frame();
    frames.publish(SESSION, &frame);
    assert_eq!(
        connections.published(),
        vec![(frame.to_string(), vec![UNSET])]
    );
}

/// B1 with the production lookup: the web chat runtime's bindings select Python's recipients.
/// The unbound client and the one bound to the session receive the frame; the client bound to an
/// empty conversation does not, because its conversation is `Some("")`, never unset.
#[tokio::test]
async fn chat_runtime_lookup_keeps_an_empty_conversation_out() {
    let runtime = Arc::new(ChatRuntime::default());
    connect(&runtime, UNSET, Caller::BreakGlass).await;
    heartbeat(&runtime, EQUAL, &SESSION.to_string()).await;
    heartbeat(&runtime, OTHER, "").await;
    assert!(runtime.conversation(&SESSION.to_string()).is_some());

    let connections = Connections::new(false);
    let lookup: Arc<dyn ConversationLookup> = runtime;
    let frames = PendingToolFrames::new(connections.clone(), Some(lookup));
    let frame = frame();
    frames.publish(SESSION, &frame);
    assert_eq!(
        connections.published(),
        vec![(frame.to_string(), vec![UNSET, EQUAL])]
    );
}
