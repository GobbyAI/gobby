use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gobby_chat::caller_turn::{CallerTurn, CallerTurnEnd};
use gobby_chat::ws_heartbeat::LiveConversation;
use gobby_chat::ws_turn::wake::WebChatWakeAdmission;
use gobby_core::postgres_pool::{FenceCapture, Pool, PoolSettings};
use gobby_core::write_fence::WriteFence;
use gobby_test_support::hub_guard::database_url_for_tests;

use super::*;

const WAIT: Duration = Duration::from_secs(2);
const SHARED: &str = "shared";
const OTHER: &str = "another conversation";
pub(super) const STAGED_STREAM: &str = "rebind during stream";
pub(super) const WAKE_PROMPT: &str = "[Gobby] Check messages";

fn queue_fixture_wake(runtime: &ChatRuntime, target: TurnIdentity) -> bool {
    runtime.queue_web_chat_wake_with_admission(
        target,
        WebChatWakeAdmission {
            fence: None,
            still_pending: Arc::new(|| Box::pin(async { true })),
        },
    )
}

pub(super) async fn staged_stream(
    host: &FakeHost,
    output: &mut TurnOutput<'_>,
) -> Result<TurnCompletion, TurnStreamError> {
    for content in ["before rebind", "after rebind"] {
        output
            .chunk(TurnChunk {
                content: content.to_owned(),
                content_blocks: Vec::new(),
            })
            .await
            .map_err(|_| TurnStreamError::OutputClosed)?;
        if content == "before rebind" {
            host.started.notify_one();
            host.resume_recipients.notified().await;
        }
    }
    Ok(TurnCompletion {
        sdk_session_id: "fixture-sdk".into(),
        tool_calls_count: 0,
        usage: None,
        context_window: None,
        duration_ms: None,
    })
}

fn register(runtime: &ChatRuntime, conversation: &str, session: &str) {
    runtime.register_conversation(
        conversation.to_owned(),
        LiveConversation {
            project_id: PROJECT.to_owned(),
            session_id: session.to_owned(),
            last_activity: chrono::Utc::now(),
        },
    );
}

fn peer(id: u64, project: &str, session: Option<&str>) -> (WsConnection, Arc<Output>) {
    let (mut connection, output) = scoped_connection(project, session);
    connection.id = WsConnectionId::new(id);
    (connection, output)
}

async fn bind(runtime: &ChatRuntime, connection: &WsConnection, conversation: &str) {
    dispatch(
        runtime,
        connection,
        json!({"type": "heartbeat", "conversation_id": conversation}),
    )
    .await;
}

fn stream_content(frames: &[Value]) -> Vec<(&str, bool)> {
    frames
        .iter()
        .filter(|frame| frame["type"] == "chat_stream")
        .map(|frame| {
            (
                frame["content"].as_str().expect("stream content"),
                frame["done"] == true,
            )
        })
        .collect()
}

#[tokio::test]
async fn rebinding_a_peer_changes_only_its_future_turn_frames() {
    let host = Arc::new(FakeHost::default());
    let runtime = ChatRuntime::default().with_turn_host(host.clone());
    register(&runtime, SHARED, SESSION);
    register(&runtime, OTHER, DELETED_SESSION);
    let (owner, owner_frames) = peer(1, PROJECT, Some(SESSION));
    let (leaving, leaving_frames) = peer(2, PROJECT, None);
    let (joining, joining_frames) = peer(3, PROJECT, None);
    let (foreign_project, foreign_project_frames) = peer(4, "foreign-project", None);
    let (foreign_session, foreign_session_frames) = peer(5, PROJECT, Some(DELETED_SESSION));
    bind(&runtime, &leaving, SHARED).await;
    bind(&runtime, &joining, OTHER).await;
    bind(&runtime, &foreign_project, SHARED).await;
    bind(&runtime, &foreign_session, SHARED).await;

    dispatch(&runtime, &owner, turn("rebinding", STAGED_STREAM)).await;
    tokio::time::timeout(WAIT, host.started.notified())
        .await
        .expect("first frame enqueued");
    let before = leaving_frames.take();
    let early_join = joining_frames.take();
    bind(&runtime, &leaving, OTHER).await;
    bind(&runtime, &joining, SHARED).await;
    host.resume_recipients.notify_one();
    owner_frames.wait_for_done().await;

    assert_eq!(
        runtime.connection_conversation_id(leaving.id).as_deref(),
        Some(OTHER)
    );
    assert_eq!(
        runtime.connection_conversation_id(joining.id).as_deref(),
        Some(SHARED)
    );
    assert_eq!(stream_content(&before), [("before rebind", false)]);
    assert!(early_join.is_empty());
    assert!(leaving_frames.take().is_empty());
    let owner = owner_frames.take();
    let joined = joining_frames.take();
    let owner_stream = stream_content(&owner);
    assert_eq!(owner_stream.len(), 3);
    assert_eq!(owner_stream[0], ("before rebind", false));
    assert_eq!(owner_stream[1], ("after rebind", false));
    assert!(owner_stream[2].1);
    assert_eq!(stream_content(&joined), owner_stream[1..]);
    assert!(foreign_project_frames.take().is_empty());
    assert!(foreign_session_frames.take().is_empty());
}

