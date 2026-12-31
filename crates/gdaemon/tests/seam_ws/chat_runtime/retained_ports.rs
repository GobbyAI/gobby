use std::sync::Mutex;

use gobby_chat::turn_output::TurnStreamError;
use gobby_chat::ws_decisions::{
    ChatDecision, DecisionError, DecisionHost, DecisionOutcome, DecisionRequest,
};
use gobby_chat::ws_turn::{
    TurnCompletion, TurnEnd, TurnHost, TurnOutput, TurnRequest, TurnSession,
};
use gobby_core::admission::Caller;
use tokio::sync::Notify;

use super::*;

async fn send(public: &mut Public, frame: Value) {
    public.send(Message::text(frame.to_string())).await;
}

#[tokio::test]
async fn leg_free_chat_serves_configuration_and_observation_frames() {
    let chat = Arc::new(ChatRuntime::default());
    let mut door = ChatDoor::start(Door::LegFree, Some(Arc::clone(&chat))).await;
    let (mut public, _) = door.open(false, &[]).await;

    let cases = [
        (
            json!({"type":"set_agent","conversation_id":FIRST_CHAT,"agent_name":"default"}),
            "agent_changed",
            "agent_name",
            "default",
        ),
        (
            json!({"type":"set_project","conversation_id":FIRST_CHAT,"project_id":FIXTURE_PROJECT}),
            "project_switched",
            "new_project_id",
            FIXTURE_PROJECT,
        ),
        (
            json!({"type":"set_provider","conversation_id":FIRST_CHAT,"provider":"codex"}),
            "provider_switched",
            "provider",
            "codex",
        ),
        (
            json!({"type":"set_worktree","conversation_id":FIRST_CHAT}),
            "error",
            "message",
            "set_worktree requires worktree_path or worktree_id",
        ),
        (
            json!({"type":"attach_to_session"}),
            "error",
            "message",
            "attach_to_session requires session_id",
        ),
        (
            json!({"type":"detach_from_session","session_id":FIXTURE_SESSION}),
            "detach_from_session_result",
            "session_id",
            FIXTURE_SESSION,
        ),
        (
            json!({"type":"continue_in_chat"}),
            "error",
            "message",
            "continue_in_chat requires source_session_id",
        ),
        (
            json!({"type":"send_to_cli_session","session_id":FIXTURE_SESSION}),
            "error",
            "message",
            "send_to_cli_session requires session_id and content or attachments",
        ),
    ];
    for (frame, reply_type, field, expected) in cases {
        let kind = frame["type"].as_str().unwrap().to_owned();
        send(&mut public, frame).await;
        let reply = read_json(&mut public, &kind).await;
        assert_eq!(reply["type"], reply_type, "{kind}: {reply}");
        assert_eq!(reply[field], expected, "{kind}: {reply}");
    }

    send(
        &mut public,
        json!({"type":"set_mode","conversation_id":FIRST_CHAT,"mode":"plan"}),
    )
    .await;
    within("served set_mode stages the intended mode", async {
        loop {
            if chat
                .pending_configuration(FIRST_CHAT)
                .and_then(|pending| pending.mode)
                .as_deref()
                == Some("plan")
            {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await;
    assert_queue_drained(&mut public, None).await;
    door.bridge.shutdown(1).await;
}

#[derive(Default)]
struct Decisions(Mutex<Vec<(&'static str, String)>>);

impl DecisionHost for Decisions {
    fn resolve<'a>(
        &'a self,
        _caller: &'a Caller,
        request: DecisionRequest<'a>,
    ) -> BoxFut<'a, Result<DecisionOutcome, DecisionError>> {
        Box::pin(async move {
            assert_eq!(request.conversation_id, Some(FIRST_CHAT));
            assert_eq!(request.project_id, FIXTURE_PROJECT);
            assert_eq!(request.session_id, FIXTURE_SESSION);
            let (kind, id) = match request.decision {
                ChatDecision::Answer { tool_call_id, .. } => ("answer", tool_call_id),
                ChatDecision::Tool { tool_call_id, .. } => ("tool", tool_call_id),
                ChatDecision::Plan { tool_call_id, .. } => ("plan", tool_call_id.unwrap()),
            };
            self.0.lock().unwrap().push((kind, id.to_owned()));
            Ok(DecisionOutcome::Quiet)
        })
    }
}

#[tokio::test]
async fn leg_free_chat_dispatches_quiet_decisions_to_the_live_conversation() {
    let decisions = Arc::new(Decisions::default());
    let chat = Arc::new(ChatRuntime::default().with_decision_host(decisions.clone()));
    chat.register_conversation(
        FIRST_CHAT.to_owned(),
        LiveConversation {
            project_id: FIXTURE_PROJECT.to_owned(),
            session_id: FIXTURE_SESSION.to_owned(),
            last_activity: DateTime::<Utc>::UNIX_EPOCH,
        },
    );
    let mut door = ChatDoor::start(Door::LegFree, Some(chat)).await;
    let (mut public, _) = door.open(false, &[FIRST_CHAT]).await;
    for frame in [
        json!({"type":"ask_user_response","conversation_id":FIRST_CHAT,"tool_call_id":"question","answers":{"Which?":"One"}}),
        json!({"type":"tool_approval_response","conversation_id":FIRST_CHAT,"tool_call_id":"permission","decision":"approve"}),
        json!({"type":"plan_approval_response","conversation_id":FIRST_CHAT,"tool_call_id":"plan-review","decision":"request_changes","feedback":"Add a check"}),
    ] {
        send(&mut public, frame).await;
    }
    assert_queue_drained(&mut public, None).await;
    assert_eq!(
        *decisions.0.lock().unwrap(),
        [
            ("answer", "question".to_owned()),
            ("tool", "permission".to_owned()),
            ("plan", "plan-review".to_owned()),
        ]
    );
    door.bridge.shutdown(1).await;
}

#[derive(Default)]
struct Turns {
    started: Notify,
    ended: Mutex<Vec<(String, TurnEnd)>>,
}

impl TurnHost for Turns {
    fn resolve<'a>(
        &'a self,
        conversation: &'a str,
        _session_hint: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<TurnIdentity>, String>> {
        Box::pin(async move {
            assert_eq!(conversation, FIRST_CHAT);
            Ok(Some(TurnIdentity {
                conversation_id: conversation.to_owned(),
                project_id: FIXTURE_PROJECT.to_owned(),
                session_id: FIXTURE_SESSION.to_owned(),
            }))
        })
    }

    fn prepare<'a>(&'a self, request: &'a TurnRequest) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            assert_eq!(request.content, "hold this turn");
            Ok(TurnSession {
                config: Default::default(),
                message_id: "held-message".to_owned(),
                session_ref: "fixture-session-ref".to_owned(),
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
            std::future::pending().await
        })
    }

    fn end<'a>(
        &'a self,
        target: &'a TurnIdentity,
        reason: TurnEnd,
    ) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async move {
            self.ended
                .lock()
                .unwrap()
                .push((target.conversation_id.clone(), reason));
            Ok(())
        })
    }
}

