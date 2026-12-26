use super::super::storage;
use super::*;
use crate::hosts::state::StorageRole;
use crate::ws_turn::TurnUsage;
use gobby_core::postgres_pool::Pool;
use std::sync::atomic::AtomicUsize;

#[path = "turn_effort.rs"]
mod turn_effort;

async fn stored_model(pool: &Pool) -> Result<String, anyhow::Error> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT model FROM sessions WHERE id = $1",
            &[&Uuid::parse_str(SESSION)?],
        )
        .await?
        .try_get(0)?)
}

async fn seed_model(pool: &Pool, provider: &str) -> Result<(), anyhow::Error> {
    pool.get()
        .await?
        .execute(
            "UPDATE sessions SET source = $2, model = 'old' WHERE id = $1",
            &[&Uuid::parse_str(SESSION)?, &provider],
        )
        .await?;
    Ok(())
}

async fn send_model(rig: &Rig, provider: &str, request_id: &str) {
    send_selection(rig, provider, request_id, Some("new-model")).await;
}

async fn send_selection(rig: &Rig, provider: &str, request_id: &str, model: Option<&str>) {
    rig.runtime
        .handle(
            &rig.connection,
            "chat_message",
            json!({
                "type": "chat_message", "conversation_id": ID, "request_id": request_id,
                "content": "hello", "provider": provider, "model": model,
            }),
        )
        .await
        .expect("model request handled");
}

#[tokio::test]
async fn turn_switch_relaunches_before_prompt_and_writes_model_once() -> anyhow::Result<()> {
    let Some((_database, pool)) = storage::fixture().await? else {
        return Ok(());
    };
    seed_model(&pool, "agy").await?;
    let pool = Arc::new(pool);
    let (provider, mut rig) = rig();
    let original = prepare(&rig, "agy").await;
    let effects = Arc::new(AtomicUsize::new(0));
    let count = effects.clone();
    let idle = Arc::new(Notify::new());
    let idle_after_commit = idle.clone();
    rig.runtime = rig.runtime.with_turn_storage(
        pool.clone(),
        Some(Arc::new(move |effect| {
            count.fetch_add(1, Ordering::SeqCst);
            if effect
                .transition
                .is_some_and(|transition| transition.status == "idle")
            {
                idle_after_commit.notify_one();
            }
        })),
    );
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
    send_model(&rig, "agy", lifecycle::ORPHAN_CANCEL).await;
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;

    assert_eq!(provider.calls_to("switch new-model"), 1);
    assert_eq!(provider.launch_count(), 2);
    assert_retained(&rig, &original);
    {
        let launches = provider.launches.lock().unwrap();
        assert_eq!(launches[1].row_model.as_deref(), Some("new-model"));
        assert_eq!(launches[1].request_model.as_deref(), Some("new-model"));
    }
    assert_eq!(stored_model(&pool).await?, "new-model");
    assert_eq!(effects.load(Ordering::SeqCst), 1);

    rig.fake.finish.notify_one();
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| frame["done"] == true)
        .await?;
    tokio::time::timeout(WAIT, idle.notified()).await?;
    let switched: Vec<_> = frames
        .iter()
        .filter(|frame| frame["type"] == "model_switched")
        .collect();
    assert_eq!(
        switched,
        [&json!({"type":"model_switched", "conversation_id":ID,
                 "old_model":"old", "new_model":"new-model"})]
    );
    let owner = rig
        .hosts
        .storage_owner(&target())
        .expect("live storage owner");
    rig.hosts.end(&target(), TurnEnd::Clear).await.unwrap();
    assert!(
        owner
            .append(&pool, StorageRole::Assistant, "stale", None)
            .await?
            .is_none()
    );
    let history = crate::store::history(&pool, SESSION, 0, 10).await?;
    let messages: Vec<_> = history
        .messages
        .iter()
        .map(|message| message.content.as_str())
        .collect();
    assert_eq!(messages, ["hello", "ready to stop"]);
    let usage: i64 = pool
        .get()
        .await?
        .query_one(
            "SELECT usage_output_tokens::bigint FROM sessions WHERE id = $1",
            &[&Uuid::parse_str(SESSION)?],
        )
        .await?
        .try_get(0)?;
    assert_eq!(usage, 3);
    Ok(())
}

