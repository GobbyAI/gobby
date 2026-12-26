use gobby_core::family::websocket::{WsDisconnectReason, WsLifecyclePort};

use super::*;
use crate::ws_turn::{TurnOwner, TurnUsage};

pub(in crate::hosts::tests) const PANIC_AFTER_OUTPUT: &str = "panic-after-output";
pub(in crate::hosts::tests) const PANIC_PAYLOAD: &str = "private fixture panic payload";

struct PendingDone(Arc<Output>);

impl WsSender for PendingDone {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        let done = matches!(&frame, WsFrame::Text(text)
            if serde_json::from_str::<Value>(text).expect("chat frame")["done"] == true);
        let receipt = self.0.send(frame);
        if done {
            Box::pin(std::future::pending())
        } else {
            receipt
        }
    }

    fn close(&self, code: u16, reason: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        self.0.close(code, reason)
    }
}

#[tokio::test]
async fn pending_web_done_receipt_does_not_delay_history_usage_or_idle() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let pool = Arc::new(pool);
    let mut rig = Rig::new();
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    let host: Arc<dyn TurnHost> = rig.hosts.clone();
    let mut request = request("claude");
    request.request_id = lifecycle::ORPHAN_CANCEL.into();
    *rig.fake.completion.lock().unwrap() = Some(TurnCompletion {
        sdk_session_id: String::new(),
        tool_calls_count: 0,
        usage: Some(TurnUsage {
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
            input_tokens: Some(11),
            output_tokens: Some(3),
            total_input_tokens: Some(11),
        }),
        context_window: None,
        duration_ms: None,
    });
    let receipt = rig
        .runtime
        .launch_turn(
            &host,
            ID.into(),
            request,
            Arc::new(PendingDone(rig.output.clone())),
            TurnOwner::Connection(rig.connection.id),
        )
        .await
        .expect("fixture turn starts");
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
    rig.fake.finish.notify_one();
    assert!(matches!(
        tokio::time::timeout(WAIT, receipt).await?,
        Ok(Ok(()))
    ));
    assert_eq!(
        rig.frames()
            .iter()
            .filter(|frame| frame["done"] == true)
            .count(),
        1
    );
    let history = store::history(&pool, SESSION, 0, 10).await?;
    assert_eq!(history.messages.len(), 2);
    assert_eq!(history.messages[1].content, "ready to stop");
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT status, usage_output_tokens::bigint FROM sessions WHERE id = $1",
            &[&Uuid::parse_str(SESSION)?],
        )
        .await?;
    assert_eq!(row.try_get::<_, String>(0)?, "idle");
    assert_eq!(row.try_get::<_, i64>(1)?, 3);
    Ok(())
}

#[tokio::test]
async fn completion_after_last_socket_rebinds_still_saves_history_usage_and_idle() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let pool = Arc::new(pool);
    let mut rig = Rig::new();
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    *rig.fake.completion.lock().unwrap() = Some(TurnCompletion {
        sdk_session_id: "finished-without-recipients".into(),
        tool_calls_count: 0,
        usage: Some(TurnUsage {
            input_tokens: None,
            output_tokens: Some(3),
            total_input_tokens: None,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
        }),
        context_window: None,
        duration_ms: None,
    });
    let host: Arc<dyn TurnHost> = rig.hosts.clone();
    let mut request = request("claude");
    request.request_id = lifecycle::ORPHAN_CANCEL.into();
    let receipt = rig
        .runtime
        .launch_turn(
            &host,
            ID.into(),
            request,
            rig.connection.sender.clone(),
            TurnOwner::Connection(rig.connection.id),
        )
        .await
        .expect("fixture turn starts");
    rig.receive_frames(&mut Vec::new(), |frame| frame["content"] == "ready to stop")
        .await?;
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
    let mut other = rig.runtime.conversation(ID).context("live conversation")?;
    other.session_id = "22222222-0000-4000-8000-000000000099".into();
    rig.runtime.register_conversation("other".into(), other);
    rig.runtime
        .handle(
            &rig.connection,
            "heartbeat",
            json!({"conversation_id": "other"}),
        )
        .await
        .expect("peer can bind its new conversation");
    assert_eq!(
        rig.runtime
            .connection_conversation_id(rig.connection.id)
            .as_deref(),
        Some("other")
    );
    rig.fake.finish.notify_one();
    assert!(tokio::time::timeout(WAIT, receipt).await??.is_ok());

    let history = store::history(&pool, SESSION, 0, 10).await?;
    assert_eq!(history.messages.len(), 2);
    assert_eq!(history.messages[1].content, "ready to stop");
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT status, external_id, usage_output_tokens::bigint FROM sessions WHERE id = $1",
            &[&Uuid::parse_str(SESSION)?],
        )
        .await?;
    assert_eq!(row.try_get::<_, &str>(0)?, "idle");
    assert_eq!(row.try_get::<_, &str>(1)?, "finished-without-recipients");
    assert_eq!(row.try_get::<_, i64>(2)?, 3);
    let frames = rig.frames();
    rig.start().await;
    assert!(
        frames.is_empty(),
        "old turn reached rebound socket: {frames:?}"
    );
    Ok(())
}