#[tokio::test]
async fn leg_free_chat_starts_stops_clears_and_deletes_native_turns() {
    let turns = Arc::new(Turns::default());
    let chat = Arc::new(ChatRuntime::default().with_turn_host(turns.clone()));
    chat.register_conversation(
        SECOND_CHAT.to_owned(),
        LiveConversation {
            project_id: FIXTURE_PROJECT.to_owned(),
            session_id: "second-session".to_owned(),
            last_activity: DateTime::<Utc>::UNIX_EPOCH,
        },
    );
    let mut door = ChatDoor::start(Door::LegFree, Some(Arc::clone(&chat))).await;
    let (mut public, _) = door.open(false, &[SECOND_CHAT]).await;
    send(
        &mut public,
        json!({"type":"chat_message","conversation_id":FIRST_CHAT,"request_id":"held-turn","content":"hold this turn","provider":"codex"}),
    )
    .await;
    within("native host starts the held turn", turns.started.notified()).await;
    assert_eq!(
        read_json(&mut public, "initial speech state").await["type"],
        "tts_status"
    );
    assert_eq!(
        read_json(&mut public, "restored turn mode").await["type"],
        "mode_changed"
    );
    let session = read_json(&mut public, "native session info").await;
    assert_eq!(session["type"], "session_info");
    assert_eq!(session["conversation_id"], FIRST_CHAT);

    send(
        &mut public,
        json!({"type":"stop_chat","conversation_id":FIRST_CHAT}),
    )
    .await;
    let stopped = read_json(&mut public, "native interrupted turn").await;
    assert_eq!(stopped["type"], "chat_stream");
    assert_eq!(stopped["request_id"], "held-turn");
    assert_eq!(stopped["done"], true);
    assert_eq!(stopped["interrupted"], true);

    for (kind, conversation, reply) in [
        ("clear_chat", FIRST_CHAT, "chat_cleared"),
        ("delete_chat", SECOND_CHAT, "chat_deleted"),
    ] {
        send(
            &mut public,
            json!({"type":kind,"conversation_id":conversation}),
        )
        .await;
        assert_eq!(
            read_json(&mut public, kind).await,
            json!({"type": reply, "conversation_id": conversation})
        );
        assert!(chat.conversation(conversation).is_none());
    }
    assert_queue_drained(&mut public, None).await;
    assert_eq!(
        *turns.ended.lock().unwrap(),
        [
            (FIRST_CHAT.to_owned(), TurnEnd::Stop),
            (FIRST_CHAT.to_owned(), TurnEnd::Clear),
            (SECOND_CHAT.to_owned(), TurnEnd::Delete),
        ]
    );
    door.bridge.shutdown(1).await;
}