#[tokio::test]
async fn failed_turn_switch_keeps_the_old_model_and_delivers_the_prompt() -> anyhow::Result<()> {
    let Some((_database, pool)) = storage::fixture().await? else {
        return Ok(());
    };
    seed_model(&pool, "claude").await?;
    let pool = Arc::new(pool);
    let (provider, mut rig) = rig();
    let original = prepare(&rig, "claude").await;
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    rig.fake.switch_failed.store(true, Ordering::SeqCst);
    send_model(&rig, "claude", TURN).await;
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
    assert_eq!(provider.calls_to("switch new-model"), 1);
    assert_eq!(provider.launch_count(), 1);
    assert_retained(&rig, &original);
    assert_eq!(rig.hosts.live_model(&target()).as_deref(), Some("old"));
    assert_eq!(stored_model(&pool).await?, "old");

    rig.fake.finish.notify_one();
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| frame["done"] == true)
        .await?;
    assert!(frames.iter().any(|frame| {
        frame["message"] == "Failed to switch model. The previous model is still active."
            || frame["error"] == "Failed to switch model. The previous model is still active."
    }));
    assert!(!frames.iter().any(|frame| frame["type"] == "model_switched"));
    Ok(())
}

#[tokio::test]
async fn failed_second_prepare_leaves_no_prompt_or_history() -> anyhow::Result<()> {
    if let Some(model) = model_recovery(Some("new-model"), "new-model").await? {
        assert_eq!(model, "new-model");
    }
    Ok(())
}

#[tokio::test]
async fn omitted_model_after_failed_prepare_relaunches_the_previous_model() -> anyhow::Result<()> {
    if let Some(model) = model_recovery(None, "old").await? {
        assert_eq!(model, "old");
    }
    Ok(())
}

#[tokio::test]
async fn different_model_after_failed_prepare_relaunches_the_new_selection() -> anyhow::Result<()> {
    if let Some(model) = model_recovery(Some("third-model"), "third-model").await? {
        assert_eq!(model, "third-model");
    }
    Ok(())
}

#[tokio::test]
async fn cancelled_web_prepare_leaves_the_previous_model_ready_for_recovery() -> anyhow::Result<()>
{
    let (provider, rig) = rig();
    prepare(&rig, "agy").await;
    rig.hosts
        .switch_turn_model(&target(), "new-model")
        .await
        .unwrap();
    rig.fake.hold_start.store(true, Ordering::SeqCst);
    {
        let mut selected = request("agy");
        selected.model = Some("new-model".into());
        let preparing = rig.hosts.prepare_with_effort(&selected, None);
        tokio::pin!(preparing);
        tokio::time::timeout(WAIT, async {
            tokio::select! {
                () = rig.fake.starting.notified() => Ok(()),
                _ = &mut preparing => anyhow::bail!("prepare settled before the held start"),
            }
        })
        .await??;
    }
    assert_eq!(rig.hosts.live_model(&target()).as_deref(), Some("old"));
    rig.fake.hold_start.store(false, Ordering::SeqCst);
    rig.hosts
        .prepare_with_effort(&request("agy"), None)
        .await
        .unwrap();
    assert_eq!(provider.launch_count(), 3);
    assert_eq!(
        provider.launches.lock().unwrap()[2]
            .request_model
            .as_deref(),
        Some("old")
    );
    Ok(())
}