#[tokio::test]
async fn disconnect_during_stream_saves_partial_before_the_successor() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let pool = Arc::new(pool);
    let mut rig = Rig::new();
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    rig.send("chat_message", lifecycle::ORPHAN_CANCEL).await;
    rig.receive_frames(&mut Vec::new(), |frame| frame["content"] == "ready to stop")
        .await?;
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
    rig.runtime
        .disconnected(&rig.connection, WsDisconnectReason::SocketClose)
        .await
        .expect("disconnect settles the old turn");
    assert!(
        rig.runtime
            .connection_conversation_id(rig.connection.id)
            .is_none()
    );
    assert!(rig.frames().is_empty());
    rig.connection.id = WsConnectionId::new(2);
    rig.start().await;

    let history = store::history(&pool, SESSION, 0, 10).await?;
    let contents: Vec<_> = history
        .messages
        .iter()
        .map(|row| row.content.as_str())
        .collect();
    assert_eq!(contents, ["hello", "ready to stop", "hello"]);
    Ok(())
}

#[tokio::test]
async fn provider_panic_keeps_the_partial_reply_and_finishes_idle() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let pool = Arc::new(pool);
    let mut rig = Rig::new();
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    let host: Arc<dyn TurnHost> = rig.hosts.clone();
    let mut request = request("claude");
    request.request_id = PANIC_AFTER_OUTPUT.into();
    let receipt = rig
        .runtime
        .launch_turn(
            &host,
            ID.into(),
            request,
            rig.connection.sender.clone(),
            TurnOwner::Connection(rig.connection.id),
        )
        .await
        .expect("fixture turn starts");
    assert!(
        matches!(tokio::time::timeout(WAIT, receipt).await?, Ok(Ok(()))),
        "the turn owner must finalize after the provider unwinds"
    );
    let frames = rig.frames();
    assert!(
        frames
            .iter()
            .all(|frame| !frame.to_string().contains(PANIC_PAYLOAD))
    );
    let mut terminal = frames.iter().filter(|frame| {
        frame["done"] == true || matches!(frame["type"].as_str(), Some("error" | "chat_error"))
    });
    let error = terminal
        .next()
        .context("panic must send a terminal frame")?;
    assert_eq!(error["type"], "chat_error");
    assert_eq!(error["code"], "INTERNAL_ERROR");
    assert_eq!(
        error["error"],
        "An error occurred. Check daemon logs for details."
    );
    assert_eq!(error["request_id"], PANIC_AFTER_OUTPUT);
    assert!(terminal.next().is_none());

    let history = store::history(&pool, SESSION, 0, 10).await?;
    let saved: Vec<_> = history
        .messages
        .iter()
        .map(|message| (message.role.as_str(), message.content.as_str()))
        .collect();
    assert_eq!(saved, [("user", SECRET), ("assistant", "ready to stop")]);
    let status: String = pool
        .get()
        .await?
        .query_one(
            "SELECT status FROM sessions WHERE id = $1",
            &[&Uuid::parse_str(SESSION)?],
        )
        .await?
        .try_get(0)?;
    assert_eq!(status, "idle");
    Ok(())
}

