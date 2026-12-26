use std::time::Instant;

use serde_json::Map;

use super::*;
use crate::lifecycle::{
    LifecycleDecision, LifecycleError, LifecycleEvent, LifecycleFuture, LifecyclePass,
    LifecyclePort, LifecycleSession, PromptDelivery,
};
use crate::speech::ChatSpeech;
use crate::ws_turn::TurnOwner;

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
            rig.connection.sender,
            TurnOwner::Connection(rig.connection.id),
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

    fn final_reply<'a>(&'a self, _: &'a str, _: &'a str, text: &'a str) -> BoxFut<'a, ()> {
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