#[tokio::test]
async fn stop_queued_during_model_relaunch_interrupts_the_started_turn() -> anyhow::Result<()> {
    let Some((_database, pool)) = storage::fixture().await? else {
        return Ok(());
    };
    seed_model(&pool, "agy").await?;
    let pool = Arc::new(pool);
    let (provider, mut rig) = rig();
    prepare(&rig, "agy").await;
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    rig.fake.hold_start.store(true, Ordering::SeqCst);
    let sending = send_model(&rig, "agy", TURN);
    tokio::pin!(sending);
    tokio::time::timeout(WAIT, async {
        tokio::select! {
            () = rig.fake.starting.notified() => Ok(()),
            () = &mut sending => anyhow::bail!("request settled before the held start"),
        }
    })
    .await??;
    let stopping = rig.send("stop_chat", TURN);
    tokio::pin!(stopping);
    tokio::select! {
        biased;
        () = &mut stopping => anyhow::bail!("Stop passed the conversation lock during provider start"),
        () = std::future::ready(()) => {}
    }
    rig.fake.hold_start.store(false, Ordering::SeqCst);
    rig.fake.resume_start.notify_one();
    tokio::time::timeout(WAIT, async { tokio::join!(sending, stopping) }).await?;

    assert_eq!(provider.launch_count(), 2);
    assert_eq!(stored_model(&pool).await?, "new-model");
    assert_eq!(provider.calls_to(&format!("stream {TURN}")), 0);
    let frames = rig.frames();
    let terminal: Vec<_> = frames
        .iter()
        .filter(|frame| frame["done"] == true)
        .collect();
    assert_eq!(terminal.len(), 1);
    assert_eq!(terminal[0]["request_id"], TURN);
    assert_eq!(terminal[0]["interrupted"], true);
    Ok(())
}

async fn model_recovery(
    retry_model: Option<&str>,
    expected: &str,
) -> anyhow::Result<Option<String>> {
    let Some((_database, pool)) = storage::fixture().await? else {
        return Ok(None);
    };
    seed_model(&pool, "agy").await?;
    let pool = Arc::new(pool);
    let (provider, mut rig) = rig();
    prepare(&rig, "agy").await;
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    provider.fail_start.store(true, Ordering::SeqCst);
    send_model(&rig, "agy", TURN).await;
    let mut frames = Vec::new();
    tokio::select! {
        () = rig.fake.started.notified() => anyhow::bail!("prompt reached a provider after the second prepare should have failed"),
        result = rig.receive_frames(&mut frames, |frame| matches!(frame["type"].as_str(), Some("error" | "chat_error"))) => result?,
    }
    assert_eq!(provider.calls_to("switch new-model"), 1);
    assert_eq!(provider.launch_count(), 2);
    let failure = frames
        .iter()
        .find(|frame| frame["type"] == "chat_error")
        .expect("startup chat_error");
    assert_eq!(failure["code"], "INTERNAL_ERROR");
    assert_eq!(
        failure["error"],
        "Failed to start chat session. Please try again."
    );
    assert_eq!(failure["request_id"], TURN);
    assert_eq!(stored_model(&pool).await?, "old");
    assert!(
        crate::store::history(&pool, SESSION, 0, 10)
            .await?
            .messages
            .is_empty()
    );

    provider.fail_start.store(false, Ordering::SeqCst);
    send_selection(&rig, "agy", "retry-model", retry_model).await;
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
    assert_eq!(provider.launch_count(), 3);
    assert_eq!(
        provider.launches.lock().unwrap()[2]
            .request_model
            .as_deref(),
        Some(expected)
    );
    let stored = stored_model(&pool).await?;
    rig.fake.finish.notify_one();
    let mut frames = Vec::new();
    rig.receive_frames(&mut frames, |frame| frame["done"] == true)
        .await?;
    let switched: Vec<_> = frames
        .iter()
        .filter(|frame| frame["type"] == "model_switched")
        .collect();
    if retry_model.is_some() {
        assert_eq!(switched.len(), 1);
        assert_eq!(switched[0]["old_model"], "old");
        assert_eq!(switched[0]["new_model"], expected);
    } else {
        assert!(switched.is_empty());
    }
    Ok(Some(stored))
}

#[tokio::test]
async fn successful_switch_without_relaunch_starts_only_one_provider() -> anyhow::Result<()> {
    let (provider, rig) = rig();
    prepare(&rig, "claude").await;
    send_model(&rig, "claude", TURN).await;
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
    assert_eq!(provider.calls_to("switch new-model"), 1);
    assert_eq!(provider.launch_count(), 1);
    assert_eq!(
        rig.hosts.live_model(&target()).as_deref(),
        Some("new-model")
    );
    rig.fake.finish.notify_one();
    Ok(())
}
