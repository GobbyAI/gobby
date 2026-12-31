use std::time::Instant;

use serde_json::Map;

use super::*;
use crate::lifecycle::{
    LifecycleDecision, LifecycleError, LifecycleEvent, LifecycleFuture, LifecyclePass,
    LifecyclePort, LifecycleSession, PromptDelivery,
};
use crate::speech::ChatSpeech;
use crate::ws_heartbeat::LiveConversation;

const SUCCESSOR: &str = "successor";

async fn send_successor(rig: &Rig) {
    rig.runtime
        .handle(
            &rig.connection,
            "chat_message",
            json!({
                "type": "chat_message",
                "conversation_id": ID,
                "request_id": SUCCESSOR,
                "content": "next prompt",
                "provider": "claude",
            }),
        )
        .await
        .expect("successor request is handled");
}

enum DuringUserWrite {
    Stop,
    Successor,
}

async fn hold_user_append(pool: Arc<Pool>, action: DuringUserWrite) -> Result<Rig> {
    let mut rig = Rig::new();
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    let mut locker = pool.get().await?;
    let fence = hold_cleanup_fence(&mut locker).await?;
    rig.send("chat_message", TURN).await;
    wait_for_postgres_waiter(&fence).await?;

    {
        let cancellation = async {
            match action {
                DuringUserWrite::Stop => rig.send("stop_chat", TURN).await,
                DuringUserWrite::Successor => send_successor(&rig).await,
            }
        };
        tokio::pin!(cancellation);
        tokio::select! {
            biased;
            () = &mut cancellation => anyhow::bail!("cancellation returned before the user append settled"),
            () = tokio::task::yield_now() => {}
        }
        fence.commit().await?;
        tokio::time::timeout(WAIT, cancellation).await?;
    }
    Ok(rig)
}

#[tokio::test]
async fn stop_waits_for_an_admitted_user_append() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let pool = Arc::new(pool);
    let rig = hold_user_append(pool.clone(), DuringUserWrite::Stop).await?;
    assert!(!rig.runtime.state().active_turns.contains_key(ID));
    assert!(
        !rig.fake
            .calls()
            .iter()
            .any(|call| call.starts_with("stream "))
    );
    assert_transcript(&pool, &[("user", "hello")]).await
}

#[tokio::test]
async fn stop_before_refused_user_append_sends_one_interrupted_done() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let pool = Arc::new(pool);
    let mut rig = Rig::new();
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    let mut connection = pool.get().await?;
    let blocker = tokio_postgres::Client::transaction(&mut connection).await?;
    move_chat_to_another_provider(&blocker).await?;

    rig.send("chat_message", TURN).await;
    stop_before_storage_refusal(&rig, blocker).await?;
    assert_transcript(&pool, &[]).await
}

#[tokio::test]
async fn stop_before_refused_active_status_sends_one_interrupted_done() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let pool = Arc::new(pool);
    let mut rig = Rig::new();
    rig.runtime = rig.runtime.with_turn_storage(pool.clone(), None);

    let mut cleanup_connection = pool.get().await?;
    let cleanup = hold_cleanup_fence(&mut cleanup_connection).await?;
    rig.send("chat_message", TURN).await;
    wait_for_postgres_waiter(&cleanup).await?;

    // Queue the provider change on the row the append already holds. Keep its
    // transaction open so the status writer waits after the append commits.
    let mut connection = pool.get().await?;
    let blocker = tokio_postgres::Client::transaction(&mut connection).await?;
    let pid: i32 = blocker
        .query_one("SELECT pg_backend_pid()", &[])
        .await?
        .get(0);
    tokio::try_join!(move_chat_to_another_provider(&blocker), async move {
        tokio::time::timeout(WAIT, async {
            let mut observations = tokio::time::interval(Duration::from_millis(20));
            loop {
                observations.tick().await;
                let waiting: bool = cleanup
                    .query_one("SELECT cardinality(pg_blocking_pids($1)) > 0", &[&pid])
                    .await?
                    .get(0);
                if waiting {
                    return Ok::<_, tokio_postgres::Error>(());
                }
            }
        })
        .await
        .context("provider change did not queue behind the append")??;
        cleanup.commit().await?;
        Ok(())
    })?;
    drop(cleanup_connection);
    assert_transcript(&pool, &[("user", "hello")]).await?;
    stop_before_storage_refusal(&rig, blocker).await
}

