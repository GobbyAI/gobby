use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use chrono::Utc;
use gobby_agents::host::WakeEffect;
use gobby_agents::messaging::acknowledge_in;
use gobby_agents::messaging::wake::{LiveWake, WakeMethod, WebChatWake};
use gobby_chat::turn_output::{TurnOutput, TurnStreamError};
use gobby_chat::ws_config::LiveConfig;
use gobby_chat::ws_heartbeat::{ChatRuntime, LiveConversation};
use gobby_chat::ws_turn::{
    TurnCompletion, TurnEnd, TurnHost, TurnIdentity, TurnRequest, TurnSession,
};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use tokio::sync::{Notify, mpsc};
use uuid::Uuid;

use super::FencedWebChatWake;
use crate::wake_host::replay::tests::{bind_fence, message, web_chat_recheck_config};
use crate::wake_host::replay::{Dispatch, WakeReplay};
use crate::wake_host::tests::{Hub, LOCAL, PROJECT, id};

const CONVERSATION: &str = "wake-conversation";
const WAIT: Duration = Duration::from_secs(5);
const QUIET: Duration = Duration::from_millis(300);

/// A provider stand-in. It reports each hidden turn it streams, and can hold or refuse the
/// preparation before it.
struct Provider {
    session: Uuid,
    streamed: mpsc::UnboundedSender<String>,
    refuse_next: AtomicBool,
    hold: AtomicBool,
    preparing: Notify,
    release: Notify,
}

impl TurnHost for Provider {
    fn resolve<'a>(
        &'a self,
        conversation: &'a str,
        _: Option<&'a str>,
    ) -> BoxFut<'a, Result<Option<TurnIdentity>, String>> {
        Box::pin(async move {
            Ok((conversation == CONVERSATION).then(|| TurnIdentity {
                conversation_id: conversation.into(),
                project_id: PROJECT.to_string(),
                session_id: self.session.to_string(),
            }))
        })
    }

    fn prepare<'a>(&'a self, request: &'a TurnRequest) -> BoxFut<'a, Result<TurnSession, String>> {
        Box::pin(async move {
            self.preparing.notify_one();
            if self.hold.load(Ordering::SeqCst) {
                self.release.notified().await;
            }
            if self.refuse_next.swap(false, Ordering::SeqCst) {
                return Err("fixture provider refused to start".into());
            }
            Ok(TurnSession {
                config: LiveConfig::default(),
                message_id: format!("answer-{}", request.request_id),
                session_ref: request.target.session_id.clone(),
                current_branch: None,
                worktree_path: None,
                plan_auto_switch: false,
                available_commands: None,
            })
        })
    }

    fn stream<'a>(
        &'a self,
        request: &'a TurnRequest,
        _: &'a mut TurnOutput<'_>,
    ) -> BoxFut<'a, Result<TurnCompletion, TurnStreamError>> {
        Box::pin(async move {
            self.streamed
                .send(request.content.clone())
                .map_err(|_| TurnStreamError::OutputClosed)?;
            Ok(TurnCompletion {
                sdk_session_id: "fixture-session".into(),
                tool_calls_count: 0,
                usage: None,
                context_window: None,
                duration_ms: None,
            })
        })
    }

    fn end<'a>(&'a self, _: &'a TurnIdentity, _: TurnEnd) -> BoxFut<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

/// One live web chat in the hub and in the chat runtime.
struct Chat {
    provider: Arc<Provider>,
    runtime: Arc<ChatRuntime>,
    turns: mpsc::UnboundedReceiver<String>,
}

impl Chat {
    async fn open(hub: &Hub, session: Uuid) -> Result<Self> {
        hub.session(session, "idle", 0, "web_chat", None).await?;
        let (streamed, turns) = mpsc::unbounded_channel();
        let provider = Arc::new(Provider {
            session,
            streamed,
            refuse_next: AtomicBool::new(false),
            hold: AtomicBool::new(false),
            preparing: Notify::new(),
            release: Notify::new(),
        });
        let runtime = Arc::new(ChatRuntime::default().with_turn_host(provider.clone()));
        runtime.register_conversation(
            CONVERSATION.into(),
            LiveConversation {
                project_id: PROJECT.to_string(),
                session_id: session.to_string(),
                last_activity: Utc::now(),
            },
        );
        Ok(Self {
            provider,
            runtime,
            turns,
        })
    }

    async fn next_turn(&mut self) -> Result<String> {
        tokio::time::timeout(WAIT, self.turns.recv())
            .await
            .context("no hidden turn started")?
            .context("the provider stand-in stopped")
    }

    async fn stays_quiet(&mut self, period: Duration) -> bool {
        tokio::time::timeout(period, self.turns.recv())
            .await
            .is_err()
    }
}

/// Replay over the adapter alone: the dispatcher's 30 s debounce is not under test here.
fn replay(pool: &Arc<Pool>, wake: &Arc<FencedWebChatWake>) -> WakeReplay {
    let wake = Arc::clone(wake);
    let dispatch: Arc<Dispatch> = Arc::new(move |session| {
        let wake = Arc::clone(&wake);
        Box::pin(async move {
            Ok(match wake.wake_web_chat(session).await {
                WakeEffect::Delivered(_) => LiveWake::Delivered(WakeMethod::WebChat),
                WakeEffect::Refused(reason) | WakeEffect::Failed(reason) => {
                    LiveWake::Failed(Some(WakeMethod::WebChat), reason)
                }
                _ => LiveWake::Indeterminate(WakeMethod::WebChat),
            })
        })
    });
    WakeReplay::new(Arc::clone(pool), LOCAL, dispatch)
        .with_web_chat_recheck(web_chat_recheck_config())
}