enum PeerReceipt {
    Pending(Arc<Output>),
    Refused,
}

impl WsSender for PeerReceipt {
    fn send(&self, frame: WsFrame) -> BoxFut<'_, Result<(), WsSendRefused>> {
        match self {
            Self::Pending(output) => {
                drop(output.send(frame));
                Box::pin(std::future::pending())
            }
            Self::Refused => Box::pin(async { Err(WsSendRefused) }),
        }
    }

    fn close(&self, _: u16, _: String) -> BoxFut<'_, Result<(), WsSendRefused>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn pending_and_refused_peer_receipts_do_not_hold_other_peers() {
    let host = Arc::new(FakeHost::default());
    let runtime = ChatRuntime::default().with_turn_host(host);
    register(&runtime, SHARED, SESSION);
    let (owner, owner_frames) = peer(1, PROJECT, Some(SESSION));
    let (mut slow, slow_frames) = peer(2, PROJECT, Some(SESSION));
    slow.sender = Arc::new(PeerReceipt::Pending(slow_frames.clone()));
    let (mut closed, _) = peer(3, PROJECT, Some(SESSION));
    closed.sender = Arc::new(PeerReceipt::Refused);
    let (healthy, healthy_frames) = peer(4, PROJECT, Some(SESSION));
    bind(&runtime, &slow, SHARED).await;
    bind(&runtime, &closed, SHARED).await;
    bind(&runtime, &healthy, SHARED).await;
    dispatch(&runtime, &owner, turn("healthy-peer", "message")).await;
    owner_frames.wait_for_done().await;

    let owner = owner_frames.take();
    let healthy = healthy_frames.take();
    let slow = slow_frames.take();
    let expected = stream_content(&owner);
    assert_eq!(expected.len(), 2);
    assert_eq!(stream_content(&healthy), expected);
    assert_eq!(stream_content(&slow), expected);
}

#[tokio::test]
async fn startup_failure_stream_error_and_interrupted_done_stay_direct() {
    for (content, terminal_type) in [
        ("startup failure", "chat_error"),
        ("internal failure", "chat_error"),
        ("block", "chat_stream"),
    ] {
        let host = Arc::new(FakeHost::default());
        let runtime = ChatRuntime::default().with_turn_host(host.clone());
        register(&runtime, SHARED, SESSION);
        let (owner, owner_frames) = peer(1, PROJECT, Some(SESSION));
        let (observer, observer_frames) = peer(2, PROJECT, Some(SESSION));
        bind(&runtime, &observer, SHARED).await;
        assert_eq!(
            runtime.connection_conversation_id(observer.id).as_deref(),
            Some(SHARED)
        );

        dispatch(&runtime, &owner, turn("direct", content)).await;
        if content == "block" {
            tokio::time::timeout(WAIT, host.started.notified())
                .await
                .expect("stream is ready to stop");
            dispatch(
                &runtime,
                &owner,
                json!({"type": "stop_chat", "conversation_id": SHARED}),
            )
            .await;
        }
        let terminal = terminal_events::wait_for_terminal(&owner_frames).await;
        assert_eq!(terminal["type"], terminal_type);
        assert_eq!(terminal["request_id"], "direct");
        if content == "block" {
            assert_eq!(terminal["interrupted"], true);
        }
        assert!(
            observer_frames
                .take()
                .iter()
                .all(|frame| frame["type"] != "chat_error" && frame["interrupted"] != true)
        );
    }
}