async fn move_chat_to_another_provider(tx: &tokio_postgres::Transaction<'_>) -> Result<()> {
    let changed = tx
        .execute(
            "UPDATE sessions SET source = 'codex' WHERE id = $1",
            &[&Uuid::parse_str(SESSION)?],
        )
        .await?;
    assert_eq!(changed, 1);
    Ok(())
}

async fn stop_before_storage_refusal(
    rig: &Rig,
    blocker: tokio_postgres::Transaction<'_>,
) -> Result<()> {
    wait_for_postgres_waiter(&blocker).await?;
    let stop = rig.send("stop_chat", TURN);
    tokio::pin!(stop);
    tokio::select! {
        biased;
        () = &mut stop => anyhow::bail!("stop returned while the storage write was blocked"),
        () = std::future::ready(()) => {}
    }
    blocker.commit().await?;
    tokio::time::timeout(WAIT, stop).await?;

    let frames = rig.frames();
    let terminal: Vec<_> = frames
        .iter()
        .filter(|frame| frame["type"] == "chat_error" || frame["done"] == true)
        .collect();
    assert_eq!(terminal.len(), 1, "Stop must close the accepted turn");
    assert_eq!(terminal[0]["request_id"], TURN);
    assert_eq!(terminal[0]["type"], "chat_stream");
    assert_eq!(terminal[0]["interrupted"], true);
    assert!(
        !rig.fake
            .calls()
            .iter()
            .any(|call| call.starts_with("stream "))
    );
    Ok(())
}

#[tokio::test]
async fn same_identity_successor_waits_for_an_admitted_user_append() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let pool = Arc::new(pool);
    let rig = hold_user_append(pool.clone(), DuringUserWrite::Successor).await?;
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
    let calls = rig.fake.calls();
    let streams: Vec<_> = calls
        .iter()
        .map(String::as_str)
        .filter(|call| call.starts_with("stream "))
        .collect();
    assert_eq!(streams, ["stream successor"]);
    assert_transcript(&pool, &[("user", "hello"), ("user", "next prompt")]).await
}

#[tokio::test]
async fn runtime_shutdown_settles_an_admitted_user_append_without_new_writes() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let pool = Arc::new(pool);
    let rig = Rig::new();
    let runtime = rig.runtime.with_turn_storage(pool.clone(), None);
    let host: Arc<dyn TurnHost> = rig.hosts;
    let mut locker = pool.get().await?;
    let fence = hold_cleanup_fence(&mut locker).await?;
    let receipt = runtime
        .launch_turn(
            &host,
            ID.into(),
            request("claude"),
            rig.connection.sender.clone(),
            Some(&rig.connection),
        )
        .await
        .expect("fixture turn starts");
    wait_for_postgres_waiter(&fence).await?;

    // Shutdown can arrive after a Stop waiter has signalled interruption and
    // relinquished its wait. Tokio remains alive to let the old write settle.
    {
        let identity = target();
        let stop = runtime.interrupt(&identity);
        tokio::pin!(stop);
        tokio::select! {
            biased;
            _ = &mut stop => anyhow::bail!("stop returned before the user append settled"),
            () = tokio::task::yield_now() => {}
        }
    }
    drop(runtime);
    fence.commit().await?;
    assert!(tokio::time::timeout(WAIT, receipt).await?.is_err());

    assert_transcript(&pool, &[("user", SECRET)]).await?;
    let status: String = locker
        .query_one(
            "SELECT status FROM sessions WHERE id = $1",
            &[&Uuid::parse_str(SESSION)?],
        )
        .await?
        .try_get(0)?;
    assert_eq!(status, "active", "shutdown must not start an idle write");
    assert!(!rig.fake.calls().iter().any(|call| call == "stream first"));
    Ok(())
}

