//! Hub rows for the web chat's answers to a stored tool, and its replay on reconnect.

use std::sync::{Arc, Mutex, PoisonError};

use anyhow::{Context as _, Result, anyhow};
use chrono::Utc;
use gobby_chat::ws_decisions::{
    ChatDecision, DecisionError, DecisionHost, DecisionOutcome, DecisionRequest, ToolDecision,
};
use gobby_chat::ws_heartbeat::{ChatRuntime, LiveConversation};
use gobby_chat::ws_reconnect::{ReconnectHost, ReconnectSnapshot};
use gobby_chat::ws_turn::TurnIdentity;
use gobby_core::admission::{Caller, Confinement};
use gobby_core::family::websocket::{
    WsConnection, WsFrame, WsLifecyclePort, WsSendRefused, WsSender,
};
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use uuid::Uuid;

use super::answers::{StartSlot, StoredDecisions, StoredReconnect};
use super::db_tests::{Fixture, OTHER_SESSION, SESSION, spawn_waiter};
use super::startup::WebChatStart;
use super::tests::{Bindings, Connections, UNSET};
use super::{NewInteraction, PendingInteractionStore};

const PROJECT: &str = "10000000-0000-4000-8000-000000000001";
const OTHER_PROJECT: &str = "20000000-0000-4000-8000-000000000002";
const CONVERSATION: &str = "fixture-conversation";

/// The chat runtime's own host, which gives every request the same answer.
struct Inner(DecisionOutcome);

impl DecisionHost for Inner {
    fn resolve<'a>(
        &'a self,
        _caller: &'a Caller,
        _request: DecisionRequest<'a>,
    ) -> BoxFut<'a, Result<DecisionOutcome, DecisionError>> {
        Box::pin(async { Ok(self.0.clone()) })
    }
}

/// The chat runtime's own reconnect host with nothing pending.
struct NoSnapshot;

impl ReconnectHost for NoSnapshot {
    fn pending<'a>(&'a self, _target: &'a TurnIdentity) -> BoxFut<'a, Option<ReconnectSnapshot>> {
        Box::pin(async { None })
    }
}

/// The chat runtime's own reconnect host with these interactions live.
struct Live(Vec<Value>);

impl ReconnectHost for Live {
    fn pending<'a>(&'a self, target: &'a TurnIdentity) -> BoxFut<'a, Option<ReconnectSnapshot>> {
        Box::pin(async {
            Some(ReconnectSnapshot {
                target: target.clone(),
                plan: None,
                interactions: self.0.clone(),
            })
        })
    }
}

fn target(project: &str, session: Uuid) -> TurnIdentity {
    TurnIdentity {
        conversation_id: CONVERSATION.to_owned(),
        project_id: project.to_owned(),
        session_id: session.to_string(),
    }
}

/// Keeps every text frame a client is sent.
#[derive(Default)]
struct Received(Mutex<Vec<Value>>);