#[tokio::test]
async fn in_process_turn_keeps_even_a_bound_socket_out_of_its_output() {
    let host = Arc::new(FakeHost::default());
    let runtime = ChatRuntime::default().with_turn_host(host);
    register(&runtime, SHARED, SESSION);
    let (socket, socket_frames) = peer(1, PROJECT, Some(SESSION));
    bind(&runtime, &socket, SHARED).await;
    let sink = Arc::new(Output::default());
    let outcome = tokio::time::timeout(
        WAIT,
        runtime.run_caller_turn(
            &socket.caller,
            CallerTurn {
                conversation_id: SHARED.into(),
                request_id: "in-process".into(),
                content: "message".into(),
                ..CallerTurn::default()
            },
            sink.clone(),
        ),
    )
    .await
    .expect("caller completes")
    .expect("caller turn");
    assert_eq!(outcome, CallerTurnEnd::Finished);
    let frames = sink.take();
    let stream = stream_content(&frames);
    assert_eq!(stream.len(), 2);
    assert!(stream[1].1);
    assert!(socket_frames.take().is_empty());
}

#[tokio::test]
async fn web_chat_wake_waits_for_the_user_turn_and_keeps_its_output_hidden() {
    let host = Arc::new(FakeHost::default());
    let runtime = ChatRuntime::default().with_turn_host(host.clone());
    register(&runtime, SHARED, SESSION);
    let (socket, socket_frames) = peer(1, PROJECT, Some(SESSION));
    bind(&runtime, &socket, SHARED).await;
    dispatch(&runtime, &socket, turn("user-turn", STAGED_STREAM)).await;
    tokio::time::timeout(WAIT, host.started.notified())
        .await
        .expect("user stream started");

    let expected = target(SHARED, SESSION);
    assert!(queue_fixture_wake(&runtime, expected.clone()));
    assert!(queue_fixture_wake(&runtime, expected));
    assert_eq!(
        *host.events.lock().expect("events"),
        [Event::Prepared("user-turn".into())]
    );

    host.resume_recipients.notify_one();
    socket_frames.wait_for_done().await;
    tokio::time::timeout(WAIT, host.started.notified())
        .await
        .expect("hidden wake streamed");

    let frames = socket_frames.take();
    assert_eq!(
        stream_content(&frames),
        [
            ("before rebind", false),
            ("after rebind", false),
            ("", true)
        ]
    );
    assert_eq!(
        *host.events.lock().expect("events"),
        [
            Event::Prepared("user-turn".into()),
            Event::WakePrepared,
            Event::WakeStream,
        ]
    );
}

#[tokio::test]
async fn queued_web_chat_wake_rechecks_the_mailbox_before_preparing() {
    let host = Arc::new(FakeHost::default());
    let runtime = ChatRuntime::default().with_turn_host(host.clone());
    register(&runtime, SHARED, SESSION);
    let (socket, socket_frames) = peer(1, PROJECT, Some(SESSION));
    bind(&runtime, &socket, SHARED).await;
    dispatch(&runtime, &socket, turn("user-turn", STAGED_STREAM)).await;
    tokio::time::timeout(WAIT, host.started.notified())
        .await
        .expect("user stream started");

    let pending = Arc::new(AtomicBool::new(true));
    let checked = Arc::new(Notify::new());
    let still_pending = Arc::new({
        let pending = pending.clone();
        let checked = checked.clone();
        move || -> BoxFut<'static, bool> {
            let pending = pending.clone();
            let checked = checked.clone();
            Box::pin(async move {
                let pending = pending.load(Ordering::SeqCst);
                checked.notify_one();
                pending
            })
        }
    });
    assert!(runtime.queue_web_chat_wake_with_admission(
        target(SHARED, SESSION),
        WebChatWakeAdmission {
            fence: None,
            still_pending,
        },
    ));

    pending.store(false, Ordering::SeqCst);
    host.resume_recipients.notify_one();
    socket_frames.wait_for_done().await;
    tokio::time::timeout(WAIT, checked.notified())
        .await
        .expect("mailbox checked after the user turn");
    assert!(
        tokio::time::timeout(Duration::from_millis(100), host.started.notified())
            .await
            .is_err(),
        "a drained wake must not start a hidden turn"
    );
    assert_eq!(
        *host.events.lock().expect("events"),
        [Event::Prepared("user-turn".into())]
    );
}