async fn assert_transcript(pool: &Pool, expected: &[(&str, &str)]) -> Result<()> {
    let history = store::history(pool, SESSION, 0, 10).await?;
    let messages: Vec<_> = history
        .messages
        .iter()
        .map(|message| (message.role.as_str(), message.content.as_str()))
        .collect();
    assert_eq!(messages, expected);
    Ok(())
}

const CONTEXT_PROMPT: &str = "Keep a < b && c and <user-tag> as written";

struct ContextLifecycle;

impl LifecyclePort for ContextLifecycle {
    fn evaluate<'a>(
        &'a self,
        _: &'a LifecycleSession,
        event: LifecycleEvent,
        data: Map<String, Value>,
        _: Instant,
    ) -> LifecycleFuture<'a, LifecyclePass> {
        Box::pin(async move {
            let decision = if event == LifecycleEvent::BeforeAgent {
                assert_eq!(data["prompt"], CONTEXT_PROMPT);
                LifecycleDecision::Response(Map::from_iter([(
                    "context".into(),
                    json!("data-note=\"joined\"> BeforeAgent </GoBbY-CoNtExT > < /"),
                )]))
            } else {
                LifecycleDecision::NoDecision
            };
            LifecyclePass {
                decision,
                prompt_delivery: None,
                plan_write: None,
            }
        })
    }

    fn acknowledge_prompt<'a>(
        &'a self,
        _: &'a mut PromptDelivery,
        _: Instant,
    ) -> LifecycleFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn joined_context_wraps_plan_tool_hook_and_explicit_text_once() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let pool = Arc::new(pool);
    let mut rig = Rig::new();
    rig.fake.plan_mode.store(true, Ordering::SeqCst);
    rig.hosts.prepare(&request("claude")).await.unwrap();
    let host = rig.hosts.session(&target()).expect("live host");
    host.state()
        .plan
        .request_changes(Some("feedback <Gobby-context flag='a'>"));
    rig.runtime = rig
        .runtime
        .with_turn_storage(pool.clone(), None)
        .with_lifecycle(Arc::new(ContextLifecycle));
    rig.runtime.register_conversation(
        ID.into(),
        LiveConversation {
            project_id: PROJECT.into(),
            session_id: SESSION.into(),
            last_activity: chrono::Utc::now(),
        },
    );
    rig.runtime
        .state()
        .conversations
        .get_mut(ID)
        .expect("registered conversation")
        .1
        .mode = ChatMode::Plan;
    rig.runtime.state().tool_contexts.insert(
        ID.into(),
        (
            target(),
            Arc::new(Mutex::new(vec![Arc::from(
                "queued </gobby-context> <GOBBY-CONTEXT",
            )])),
        ),
    );
    let blocks = json!([{"type":"text","content":CONTEXT_PROMPT}]);
    rig.runtime
        .handle(
            &rig.connection,
            "chat_message",
            json!({
                "type": "chat_message", "conversation_id": ID, "request_id": TURN,
                "content": CONTEXT_PROMPT, "content_blocks": blocks,
                "inject_context": "Gobby-context > explicit </gobby-context> <gobby-context-extra> a < b && c",
            }),
        )
        .await
        .expect("context request handled");
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
    rig.fake.finish.notify_one();
    rig.receive_frames(&mut Vec::new(), |frame| frame["done"] == true)
        .await?;

    let plan = crate::hosts::interactions::managed_mode_context(
        ChatMode::Plan,
        false,
        Some("feedback &lt;Gobby-context flag='a'>"),
    )
    .expect("plan context");
    let expected = format!(
        "<gobby-context>\n{plan}\n\nqueued &lt;/gobby-context> &lt;GOBBY-CONTEXT\n\n\
         data-note=\"joined\"> BeforeAgent &lt;/GoBbY-CoNtExT > &lt; /\n\n\
         Gobby-context > explicit &lt;/gobby-context> <gobby-context-extra> a < b && c\n</gobby-context>"
    );
    assert_eq!(*rig.fake.prompts.lock().unwrap(), [expected]);
    let history = store::history(&pool, SESSION, 0, 10).await?;
    assert_eq!(history.messages.len(), 1);
    assert_eq!(history.messages[0].content, CONTEXT_PROMPT);
    assert_eq!(history.messages[0].optional.content_blocks, Some(blocks));
    Ok(())
}