#[tokio::test]
async fn fresh_runtime_accepts_a_message_on_a_row_left_active_by_an_old_process() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let pool = Arc::new(pool);
    let mut rig = Rig::new();
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    rig.start().await;
    assert_history(&pool, "hello").await?;
    rig.send("stop_chat", TURN).await;
    Ok(())
}

#[tokio::test]
async fn explicit_context_reaches_only_its_own_prompt_and_stays_out_of_history() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let pool = Arc::new(pool);
    let mut rig = Rig::new();
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    rig.runtime
        .handle(
            &rig.connection,
            "chat_message",
            json!({
                "type": "chat_message", "conversation_id": ID, "request_id": TURN,
                "content": "hello", "inject_context": "ephemeral fixture context",
            }),
        )
        .await
        .expect("context request handled");
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
    rig.fake.finish.notify_one();
    rig.receive_frames(&mut Vec::new(), |frame| frame["done"] == true)
        .await?;
    rig.send("chat_message", "next").await;
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
    let prompts = rig.fake.prompts.lock().unwrap().clone();
    assert_eq!(
        prompts,
        [
            "<gobby-context>\nephemeral fixture context\n</gobby-context>",
            "",
        ]
    );
    let history = store::history(&pool, SESSION, 0, 10).await?;
    assert_eq!(history.messages.len(), 2);
    assert!(
        history
            .messages
            .iter()
            .all(|message| message.content == "hello")
    );
    rig.send("stop_chat", "next").await;
    Ok(())
}

#[tokio::test]
async fn a_forged_session_selector_has_no_provider_or_storage_effect() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let pool = Arc::new(pool);
    const FOREIGN_SESSION: &str = "22222222-0000-4000-8000-000000000099";
    let foreign_id = Uuid::parse_str(FOREIGN_SESSION)?;
    pool.get().await?.batch_execute(
        "INSERT INTO projects (id, name) VALUES ('22222222-0000-4000-8000-000000000098', 'foreign');
         INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num, status, session_type, model)
         VALUES ('22222222-0000-4000-8000-000000000099', 'foreign-fixture', 'fa891f34-4c7d-40e9-9257-ba4a0f340dea',
                 'claude', '22222222-0000-4000-8000-000000000098', 1, 'idle', 'web_chat', 'foreign-model');",
    ).await?;
    let message = store::NewMessage {
        conversation_id: FOREIGN_SESSION,
        role: "assistant",
        content: "foreign history",
        seq: None,
        tool_calls: None,
        content_blocks: None,
        metadata: None,
    };
    store::save(&pool, &message).await?;
    let mut rig = Rig::new();
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    rig.runtime
        .handle(
            &rig.connection,
            "chat_message",
            json!({
                "type": "chat_message", "conversation_id": ID, "request_id": "forged",
                "session_id": FOREIGN_SESSION, "content": "hello", "model": "forged-model",
            }),
        )
        .await
        .expect("forged request handled");
    let frames = rig.frames();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0]["type"], "error");
    assert_eq!(frames[0]["request_id"], "forged");
    assert!(
        !rig.fake
            .calls()
            .iter()
            .any(|call| call.starts_with("start "))
    );
    assert_empty_history(&pool).await?;
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT status, model FROM sessions WHERE id = $1",
            &[&foreign_id],
        )
        .await?;
    assert_eq!(row.try_get::<_, String>(0)?, "idle");
    assert_eq!(row.try_get::<_, String>(1)?, "foreign-model");
    let history = store::history(&pool, FOREIGN_SESSION, 0, 10).await?;
    assert_eq!(history.messages.len(), 1);
    assert_eq!(history.messages[0].content, "foreign history");
    Ok(())
}
