use gobby_core::admission::Confinement;

use crate::ws_turn::wake::WebChatWakeAdmission;

use super::*;

#[tokio::test]
async fn web_chat_wake_cleans_up_the_prepared_provider_after_target_replacement() {
    let rig = Rig::new();
    let original = target();
    let replacement = "22222222-0000-4000-8000-000000000002";
    rig.runtime.register_configured_conversation(
        ID.into(),
        crate::ws_heartbeat::LiveConversation {
            project_id: PROJECT.into(),
            session_id: SESSION.into(),
            last_activity: chrono::Utc::now(),
        },
        LiveConfig {
            provider: Some("claude".into()),
            ..LiveConfig::default()
        },
    );
    rig.fake.hold_start.store(true, Ordering::SeqCst);
    assert!(rig.runtime.queue_web_chat_wake_with_admission(
        original.clone(),
        WebChatWakeAdmission {
            fence: None,
            still_pending: Arc::new(|| Box::pin(async { true })),
        },
    ));
    tokio::time::timeout(WAIT, rig.fake.starting.notified())
        .await
        .expect("wake preparation entered the provider");

    {
        let mut state = rig.runtime.state();
        let (live, _) = state.conversations.get_mut(ID).expect("active binding");
        assert_eq!(live.session_id, original.session_id);
        live.session_id = replacement.into();
    }
    assert_eq!(
        rig.runtime.conversation(ID).unwrap().session_id,
        replacement
    );
    rig.fake.resume_start.notify_one();

    tokio::time::timeout(WAIT, rig.fake.stopped.notified())
        .await
        .expect("the original provider was stopped");
    assert!(rig.hosts.callbacks(&original).is_none());
    assert_eq!(
        rig.runtime.conversation(ID).unwrap().session_id,
        replacement
    );
}

#[tokio::test]
async fn web_chat_wake_is_refused_when_its_target_is_replaced_during_the_mailbox_check() {
    let rig = Rig::new();
    let original = target();
    let replacement = "22222222-0000-4000-8000-000000000002";
    rig.runtime.register_configured_conversation(
        ID.into(),
        crate::ws_heartbeat::LiveConversation {
            project_id: PROJECT.into(),
            session_id: SESSION.into(),
            last_activity: chrono::Utc::now(),
        },
        LiveConfig {
            provider: Some("claude".into()),
            ..LiveConfig::default()
        },
    );
    rig.fake.hold_start.store(true, Ordering::SeqCst);
    let checking = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let still_pending = Arc::new({
        let checking = checking.clone();
        let resume = resume.clone();
        move || -> BoxFut<'static, bool> {
            let checking = checking.clone();
            let resume = resume.clone();
            Box::pin(async move {
                checking.notify_one();
                resume.notified().await;
                true
            })
        }
    });
    assert!(rig.runtime.queue_web_chat_wake_with_admission(
        original.clone(),
        WebChatWakeAdmission {
            fence: None,
            still_pending,
        },
    ));
    tokio::time::timeout(WAIT, checking.notified())
        .await
        .expect("mailbox check started");

    {
        let mut state = rig.runtime.state();
        let (live, _) = state.conversations.get_mut(ID).expect("active binding");
        assert_eq!(live.session_id, original.session_id);
        live.session_id = replacement.into();
    }
    assert_eq!(
        rig.runtime.conversation(ID).unwrap().session_id,
        replacement
    );
    resume.notify_one();

    assert!(
        tokio::time::timeout(Duration::from_millis(100), rig.fake.starting.notified())
            .await
            .is_err(),
        "a wake for a replaced target must not start a provider"
    );
    let state = rig.runtime.state();
    assert!(state.pending_turns.is_empty());
    assert!(
        !state.web_chat_wakes.contains_key(&original),
        "the refused wake must leave the queue"
    );
}