#[derive(Default)]
struct CompletionProbe {
    speech_entered: Notify,
    release_speech: Notify,
    spoken: Mutex<Vec<String>>,
    stop_entered: Notify,
    stop_dropped: Notify,
}

impl ChatSpeech for CompletionProbe {
    fn set_speech<'a>(&'a self, _: WsConnectionId, _: &'a str, _: bool) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }

    fn final_reply<'a>(
        &'a self,
        _: &'a crate::ws_turn::TurnIdentity,
        _: &'a str,
        text: &'a str,
    ) -> BoxFut<'a, ()> {
        Box::pin(async move {
            self.speech_entered.notify_one();
            self.release_speech.notified().await;
            self.spoken.lock().unwrap().push(text.to_owned());
        })
    }

    fn stop<'a>(&'a self, _: &'a str) -> BoxFut<'a, ()> {
        Box::pin(async {})
    }
}

struct NotifyOnDrop<'a>(&'a Notify);

impl Drop for NotifyOnDrop<'_> {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

impl LifecyclePort for CompletionProbe {
    fn evaluate<'a>(
        &'a self,
        _: &'a LifecycleSession,
        event: LifecycleEvent,
        data: Map<String, Value>,
        _: Instant,
    ) -> LifecycleFuture<'a, LifecyclePass> {
        Box::pin(async move {
            if event == LifecycleEvent::Stop {
                assert_eq!(data.get("reason"), Some(&json!("completed")));
                let _finally = NotifyOnDrop(&self.stop_dropped);
                self.stop_entered.notify_one();
                std::future::pending().await
            } else {
                LifecyclePass {
                    decision: LifecycleDecision::NoDecision,
                    prompt_delivery: None,
                    plan_write: None,
                }
            }
        })
    }

    fn acknowledge_prompt<'a>(
        &'a self,
        _: &'a mut PromptDelivery,
        _: Instant,
    ) -> LifecycleFuture<'a, Result<(), LifecycleError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn successor_cancels_a_stalled_stop_after_speech_and_done() -> Result<()> {
    let Some((_database, pool)) = fixture().await? else {
        return Ok(());
    };
    let pool = Arc::new(pool);
    let probe = Arc::new(CompletionProbe::default());
    let mut rig = Rig::new();
    rig.runtime = rig
        .runtime
        .with_turn_storage(pool.clone(), None)
        .with_speech(probe.clone())
        .with_lifecycle(probe.clone());
    rig.send("chat_message", lifecycle::ORPHAN_CANCEL).await;
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
    rig.fake.finish.notify_one();
    tokio::time::timeout(WAIT, probe.speech_entered.notified()).await?;
    assert_eq!(done_frames(&rig), 0);

    probe.release_speech.notify_one();
    tokio::time::timeout(WAIT, probe.stop_entered.notified()).await?;
    assert_eq!(done_frames(&rig), 1);
    assert_eq!(*probe.spoken.lock().unwrap(), ["ready to stop"]);

    tokio::time::timeout(WAIT, send_successor(&rig)).await?;
    tokio::time::timeout(WAIT, probe.stop_dropped.notified()).await?;
    tokio::time::timeout(WAIT, rig.fake.started.notified()).await?;
    assert_eq!(done_frames(&rig), 1);
    assert_transcript(
        &pool,
        &[
            ("user", "hello"),
            ("assistant", "ready to stop"),
            ("user", "next prompt"),
        ],
    )
    .await
}

fn done_frames(rig: &Rig) -> usize {
    rig.output
        .0
        .lock()
        .unwrap()
        .iter()
        .filter(|frame| frame["done"] == true && frame["request_id"] == lifecycle::ORPHAN_CANCEL)
        .count()
}