#[tokio::test]
async fn hidden_web_chat_wake_keeps_the_admission_of_a_recording_in_progress() {
    let host = Arc::new(FakeHost::default());
    let runtime = ChatRuntime::default().with_turn_host(host.clone());
    register(&runtime, SHARED, SESSION);
    let (socket, socket_frames) = peer(1, PROJECT, Some(SESSION));
    bind(&runtime, &socket, SHARED).await;
    let recording = runtime
        .capture_voice_admission(&socket, Some(SHARED))
        .expect("recording admitted");

    assert!(queue_fixture_wake(&runtime, target(SHARED, SESSION)));
    tokio::time::timeout(WAIT, host.started.notified())
        .await
        .expect("hidden wake streamed");

    socket_frames.take();
    assert!(
        runtime
            .submit_voice_transcript(
                &socket,
                &recording,
                json!({ "request_id": "voice-turn", "content": "recorded speech" }),
            )
            .await
            .expect("submitted transcript"),
        "a hidden wake must not cancel the recording"
    );
    socket_frames.wait_for_done().await;
    assert!(
        host.events
            .lock()
            .expect("events")
            .contains(&Event::Prepared("voice-turn".into()))
    );
}

#[tokio::test]
async fn queued_web_chat_wake_keeps_its_fence_across_the_mailbox_check() -> anyhow::Result<()> {
    let pool = Arc::new(
        Pool::build(
            &database_url_for_tests()?,
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-chat-wake-test".into(),
                acquire_timeout: WAIT,
            },
        )?
        .with_fence(WriteFence::new("chat-wake-test", 1)),
    );
    let fence = pool.capture_fence();
    let host = Arc::new(FakeHost::default());
    let runtime = ChatRuntime::default().with_turn_host(host.clone());
    register(&runtime, SHARED, SESSION);
    let (checked, observed) = tokio::sync::oneshot::channel();
    let checked = Mutex::new(Some(checked));
    let still_pending = Arc::new({
        let original = fence.clone();
        move || -> BoxFut<'static, bool> {
            let checked = checked.lock().expect("check receipt").take();
            let pool = pool.clone();
            let original = original.clone();
            Box::pin(async move {
                tokio::task::yield_now().await;
                let inherited = FenceCapture::current_for(&pool)
                    .is_some_and(|capture| capture.same_authority(&original));
                pool.rebind_fence(WriteFence::new("chat-wake-test", 2));
                if let Some(checked) = checked {
                    let _ = checked.send(inherited);
                }
                true
            })
        }
    });
    assert!(runtime.queue_web_chat_wake_with_admission(
        target(SHARED, SESSION),
        WebChatWakeAdmission {
            fence: Some(fence),
            still_pending,
        },
    ));

    assert!(tokio::time::timeout(WAIT, observed).await??);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), host.started.notified())
            .await
            .is_err(),
        "a replacement fence must prevent the queued provider preparation"
    );
    assert!(host.events.lock().expect("events").is_empty());
    Ok(())
}

#[tokio::test]
async fn a_fresh_web_chat_wake_survives_a_queued_wake_of_the_replaced_generation()
-> anyhow::Result<()> {
    let pool = Pool::build(
        &database_url_for_tests()?,
        PoolSettings {
            max_size: 2,
            application_name: "gobby-gdaemon-chat-wake-test".into(),
            acquire_timeout: WAIT,
        },
    )?
    .with_fence(WriteFence::new("chat-wake-test", 1));
    let host = Arc::new(FakeHost::default());
    let runtime = ChatRuntime::default().with_turn_host(host.clone());
    register(&runtime, SHARED, SESSION);

    let checking = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let held = Arc::new({
        let (checking, release) = (checking.clone(), release.clone());
        move || -> BoxFut<'static, bool> {
            let (checking, release) = (checking.clone(), release.clone());
            Box::pin(async move {
                checking.notify_one();
                release.notified().await;
                true
            })
        }
    });
    assert!(runtime.queue_web_chat_wake_with_admission(
        target(SHARED, SESSION),
        WebChatWakeAdmission {
            fence: Some(pool.capture_fence()),
            still_pending: held,
        },
    ));
    tokio::time::timeout(WAIT, checking.notified()).await?;

    pool.rebind_fence(WriteFence::new("chat-wake-test", 2));
    assert!(runtime.queue_web_chat_wake_with_admission(
        target(SHARED, SESSION),
        WebChatWakeAdmission {
            fence: Some(pool.capture_fence()),
            still_pending: Arc::new(|| Box::pin(async { true })),
        },
    ));
    release.notify_one();

    tokio::time::timeout(WAIT, host.started.notified())
        .await
        .map_err(|_| anyhow::anyhow!("the retired wake swallowed the fresh one"))?;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), host.started.notified())
            .await
            .is_err(),
        "one fresh wake must start one hidden turn"
    );
    assert_eq!(
        *host.events.lock().expect("events"),
        [Event::WakePrepared, Event::WakeStream]
    );
    Ok(())
}
