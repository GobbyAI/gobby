use super::*;
use crate::ws_turn::TurnOwner;

pub(in crate::hosts::tests) const PANIC_AFTER_OUTPUT: &str = "panic-after-output";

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
    assert!(prompts[0].contains("ephemeral fixture context"));
    assert!(!prompts[1].contains("ephemeral fixture context"));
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
    let mut rig = Rig::new();
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    rig.runtime
        .handle(
            &rig.connection,
            "chat_message",
            json!({
                "type": "chat_message", "conversation_id": ID, "request_id": "forged",
                "session_id": "22222222-0000-4000-8000-000000000099", "content": "hello",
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
    assert_empty_history(&pool).await
}