#[tokio::test]
async fn caller_reset_preserves_peer_binding_and_requires_a_fresh_heartbeat_for_turn_output() {
    let rig = Rig::new();
    rig.send("chat_message", "reset-binding-warmup").await;
    rig.fake.finish.notify_one();
    rig.receive_frames(&mut Vec::new(), |frame| frame["done"] == true)
        .await
        .expect("warmup turn finishes");
    let peer = rig.bind_peer().await;
    let connection = WsConnection {
        id: WsConnectionId::new(2),
        caller: Caller::BreakGlass,
        sender: peer.clone(),
    };

    assert!(
        rig.runtime
            .reset_caller_conversation(&Caller::BreakGlass, ID)
            .await
            .expect("caller reset succeeds")
    );
    assert_eq!(
        rig.runtime
            .connection_conversation_id(connection.id)
            .as_deref(),
        Some(ID),
        "reset must keep the peer bound to its conversation"
    );
    {
        let state = rig.runtime.state();
        let binding = state
            .connections
            .get(&connection.id)
            .expect("peer remains bound");
        assert!(
            binding.delivery.is_none(),
            "reset must revoke turn delivery"
        );
    }

    rig.send("chat_message", lifecycle::ORPHAN_CANCEL).await;
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| frame["content"] == "ready to stop")
        .await
        .expect("owner receives the first post-reset chunk");
    assert!(
        peer.0.lock().unwrap().is_empty(),
        "peer received turn output before its heartbeat"
    );

    rig.runtime
        .handle(&connection, "heartbeat", json!({"conversation_id": ID}))
        .await
        .unwrap();
    rig.fake.finish.notify_one();
    rig.receive_frames(&mut frames, |frame| frame["done"] == true)
        .await
        .expect("post-reset turn finishes");
    assert!(
        peer.0.lock().unwrap().iter().any(|frame| {
            frame["request_id"] == lifecycle::ORPHAN_CANCEL && frame["done"] == true
        })
    );
}

#[tokio::test]
async fn launch_preserves_peer_binding_and_requires_a_fresh_heartbeat_for_turn_output() {
    let rig = Rig::new();
    rig.send("chat_message", "binding-warmup").await;
    rig.fake.finish.notify_one();
    rig.receive_frames(&mut Vec::new(), |frame| frame["done"] == true)
        .await
        .expect("warmup turn finishes");
    let peer = rig.bind_peer().await;
    let connection = WsConnection {
        id: WsConnectionId::new(2),
        caller: Caller::BreakGlass,
        sender: peer.clone(),
    };

    // Simulate loss of the live record while the peer socket remains connected.
    assert!(rig.runtime.state().conversations.remove(ID).is_some());
    rig.send("chat_message", lifecycle::ORPHAN_CANCEL).await;
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| frame["content"] == "ready to stop")
        .await
        .expect("owner receives the relaunched turn's first chunk");
    assert!(
        peer.0.lock().unwrap().is_empty(),
        "peer received turn output before its heartbeat"
    );
    assert_eq!(
        rig.runtime
            .connection_conversation_id(connection.id)
            .as_deref(),
        Some(ID),
        "launch must keep the peer bound to its conversation"
    );

    rig.runtime
        .handle(&connection, "heartbeat", json!({"conversation_id": ID}))
        .await
        .unwrap();
    rig.fake.finish.notify_one();
    rig.receive_frames(&mut frames, |frame| frame["done"] == true)
        .await
        .expect("relaunched turn finishes");
    assert!(
        peer.0.lock().unwrap().iter().any(|frame| {
            frame["request_id"] == lifecycle::ORPHAN_CANCEL && frame["done"] == true
        })
    );
}

#[tokio::test]
async fn a_stale_binding_cannot_grant_a_peers_missing_scope() {
    let rig = Rig::new();
    rig.send("chat_message", "scope-warmup").await;
    rig.fake.finish.notify_one();
    rig.receive_frames(&mut Vec::new(), |frame| frame["done"] == true)
        .await
        .expect("warmup turn finishes");
    let peer = rig.bind_peer().await;
    {
        let mut state = rig.runtime.state();
        let delivery = state
            .connections
            .get_mut(&WsConnectionId::new(2))
            .and_then(|binding| binding.delivery.as_mut())
            .expect("peer has a live binding");
        // Keep the prior binding while presenting a caller with a different session scope.
        delivery.caller = Caller::BrowserConfined(Confinement {
            user_id: "fixture-user".into(),
            project_id: PROJECT.into(),
            session_id: Some("other-session".into()),
            run_id: None,
            expires_at: i64::MAX,
        });
    }

    rig.send("chat_message", "owner-only").await;
    rig.fake.finish.notify_one();
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| frame["done"] == true)
        .await
        .expect("owner turn finishes");
    assert_eq!(frames.last().unwrap()["request_id"], "owner-only");
    let frames = peer.0.lock().unwrap();
    assert!(frames.is_empty(), "mismatched caller received {frames:?}");
}