impl Received {
    fn frames(&self) -> Vec<Value> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl WsSender for Received {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async move {
            if let WsFrame::Text(body) = frame {
                self.0
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(serde_json::from_str(&body).expect("a JSON frame"));
            }
            Ok(())
        })
    }

    fn close(&self, _code: u16, _reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

fn confined(project: &str) -> Caller {
    Caller::BrowserConfined(Confinement {
        user_id: "fixture-user".to_owned(),
        project_id: project.to_owned(),
        session_id: None,
        run_id: None,
        expires_at: i64::MAX,
    })
}

/// A started store behind the slot, as serve fills it.
async fn started(db: &Fixture) -> Result<(StartSlot, Arc<PendingInteractionStore>)> {
    let start = WebChatStart::new(
        Arc::clone(&db.pool),
        Connections::new(false),
        Some(Bindings::new()),
        db.turns.clone(),
        None,
    );
    start.run().await?;
    let store = Arc::clone(&start.bound().context("the start is bound")?.store);
    let slot = StartSlot::default();
    slot.set(start)
        .map_err(|_| anyhow!("the slot was already filled"))?;
    Ok((slot, store))
}

/// Holds one tool of [`SESSION`] in the started store.
async fn create_tool(store: &Arc<PendingInteractionStore>) -> Result<Uuid> {
    let payload = json!({"tool_name": "Bash", "arguments": {"command": "ls"}});
    Ok(store
        .create(NewInteraction {
            session_id: SESSION,
            kind: "tool",
            provider: "agy",
            tool_name: Some("Bash"),
            payload: &payload,
            timeout_seconds: 300,
        })
        .await?
        .detach())
}

/// One tool answer from a conversation of `session`, as the chat runtime hands it on.
async fn answer(
    host: &StoredDecisions,
    caller: &Caller,
    session: Uuid,
    interaction: Uuid,
    decision: ToolDecision,
) -> Result<DecisionOutcome> {
    host.resolve(
        caller,
        DecisionRequest {
            connection_id: UNSET,
            project_id: PROJECT,
            session_id: &session.to_string(),
            conversation_id: Some(CONVERSATION),
            decision: ChatDecision::Tool {
                tool_call_id: &interaction.to_string(),
                decision,
            },
        },
    )
    .await
    .map_err(|error| anyhow!("the decision failed: {}", error.code))
}

/// Python stores the same three words, and the hook lane denies everything but the approvals.
#[tokio::test]
async fn serial_db_a_stored_tool_is_answered_through_the_decision_host() -> Result<()> {
    let db = Fixture::new().await?;
    let (slot, store) = started(&db).await?;
    let host = StoredDecisions::new(Arc::new(Inner(DecisionOutcome::NotPending)), slot);
    for (decision, word) in [
        (ToolDecision::Approve, "approve"),
        (ToolDecision::ApproveAlways, "approve_always"),
        (ToolDecision::Reject, "reject"),
    ] {
        let id = create_tool(&store).await?;
        let waiter = spawn_waiter(&store, id).await;
        let outcome = answer(&host, &Caller::BreakGlass, SESSION, id, decision).await?;
        assert_eq!(outcome, DecisionOutcome::Quiet, "{word}");
        assert_eq!(waiter.await?, json!({"decision": word, "response": null}));
    }
    Ok(())
}

/// Stricter than Python, which resolves any interaction id from any live conversation.
#[tokio::test]
async fn serial_db_an_answer_outside_the_session_leaves_the_row_pending() -> Result<()> {
    let db = Fixture::new().await?;
    let (slot, store) = started(&db).await?;
    let host = StoredDecisions::new(Arc::new(Inner(DecisionOutcome::NotPending)), slot);
    let id = create_tool(&store).await?;
    for (caller, session) in [
        (Caller::BreakGlass, OTHER_SESSION),
        (confined(OTHER_PROJECT), SESSION),
    ] {
        let outcome = answer(&host, &caller, session, id, ToolDecision::Approve).await?;
        assert_eq!(outcome, DecisionOutcome::NotPending);
        assert_eq!(db.row(id).await?.0, "pending");
    }
    // The same confined caller in its own project may answer: the project caused the refusal.
    let outcome = answer(
        &host,
        &confined(PROJECT),
        SESSION,
        id,
        ToolDecision::Approve,
    )
    .await?;
    assert_eq!(outcome, DecisionOutcome::Quiet);
    assert_eq!(db.row(id).await?.0, "resolved");
    Ok(())
}

/// An entry the chat runtime's own host answers never reaches the store.
#[tokio::test]
async fn serial_db_the_inner_hosts_answer_leaves_the_store_untouched() -> Result<()> {
    let db = Fixture::new().await?;
    let (slot, store) = started(&db).await?;
    let host = StoredDecisions::new(Arc::new(Inner(DecisionOutcome::Quiet)), slot);
    let id = create_tool(&store).await?;
    let outcome = answer(
        &host,
        &Caller::BreakGlass,
        SESSION,
        id,
        ToolDecision::Approve,
    )
    .await?;
    assert_eq!(outcome, DecisionOutcome::Quiet);
    assert_eq!(db.row(id).await?.0, "pending");
    Ok(())
}

/// Through the chat runtime itself: a client that reconnects is shown the held tool, and a
/// confined one is not.
#[tokio::test]
async fn serial_db_reconnect_replays_a_stored_tool_to_unconfined_clients() -> Result<()> {
    let db = Fixture::new().await?;
    let (slot, store) = started(&db).await?;
    let id = create_tool(&store).await?;
    let runtime = ChatRuntime::default()
        .with_reconnect_host(Arc::new(StoredReconnect::new(Arc::new(NoSnapshot), slot)));
    runtime.register_conversation(
        CONVERSATION.to_owned(),
        LiveConversation {
            project_id: PROJECT.to_owned(),
            session_id: SESSION.to_string(),
            last_activity: Utc::now(),
        },
    );
    let mut replayed = Vec::new();
    for caller in [Caller::BreakGlass, confined(PROJECT)] {
        let client = Arc::new(Received::default());
        runtime
            .connected(&WsConnection {
                id: UNSET,
                caller,
                sender: client.clone(),
            })
            .await
            .map_err(|_| anyhow!("the client connects"))?;
        replayed.push(client.frames());
    }
    let [unconfined, confined] = replayed.as_slice() else {
        anyhow::bail!("two clients connected");
    };
    let [frame] = unconfined.as_slice() else {
        anyhow::bail!("one replayed frame, got {unconfined:?}");
    };
    assert_eq!(frame["type"], "tool_status");
    assert_eq!(frame["conversation_id"], CONVERSATION);
    assert_eq!(frame["tool_call_id"], id.to_string());
    assert_eq!(frame["status"], "pending_approval");
    assert_eq!(frame["tool_name"], "Bash");
    assert_eq!(frame["arguments"], json!({"command": "ls"}));
    assert!(confined.is_empty(), "a confined client gets no replay");
    Ok(())
}

/// A stored question is replayed beside the tool, each interaction once with the live item
/// winning, and only for the session and project that hold them.
#[tokio::test]
async fn serial_db_reconnect_merges_the_stored_rows_of_its_own_session() -> Result<()> {
    let db = Fixture::new().await?;
    let (slot, store) = started(&db).await?;
    let tool = create_tool(&store).await?;
    let questions = json!([{"question": "Which branch?"}]);
    let question = store
        .create(NewInteraction {
            session_id: SESSION,
            kind: "ask_user",
            provider: "agy",
            tool_name: None,
            payload: &json!({"questions": questions}),
            timeout_seconds: 300,
        })
        .await?
        .detach();
    let live = json!({"interaction_id": tool.to_string(), "kind": "tool", "tool_name": "Live"});
    let host = StoredReconnect::new(Arc::new(Live(vec![live.clone()])), Arc::clone(&slot));
    let snapshot = host
        .pending(&target(PROJECT, SESSION))
        .await
        .context("the session has pending items")?;
    let [first, second] = snapshot.interactions.as_slice() else {
        anyhow::bail!("two interactions, got {:?}", snapshot.interactions);
    };
    assert_eq!(*first, live);
    assert_eq!(second["interaction_id"], question.to_string());
    assert_eq!(second["kind"], "ask_user");
    assert_eq!(second["questions"], questions);

    let stored_only = StoredReconnect::new(Arc::new(NoSnapshot), slot);
    for foreign in [
        target(PROJECT, OTHER_SESSION),
        target(OTHER_PROJECT, SESSION),
    ] {
        assert!(stored_only.pending(&foreign).await.is_none(), "{foreign:?}");
    }
    Ok(())
}

/// Before serve fills the slot, a client still gets what the chat runtime itself holds.
#[tokio::test]
async fn reconnect_without_a_start_keeps_the_live_items() {
    let live = json!({"interaction_id": "live", "kind": "tool"});
    let host = StoredReconnect::new(Arc::new(Live(vec![live.clone()])), StartSlot::default());
    let snapshot = host.pending(&target(PROJECT, SESSION)).await;
    assert_eq!(
        snapshot.map(|snapshot| snapshot.interactions),
        Some(vec![live])
    );
}