#[tokio::test]
async fn the_adapter_answers_no_live_chat_until_a_runtime_is_bound() -> Result<()> {
    let hub = Hub::with(|_| None).await?;
    bind_fence(&hub).await?;
    let session = id(60);
    let mut chat = Chat::open(&hub, session).await?;
    message(&hub, session, Utc::now()).await?;
    let wake = FencedWebChatWake::new(Arc::clone(&hub.pool), LOCAL);

    ensure!(matches!(
        wake.wake_web_chat(session).await,
        WakeEffect::Failed("no_live_web_chat_session")
    ));
    wake.bind(&chat.runtime);
    ensure!(
        matches!(wake.wake_web_chat(session).await, WakeEffect::Delivered(_)),
        "a bound adapter must queue the wake"
    );
    assert_eq!(chat.next_turn().await?, "[Gobby] Check messages");
    ensure!(matches!(
        wake.wake_web_chat(id(61)).await,
        WakeEffect::Failed("no_live_web_chat_session")
    ));
    Ok(())
}

/// The runtime is built before the first lease. Mail that arrived earlier is delivered by the
/// every-start replay step, once.
#[tokio::test]
async fn a_wake_before_the_first_lease_is_refused_and_replay_delivers_it_after() -> Result<()> {
    let hub = Hub::with(|_| None).await?;
    let session = id(62);
    let mut chat = Chat::open(&hub, session).await?;
    let unread = message(&hub, session, Utc::now()).await?;
    let wake = Arc::new(FencedWebChatWake::new(Arc::clone(&hub.pool), LOCAL));
    wake.bind(&chat.runtime);

    for recipient in [session, id(63)] {
        ensure!(
            matches!(
                wake.wake_web_chat(recipient).await,
                WakeEffect::Refused("write_fence_revoked")
            ),
            "an unarmed pool must refuse the wake before the chat lookup"
        );
    }
    ensure!(chat.stays_quiet(QUIET).await);

    let fence = bind_fence(&hub).await?;
    let replay = replay(&hub.pool, &wake);
    replay.open(fence.clone()).await?;
    chat.next_turn().await?;
    acknowledge(&hub, &fence, session, unread).await?;
    ensure!(
        chat.stays_quiet(Duration::from_millis(2300)).await,
        "an acknowledged wake must not start another hidden turn"
    );
    replay.close().await?;
    Ok(())
}

#[tokio::test]
async fn an_unacknowledged_wake_is_rechecked_until_one_hidden_turn_takes_it() -> Result<()> {
    let hub = Hub::with(|_| None).await?;
    let fence = bind_fence(&hub).await?;
    let session = id(64);
    let mut chat = Chat::open(&hub, session).await?;
    let unread = message(&hub, session, Utc::now()).await?;
    chat.provider.refuse_next.store(true, Ordering::SeqCst);
    let wake = Arc::new(FencedWebChatWake::new(Arc::clone(&hub.pool), LOCAL));
    wake.bind(&chat.runtime);
    let replay = replay(&hub.pool, &wake);

    replay.open(fence.clone()).await?;
    tokio::time::timeout(WAIT, chat.provider.preparing.notified())
        .await
        .context("the queued wake never reached the provider")?;
    chat.next_turn()
        .await
        .context("the refused preparation left the mail without a recheck")?;
    acknowledge(&hub, &fence, session, unread).await?;
    ensure!(
        chat.stays_quiet(Duration::from_millis(2300)).await,
        "an acknowledged wake must retire the recheck"
    );
    replay.close().await?;
    Ok(())
}

#[tokio::test]
async fn a_replaced_lease_stops_a_wake_paused_in_preparation() -> Result<()> {
    let hub = Hub::with(|_| None).await?;
    bind_fence(&hub).await?;
    let session = id(65);
    let mut chat = Chat::open(&hub, session).await?;
    message(&hub, session, Utc::now()).await?;
    chat.provider.hold.store(true, Ordering::SeqCst);
    let wake = FencedWebChatWake::new(Arc::clone(&hub.pool), LOCAL);
    wake.bind(&chat.runtime);

    ensure!(
        matches!(wake.wake_web_chat(session).await, WakeEffect::Delivered(_)),
        "a bound adapter must queue the wake"
    );
    tokio::time::timeout(WAIT, chat.provider.preparing.notified())
        .await
        .context("the queued wake never reached the provider")?;
    hub.pool
        .rebind_fence(WriteFence::new("replacement-generation", 2));
    chat.provider.release.notify_one();
    ensure!(
        chat.stays_quiet(QUIET).await,
        "the retired generation must start no provider turn"
    );
    Ok(())
}

async fn acknowledge(
    hub: &Hub,
    fence: &gobby_core::postgres_pool::FenceCapture,
    session: Uuid,
    unread: Uuid,
) -> Result<()> {
    let acknowledged = fence
        .clone()
        .scope(hub.pool.transaction(None, async |tx| {
            acknowledge_in(tx, session, &[unread]).await
        }))
        .await?;
    assert_eq!(acknowledged, [unread]);
    Ok(())
}
