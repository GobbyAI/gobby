use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use gobby_agents::messaging::acknowledge_in;
use gobby_agents::messaging::mailbox::{Message, WakeDispatcher};
use gobby_agents::messaging::wake::{LiveWake, WakeMethod};
use gobby_core::domain_error::DomainError;
use gobby_core::family::lifecycle::{HookError, SpawnKind};
use gobby_core::family::{ConfigEpoch, FamilyContext, config_channel};
use gobby_core::postgres_pool::FenceCapture;
use gobby_core::recovery_step::{
    BarrierOutcome, NativeRecoveryStep, RecoveryRegistry, RecoverySlot, StepInput, StepTiming,
};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_sessions::events::{StatusEffects, StatusTransition};
use gobby_sessions::mutate::{STATUS_TRANSITION_OP, StatusSink, update_status_in};
use gobby_sessions::{StatusWorker, status_sink_from};
use serde_json::Value;
use tokio::sync::Notify;
use uuid::Uuid;

use super::{Dispatch, WakeReplay, admission};
use crate::front_door::sessions::with_status_listener;
use crate::lifecycle::recovery::RECOVERY_ORDER;
use crate::wake_host::record::record_wake;
use crate::wake_host::tests::{Hub, LOCAL, NODE, PROJECT, id};

const DEPLOYMENT: &str = "wake-replay-test";

async fn fixture() -> Result<(Hub, FenceCapture)> {
    let hub = Hub::with(|_| None).await?;
    let fence = bind_fence(&hub).await?;
    Ok((hub, fence))
}

pub(in crate::wake_host) async fn bind_fence(hub: &Hub) -> Result<FenceCapture> {
    hub.pool
        .get()
        .await?
        .execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ($1, 1, 'fixture')",
            &[&DEPLOYMENT],
        )
        .await?;
    hub.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
    Ok(hub.pool.capture_fence())
}

pub(in crate::wake_host) async fn message(
    hub: &Hub,
    recipient: Uuid,
    at: DateTime<Utc>,
) -> Result<Uuid> {
    let id = Uuid::new_v4();
    hub.pool
        .get()
        .await?
        .execute(
            "INSERT INTO inter_session_messages (id, from_session, to_session, content,
                 sent_at, metadata_json)
             VALUES ($1, $2, $2, 'fixture', $3, '{\"wake_requested\":true}')",
            &[&id, &recipient, &at],
        )
        .await?;
    Ok(id)
}

async fn set_status(hub: &Hub, session: Uuid, status: &str, at: DateTime<Utc>) -> Result<()> {
    hub.pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET status = $2, updated_at = $3, last_activity = $3 WHERE id = $1",
            &[&session, &status, &at],
        )
        .await?;
    Ok(())
}

fn effects(session: Uuid, status: &str, at: DateTime<Utc>) -> StatusEffects {
    StatusEffects {
        session_id: session,
        project_id: PROJECT,
        event: "session_updated",
        transition: Some(StatusTransition {
            session_id: session,
            project_id: PROJECT,
            agent_run_id: None,
            status: status.to_owned(),
            transitioned_at: at,
            seq_num: None,
            source: "codex".into(),
            session_ref: None,
            pulse_fence: None,
        }),
    }
}

fn recorder(hub: &Hub) -> (WakeReplay, Arc<Mutex<Vec<Uuid>>>) {
    let sends = Arc::new(Mutex::new(Vec::new()));
    let dispatch: Arc<Dispatch> = Arc::new({
        let sends = Arc::clone(&sends);
        move |session| -> BoxFut<'static, Result<LiveWake, DomainError>> {
            sends.lock().unwrap().push(session);
            Box::pin(async { Ok(LiveWake::Deferred(None, "fixture")) })
        }
    });
    (
        WakeReplay::new(Arc::clone(&hub.pool), LOCAL, dispatch),
        sends,
    )
}

pub(in crate::wake_host) fn web_chat_recheck_config()
-> Arc<gobby_core::family::ConfigEpochPublisher> {
    config_channel(ConfigEpoch {
        revision: 1,
        active_values: Arc::new(serde_json::Map::from_iter([(
            "session_lifecycle.wake_replay_delay.min_seconds".to_owned(),
            Value::from(1),
        )])),
    })
    .0
}

#[tokio::test]
async fn web_chat_recheck_delivers_after_the_session_becomes_live() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let session = id(40);
    hub.session(session, "idle", 0, "web_chat", None).await?;
    let (attempted, mut attempts) = tokio::sync::mpsc::unbounded_channel();
    let live = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let dispatch: Arc<Dispatch> = Arc::new({
        let live = Arc::clone(&live);
        move |recipient| {
            let attempted = attempted.clone();
            let live = Arc::clone(&live);
            Box::pin(async move {
                assert_eq!(recipient, session);
                let connected = live.load(Ordering::SeqCst);
                attempted.send(connected).map_err(DomainError::internal)?;
                if connected {
                    Ok(LiveWake::Delivered(WakeMethod::WebChat))
                } else {
                    Ok(LiveWake::Failed(
                        Some(WakeMethod::WebChat),
                        "no_live_web_chat_session",
                    ))
                }
            })
        }
    });
    let replay = WakeReplay::new(Arc::clone(&hub.pool), LOCAL, dispatch)
        .with_web_chat_recheck(web_chat_recheck_config());
    replay.open(fence.clone()).await?;
    let row = notice(&hub, session).await?;

    let first = replay.dispatch(std::slice::from_ref(&row)).await?;
    assert!(!first[0].delivered);
    assert_eq!(attempts.try_recv(), Ok(false));
    let unread: bool = hub
        .pool
        .get()
        .await?
        .query_one(
            "SELECT delivered_at IS NULL FROM inter_session_messages WHERE id = $1",
            &[&row.id],
        )
        .await?
        .try_get(0)?;
    assert!(unread);

    live.store(true, Ordering::SeqCst);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), attempts.recv()).await?,
        Some(true)
    );
    let acknowledged = fence
        .scope(hub.pool.transaction(None, async |tx| {
            acknowledge_in(tx, session, &[row.id]).await
        }))
        .await?;
    assert_eq!(acknowledged, [row.id]);
    assert!(
        tokio::time::timeout(Duration::from_millis(2300), attempts.recv())
            .await
            .is_err(),
        "a provider-acknowledged wake must retire the timed retry"
    );
    replay.close().await?;
    Ok(())
}

#[tokio::test]
async fn web_chat_recheck_requeues_an_accepted_but_unacknowledged_wake() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let session = id(40);
    hub.session(session, "idle", 0, "web_chat", None).await?;
    let (attempted, mut attempts) = tokio::sync::mpsc::unbounded_channel();
    let pool = Arc::clone(&hub.pool);
    let dispatch: Arc<Dispatch> = Arc::new(move |recipient| {
        let pool = Arc::clone(&pool);
        let attempted = attempted.clone();
        Box::pin(async move {
            assert_eq!(recipient, session);
            // A queued wake writes the ordinary dispatch stamp even if the turn
            // retires before its provider acknowledges the mailbox context.
            record_wake(&pool, recipient, Utc::now()).await;
            attempted.send(()).map_err(DomainError::internal)?;
            Ok(LiveWake::Delivered(WakeMethod::WebChat))
        })
    });
    let replay = WakeReplay::new(Arc::clone(&hub.pool), LOCAL, dispatch)
        .with_web_chat_recheck(web_chat_recheck_config());
    replay.open(fence).await?;
    let row = notice(&hub, session).await?;

    let first = replay.dispatch(std::slice::from_ref(&row)).await?;
    assert!(first[0].delivered);
    assert_eq!(attempts.try_recv(), Ok(()));
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(3), attempts.recv()).await?,
        Some(()),
        "queue acceptance must leave an unacknowledged wake eligible for retry"
    );
    replay.close().await?;
    Ok(())
}

async fn notice(hub: &Hub, session: Uuid) -> Result<Message> {
    let sent_at = Utc::now();
    Ok(Message {
        id: message(hub, session, sent_at).await?,
        from_session: session,
        to_session: session,
        content: "fixture".into(),
        priority: "normal".into(),
        message_type: "message".into(),
        metadata: None,
        sent_at,
        delivered_at: None,
    })
}

#[tokio::test]
async fn web_chat_recheck_stops_after_shutdown_or_fence_revocation() -> Result<()> {
    for revoke in [false, true] {
        let (hub, fence) = fixture().await?;
        let session = id(41);
        hub.session(session, "idle", 0, "web_chat", None).await?;
        notice(&hub, session).await?;
        let calls = Arc::new(AtomicUsize::new(0));
        let dispatch: Arc<Dispatch> = Arc::new({
            let calls = Arc::clone(&calls);
            move |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async {
                    Ok(LiveWake::Failed(
                        Some(WakeMethod::WebChat),
                        "no_live_web_chat_session",
                    ))
                })
            }
        });
        let replay = WakeReplay::new(Arc::clone(&hub.pool), LOCAL, dispatch)
            .with_web_chat_recheck(web_chat_recheck_config());
        replay.open(fence).await?;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let stamp = hub.stored_variables(session).await?;

        if revoke {
            hub.pool.revoke_fence();
        } else {
            replay.close().await?;
        }
        tokio::time::sleep(Duration::from_millis(1300)).await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(hub.stored_variables(session).await?, stamp);
        if revoke {
            replay.close().await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn native_startup_is_registered_for_agents_with_python_fallback() -> Result<()> {
    let (hub, _) = fixture().await?;
    let (replay, _) = recorder(&hub);
    let registry = RecoveryRegistry::default();
    let slot = RecoverySlot::WakeReplayOpen;
    let spec = RECOVERY_ORDER
        .iter()
        .find(|spec| spec.slot == slot)
        .unwrap();
    assert_eq!(spec.python_op, Some("recovery.wake_replay_open"));

    Arc::new(replay).register(&registry).unwrap();

    let entries = registry.freeze();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].family, "agents");
    assert_eq!(entries[0].slot, slot);
    assert_eq!(entries[0].timing, StepTiming::EveryStart);
    Ok(())
}

/// A queued session that cannot be read cannot be held, so the step wakes nobody.
#[tokio::test]
async fn startup_wakes_nobody_after_an_unreadable_queued_session() -> Result<()> {
    let (hub, _) = fixture().await?;
    let (replay, sends) = recorder(&hub);
    let turn_end = Utc::now();
    hub.session(id(1), "idle", 0, "terminal", None).await?;
    set_status(&hub, id(1), "idle", turn_end).await?;
    message(&hub, id(1), turn_end - TimeDelta::minutes(1)).await?;
    let barrier = BarrierOutcome {
        settled: true,
        session_recovery_safe: true,
        queued_session_ids: vec!["not-a-session".to_owned()],
        ..BarrierOutcome::fail_closed()
    };
    let result = replay
        .run(
            &FamilyContext::unconfigured(),
            StepInput {
                spawn: SpawnKind::FirstStart,
                restart_horizon_ms: 0,
                drain: None,
                outcome: Some(&barrier),
                barrier: None,
                barrier_complete: Some(true),
            },
        )
        .await;
    assert!(matches!(result, Err(HookError::Ordinary { .. })));
    assert!(sends.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn startup_is_quiet_until_open_and_replays_each_recipient_once() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let (replay, sends) = recorder(&hub);
    let turn_end = Utc::now();
    for session in [id(1), id(2), id(3)] {
        hub.session(session, "idle", 0, "terminal", None).await?;
        set_status(&hub, session, "idle", turn_end).await?;
    }
    for session in [id(1), id(1), id(2)] {
        message(&hub, session, turn_end - TimeDelta::minutes(1)).await?;
    }
    assert_eq!(
        replay.transition(effects(id(1), "idle", turn_end)).await?,
        None
    );
    assert!(sends.lock().unwrap().is_empty());

    replay.open(fence).await?;

    let mut sent = sends.lock().unwrap().clone();
    sent.sort_unstable();
    assert_eq!(sent, [id(1), id(2)]);
    Ok(())
}

#[tokio::test]
async fn committed_turn_end_coalesces_concurrent_notifications() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let session = id(4);
    hub.session(session, "active", 0, "terminal", None).await?;
    let (replay, sends) = recorder(&hub);
    replay.open(fence).await?;
    let turn_end = Utc::now();
    message(&hub, session, turn_end - TimeDelta::seconds(1)).await?;
    assert_eq!(
        replay
            .transition(effects(session, "idle", turn_end))
            .await?,
        None
    );
    set_status(&hub, session, "idle", turn_end).await?;
    let transition = effects(session, "idle", turn_end);

    let (first, second) = tokio::join!(
        replay.transition(transition.clone()),
        replay.transition(transition)
    );

    first?;
    second?;
    assert_eq!(*sends.lock().unwrap(), [session]);
    Ok(())
}

#[tokio::test]
async fn startup_and_committed_notification_share_one_turn_end() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let (replay, sends) = recorder(&hub);
    let session = id(12);
    hub.session(session, "idle", 0, "terminal", None).await?;
    let at = Utc::now();
    set_status(&hub, session, "idle", at).await?;
    message(&hub, session, at - TimeDelta::seconds(1)).await?;

    let (startup, notification) = tokio::join!(
        replay.open(fence),
        replay.transition(effects(session, "idle", at))
    );
    startup?;
    notification?;
    replay.transition(effects(session, "idle", at)).await?;

    assert_eq!(*sends.lock().unwrap(), [session]);
    Ok(())
}

#[tokio::test]
async fn metadata_update_does_not_make_a_new_turn_end() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let sends = Arc::new(Mutex::new(Vec::new()));
    let dispatch: Arc<Dispatch> = Arc::new({
        let pool = Arc::clone(&hub.pool);
        let sends = Arc::clone(&sends);
        move |session| -> BoxFut<'static, _> {
            sends.lock().unwrap().push(session);
            let pool = Arc::clone(&pool);
            Box::pin(async move {
                record_wake(&pool, session, Utc::now()).await;
                Ok(LiveWake::Delivered(WakeMethod::Terminal))
            })
        }
    });
    let replay = WakeReplay::new(Arc::clone(&hub.pool), LOCAL, dispatch);
    let session = id(21);
    hub.session(session, "active", 0, "terminal", None).await?;
    replay.open(fence).await?;
    let at = Utc::now();
    set_status(&hub, session, "idle", at).await?;
    message(&hub, session, at - TimeDelta::seconds(1)).await?;
    let transition = effects(session, "idle", at);
    replay.transition(transition.clone()).await?;

    hub.pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET terminal_context = '{}'::jsonb, updated_at = $2 WHERE id = $1",
            &[&session, &(at + TimeDelta::minutes(10))],
        )
        .await?;
    assert_eq!(replay.transition(transition).await?, None);
    assert_eq!(*sends.lock().unwrap(), [session]);

    let (restarted, sends) = recorder(&hub);
    restarted.open(hub.pool.capture_fence()).await?;
    assert!(sends.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn startup_retries_deferral_and_notices_committed_after_an_earlier_wake() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let (first, first_sends) = recorder(&hub);
    let at = Utc::now() - TimeDelta::seconds(5);
    for session in [id(22), id(23), id(24)] {
        hub.session(session, "idle", 0, "terminal", None).await?;
        set_status(&hub, session, "idle", at).await?;
        message(&hub, session, at - TimeDelta::seconds(1)).await?;
    }
    first.open(fence.clone()).await?;
    assert_eq!(first_sends.lock().unwrap().len(), 3);
    first.close().await?;
    record_wake(&hub.pool, id(23), Utc::now()).await;
    record_wake(&hub.pool, id(24), Utc::now()).await;
    notice(&hub, id(23)).await?;
    let (restarted, sends) = recorder(&hub);

    restarted.open(fence).await?;

    let mut sent = sends.lock().unwrap().clone();
    sent.sort_unstable();
    assert_eq!(sent, [id(22), id(23)]);
    Ok(())
}

#[tokio::test]
async fn active_wake_refreshes_and_retries_without_a_status_transition() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let session = id(25);
    hub.session(session, "active", 0, "terminal", None).await?;
    let events = Arc::new(Mutex::new(Vec::new()));
    let (delivered, mut deliveries) = tokio::sync::mpsc::unbounded_channel();
    let dispatch: Arc<Dispatch> = Arc::new({
        let events = Arc::clone(&events);
        move |recipient| {
            let events = Arc::clone(&events);
            let delivered = delivered.clone();
            Box::pin(async move {
                assert_eq!(recipient, session);
                let mut events = events.lock().unwrap();
                let caught_up = events.last() == Some(&"refresh");
                events.push("decision");
                if caught_up {
                    delivered.send(()).map_err(DomainError::internal)?;
                    return Ok(LiveWake::Delivered(WakeMethod::Terminal));
                }
                Ok(LiveWake::Deferred(
                    Some(WakeMethod::NextCallContext),
                    "session_active",
                ))
            })
        }
    });
    let replay = WakeReplay::new(Arc::clone(&hub.pool), LOCAL, dispatch).with_transcript_refresh(
        {
            let events = Arc::clone(&events);
            move |recipient| {
                let events = Arc::clone(&events);
                Box::pin(async move {
                    assert_eq!(recipient, session);
                    events.lock().unwrap().push("refresh");
                    Ok(())
                })
            }
        },
        config_channel(ConfigEpoch::unpublished()).0,
    );
    replay.open(fence).await?;
    let outcomes = replay.dispatch(&[notice(&hub, session).await?]).await?;
    assert!(!outcomes[0].delivered, "active turns defer the first wake");
    let retried = tokio::time::timeout(Duration::from_secs(2), deliveries.recv()).await;
    replay.close().await?;
    assert_eq!(
        retried.ok().flatten(),
        Some(()),
        "the deferred wake must retry after refresh"
    );
    assert_eq!(*events.lock().unwrap(), ["decision", "refresh", "decision"]);
    Ok(())
}

#[tokio::test]
async fn a_notice_offered_after_the_startup_scan_is_replayed_once() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let session = id(25);
    hub.session(session, "idle", 0, "terminal", None).await?;
    let (replay, sends) = recorder(&hub);
    let snapshot = fence
        .clone()
        .scope(admission::recipients(&hub.pool, LOCAL, false))
        .await?;
    assert!(snapshot.is_empty());
    let notice = notice(&hub, session).await?;
    let offered = replay.dispatch(std::slice::from_ref(&notice)).await?;
    assert!(!offered[0].delivered);
    assert!(sends.lock().unwrap().is_empty());

    replay.open_snapshot(fence, snapshot).await?;
    assert_eq!(*sends.lock().unwrap(), [session]);
    let repeated = replay.dispatch(std::slice::from_ref(&notice)).await?;

    assert!(!repeated[0].delivered);
    assert_eq!(*sends.lock().unwrap(), [session]);
    Ok(())
}

#[tokio::test]
async fn a_turn_end_during_dispatch_gets_one_follow_up() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let sends = Arc::new(AtomicUsize::new(0));
    let dispatch: Arc<Dispatch> = Arc::new({
        let (started, release, sends) = (started.clone(), release.clone(), sends.clone());
        move |_| -> BoxFut<'static, _> {
            let first = sends.fetch_add(1, Ordering::SeqCst) == 0;
            let (started, release) = (started.clone(), release.clone());
            Box::pin(async move {
                if first {
                    started.notify_one();
                    release.notified().await;
                }
                Ok(LiveWake::Deferred(None, "fixture"))
            })
        }
    });
    let replay = WakeReplay::new(Arc::clone(&hub.pool), LOCAL, dispatch);
    let session = id(27);
    hub.session(session, "active", 0, "terminal", None).await?;
    replay.open(fence).await?;
    let original = [notice(&hub, session).await?];

    let (first, follow_up) = tokio::join!(replay.dispatch(&original), async {
        let result = async {
            tokio::time::timeout(Duration::from_secs(2), started.notified()).await?;
            let at = Utc::now();
            set_status(&hub, session, "idle", at).await?;
            let transition = effects(session, "idle", at);
            assert_eq!(replay.transition(transition.clone()).await?, None);
            assert_eq!(replay.transition(transition).await?, None);
            Ok::<_, anyhow::Error>(())
        }
        .await;
        release.notify_one();
        result
    });

    assert!(!first?[0].delivered);
    follow_up?;
    assert_eq!(sends.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test]
async fn a_second_round_retries_a_paused_replay_and_admits_live_turn_ends() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let started = Arc::new(Notify::new());
    let sends = Arc::new(AtomicUsize::new(0));
    let dispatch: Arc<Dispatch> = Arc::new({
        let (started, sends) = (started.clone(), sends.clone());
        move |_| -> BoxFut<'static, _> {
            if sends.fetch_add(1, Ordering::SeqCst) == 0 {
                started.notify_one();
                Box::pin(std::future::pending())
            } else {
                Box::pin(async { Ok(LiveWake::Deferred(None, "fixture")) })
            }
        }
    });
    let replay = WakeReplay::new(Arc::clone(&hub.pool), LOCAL, dispatch);
    let session = id(28);
    hub.session(session, "idle", 0, "terminal", None).await?;
    replay.open(fence.clone()).await?;
    let original = [notice(&hub, session).await?];

    let (first, paused) = tokio::join!(replay.dispatch(&original), async {
        tokio::time::timeout(Duration::from_secs(2), started.notified()).await?;
        replay.pause().await?;
        Ok::<_, anyhow::Error>(())
    });
    assert!(!first?[0].delivered);
    paused?;
    replay.open(fence).await?;
    assert_eq!(sends.load(Ordering::SeqCst), 2);

    let at = Utc::now();
    set_status(&hub, session, "paused", at).await?;
    assert!(
        replay
            .transition(effects(session, "paused", at))
            .await?
            .is_some()
    );
    assert_eq!(sends.load(Ordering::SeqCst), 3);
    Ok(())
}

fn one_failing_recipient(hub: &Hub, bad: Uuid) -> (WakeReplay, Arc<Mutex<Vec<Uuid>>>) {
    let tried = Arc::new(Mutex::new(Vec::new()));
    let dispatch: Arc<Dispatch> = Arc::new({
        let tried = tried.clone();
        move |session| -> BoxFut<'static, _> {
            tried.lock().unwrap().push(session);
            Box::pin(async move {
                if session == bad {
                    return Err(DomainError::internal(std::io::Error::other(
                        "fixture refusal",
                    )));
                }
                Ok(LiveWake::Delivered(WakeMethod::Terminal))
            })
        }
    });
    (
        WakeReplay::new(Arc::clone(&hub.pool), LOCAL, dispatch),
        tried,
    )
}

#[tokio::test]
async fn a_failed_recipient_does_not_fail_startup() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let (replay, tried) = one_failing_recipient(&hub, id(29));
    for session in [id(29), id(30)] {
        hub.session(session, "idle", 0, "terminal", None).await?;
        notice(&hub, session).await?;
    }

    replay.open(fence).await?;

    let mut recipients = tried.lock().unwrap().clone();
    recipients.sort_unstable();
    assert_eq!(recipients, [id(29), id(30)]);
    Ok(())
}

#[tokio::test]
async fn notice_batch_keeps_other_outcomes_after_a_dispatch_error() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let (replay, tried) = one_failing_recipient(&hub, id(31));
    for session in [id(31), id(32)] {
        hub.session(session, "idle", 0, "terminal", None).await?;
    }
    replay.open(fence).await?;
    let notices = [notice(&hub, id(31)).await?, notice(&hub, id(32)).await?];

    let outcomes = replay.dispatch(&notices).await?;

    assert_eq!(outcomes.len(), notices.len());
    assert_eq!(outcomes[0].message_id, notices[0].id);
    assert!(!outcomes[0].delivered);
    assert_eq!(outcomes[1].message_id, notices[1].id);
    assert!(outcomes[1].delivered);
    assert_eq!(*tried.lock().unwrap(), [id(31), id(32)]);
    Ok(())
}

#[tokio::test]
async fn committed_status_reaches_the_wake_through_its_subscription() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let session = id(13);
    hub.session(session, "active", 0, "terminal", None).await?;
    let (sender, mut received) = tokio::sync::mpsc::unbounded_channel();
    let pool = Arc::clone(&hub.pool);
    let dispatch: Arc<Dispatch> = Arc::new(move |recipient| -> BoxFut<'static, _> {
        let sender = sender.clone();
        let pool = Arc::clone(&pool);
        Box::pin(async move {
            pool.get()
                .await
                .map_err(DomainError::internal)?
                .query_one(
                    "SELECT id FROM sessions WHERE id = $1 FOR UPDATE NOWAIT",
                    &[&recipient],
                )
                .await
                .map_err(DomainError::internal)?;
            sender.send(recipient).map_err(DomainError::internal)?;
            Ok(LiveWake::Deferred(None, "fixture"))
        })
    });
    let replay = Arc::new(WakeReplay::new(Arc::clone(&hub.pool), LOCAL, dispatch));
    let worker = replay.subscribe(Arc::new(StatusWorker(Arc::new(|_, _| {}))));
    let context = FamilyContext::unconfigured();
    let sink = status_sink_from(context.publisher(), Some(worker), None);
    replay.open(fence).await?;
    message(&hub, session, Utc::now() - TimeDelta::seconds(1)).await?;

    hub.pool
        .transaction(None, async |tx| -> Result<()> {
            update_status_in(tx, session, "idle", None, sink).await?;
            assert!(received.try_recv().is_err(), "before commit");
            Ok(())
        })
        .await?;

    let recipient = tokio::time::timeout(Duration::from_secs(2), received.recv())
        .await
        .context("the committed update must reach the replay dispatcher")?;
    assert_eq!(recipient, Some(session));
    replay.close().await?;
    Ok(())
}

/// The communications owner listens beside the previous worker: both get one committed change
/// once, and neither hears of it before the commit or of any other op. Without a listener the
/// worker is as before.
#[tokio::test]
async fn one_committed_status_reaches_the_listener_and_the_worker_once() -> Result<()> {
    let (hub, _fence) = fixture().await?;
    let session = id(14);
    hub.session(session, "active", 0, "terminal", None).await?;
    for (listening, status) in [(false, "paused"), (true, "idle")] {
        let worked = Arc::new(Mutex::new(Vec::new()));
        let heard = Arc::new(Mutex::new(Vec::new()));
        let ops = Arc::clone(&worked);
        let previous = StatusWorker(Arc::new(move |op, params| {
            ops.lock().unwrap().push((op, params["status"].clone()));
        }));
        let effects = Arc::clone(&heard);
        let listener: Option<StatusSink> = listening.then(|| {
            Arc::new(move |effect: StatusEffects| {
                let change = effect.transition.map(|change| {
                    let owner = (change.session_id, change.project_id);
                    (owner, change.status)
                });
                let ids = (effect.session_id, effect.project_id);
                effects.lock().unwrap().push((ids, change));
            }) as StatusSink
        });
        let worker = Arc::new(with_status_listener(previous, listener));
        let context = FamilyContext::unconfigured();
        let sink = status_sink_from(context.publisher(), Some(Arc::clone(&worker)), None);
        hub.pool
            .transaction(None, async |tx| -> Result<()> {
                update_status_in(tx, session, status, None, sink).await?;
                assert!(worked.lock().unwrap().is_empty(), "before commit");
                assert!(heard.lock().unwrap().is_empty(), "before commit");
                Ok(())
            })
            .await?;
        (worker.0)("synthetic.other_op", serde_json::json!({"status": "other"}));

        let worked = worked.lock().unwrap().clone();
        let expected = [
            (STATUS_TRANSITION_OP, Value::from(status)),
            ("synthetic.other_op", Value::from("other")),
        ];
        assert_eq!(worked, expected);
        let owner = (session, PROJECT);
        let change = listening.then(|| (owner, Some((owner, status.to_owned()))));
        assert_eq!(*heard.lock().unwrap(), Vec::from_iter(change));
    }
    Ok(())
}

#[tokio::test]
async fn replay_matches_the_recorded_turn_end_status_cases() -> Result<()> {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../../../tests/contracts/agents_messaging/cases/replay.json"
    ))?;
    let case = corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["id"] == "replay_on_turn_end_statuses_only")
        .unwrap();
    let (hub, fence) = fixture().await?;
    let session = id(11);
    hub.session(session, "idle", 0, "terminal", None).await?;
    let (replay, sends) = recorder(&hub);
    replay.open(fence).await?;
    message(&hub, session, Utc::now() - TimeDelta::minutes(1)).await?;

    let steps = case["steps"].as_array().unwrap();
    let expected = case["expect"]["steps"].as_array().unwrap();
    assert_eq!(steps.len(), expected.len());
    for (step, expected) in steps.iter().zip(expected) {
        if step["op"] != "on_status_transition" {
            continue;
        }
        let status = step["status"].as_str().unwrap();
        let at = Utc::now();
        set_status(&hub, session, status, at).await?;
        replay.transition(effects(session, status, at)).await?;

        let sent = std::mem::take(&mut *sends.lock().unwrap());
        assert_eq!(
            sent.len(),
            expected["calls"].as_array().unwrap().len(),
            "{status}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn startup_uses_the_shared_durable_wake_stamp() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let turn_end = Utc::now() - TimeDelta::minutes(5);
    for session in [id(5), id(6)] {
        hub.session(session, "idle", 0, "terminal", None).await?;
        set_status(&hub, session, "idle", turn_end).await?;
        message(&hub, session, turn_end - TimeDelta::minutes(1)).await?;
    }
    // Python and the native dispatcher persist this same stamp on a successful wake.
    // These stamps are deliberately older than the live-wake debounce window.
    record_wake(&hub.pool, id(5), turn_end + TimeDelta::seconds(1)).await;
    record_wake(&hub.pool, id(6), turn_end - TimeDelta::seconds(1)).await;
    let (replay, sends) = recorder(&hub);

    replay.open(fence).await?;

    assert_eq!(*sends.lock().unwrap(), [id(6)]);
    Ok(())
}

#[tokio::test]
async fn startup_leaves_web_chat_to_its_own_binding() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let at = Utc::now();
    hub.session(id(7), "idle", 0, "web_chat", None).await?;
    hub.session(id(8), "idle", 0, "terminal", None).await?;
    for session in [id(7), id(8)] {
        message(&hub, session, at - TimeDelta::seconds(1)).await?;
    }
    let (replay, sends) = recorder(&hub);

    replay.open(fence).await?;

    assert_eq!(*sends.lock().unwrap(), [id(8)]);
    Ok(())
}

#[tokio::test]
async fn startup_does_not_dispatch_for_another_machine() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let at = Utc::now();
    for session in [id(16), id(17)] {
        hub.session(session, "idle", 0, "terminal", None).await?;
        message(&hub, session, at).await?;
    }
    hub.pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET machine_id = $2 WHERE id = $1",
            &[&id(16), &NODE],
        )
        .await?;
    let (replay, sends) = recorder(&hub);

    replay.open(fence).await?;

    assert_eq!(*sends.lock().unwrap(), [id(17)]);
    Ok(())
}

#[tokio::test]
async fn ordinary_unread_mail_does_not_request_a_replay() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let at = Utc::now();
    for session in [id(18), id(19)] {
        hub.session(session, "idle", 0, "terminal", None).await?;
    }
    hub.message(id(18), None).await?;
    message(&hub, id(19), at).await?;
    let (replay, sends) = recorder(&hub);

    replay.open(fence).await?;

    assert_eq!(*sends.lock().unwrap(), [id(19)]);
    Ok(())
}

#[tokio::test]
async fn replaced_lease_cannot_open_replay() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let (replay, sends) = recorder(&hub);
    let session = id(9);
    hub.session(session, "idle", 0, "terminal", None).await?;
    let turn_end = Utc::now();
    set_status(&hub, session, "idle", turn_end).await?;
    message(&hub, session, turn_end - TimeDelta::seconds(1)).await?;
    hub.pool
        .get()
        .await?
        .execute(
            "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
            &[&DEPLOYMENT],
        )
        .await?;

    assert!(replay.open(fence).await.is_err());
    assert!(sends.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn revoked_lease_cannot_open_replay() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let (replay, sends) = recorder(&hub);
    let session = id(14);
    hub.session(session, "idle", 0, "terminal", None).await?;
    message(&hub, session, Utc::now() - TimeDelta::seconds(1)).await?;
    hub.pool.revoke_fence();

    assert!(replay.open(fence).await.is_err());
    assert!(sends.lock().unwrap().is_empty());
    Ok(())
}

#[tokio::test]
async fn lease_lost_after_open_refuses_the_committed_turn_end() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let (replay, sends) = recorder(&hub);
    let session = id(15);
    hub.session(session, "active", 0, "terminal", None).await?;
    replay.open(fence).await?;
    let at = Utc::now();
    set_status(&hub, session, "idle", at).await?;
    message(&hub, session, at - TimeDelta::seconds(1)).await?;
    let variables = hub.stored_variables(session).await?;
    hub.pool.revoke_fence();

    assert!(
        replay
            .transition(effects(session, "idle", at))
            .await
            .is_err()
    );
    assert!(sends.lock().unwrap().is_empty());
    assert_eq!(hub.stored_variables(session).await?, variables);
    Ok(())
}

#[tokio::test]
async fn revoking_while_the_reservation_is_uncommitted_rolls_it_back() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let (replay, sends) = recorder(&hub);
    let session = id(32);
    hub.session(session, "active", 0, "terminal", None).await?;
    replay.open(fence).await?;
    let at = Utc::now();
    set_status(&hub, session, "idle", at).await?;
    message(&hub, session, at - TimeDelta::seconds(1)).await?;

    let mut connection = hub.pool.get().await?;
    connection
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, '{}'::jsonb)",
            &[&session],
        )
        .await?;
    let variables = hub.stored_variables(session).await?;
    let barrier = connection.transaction().await?;
    barrier
        .query_one(
            "SELECT session_id FROM session_variables WHERE session_id = $1 FOR NO KEY UPDATE",
            &[&session],
        )
        .await?;
    let (attempt, revoked) = tokio::join!(replay.transition(effects(session, "idle", at)), async {
        let waiting = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let reached: bool = barrier
                    .query_one(
                        "SELECT EXISTS (SELECT FROM pg_locks WHERE NOT granted
                         AND pg_backend_pid() = ANY(pg_blocking_pids(pid)))",
                        &[],
                    )
                    .await?
                    .get(0);
                if reached {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::task::yield_now().await;
            }
        })
        .await;
        if matches!(waiting, Ok(Ok(()))) {
            hub.pool.revoke_fence();
        }
        barrier.commit().await?;
        waiting.context("wait for the uncommitted replay reservation")??;
        Ok::<_, anyhow::Error>(())
    });

    revoked?;
    assert!(attempt.is_err());
    assert!(sends.lock().unwrap().is_empty());
    assert_eq!(hub.stored_variables(session).await?, variables);
    Ok(())
}

#[tokio::test]
async fn replacement_lease_after_open_does_not_authorize_an_old_replay() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let (replay, sends) = recorder(&hub);
    let session = id(20);
    hub.session(session, "active", 0, "terminal", None).await?;
    replay.open(fence).await?;
    let at = Utc::now();
    set_status(&hub, session, "idle", at).await?;
    message(&hub, session, at - TimeDelta::seconds(1)).await?;
    let variables = hub.stored_variables(session).await?;
    hub.pool
        .get()
        .await?
        .execute(
            "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
            &[&DEPLOYMENT],
        )
        .await?;
    hub.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));

    assert!(
        replay
            .transition(effects(session, "idle", at))
            .await
            .is_err()
    );
    assert!(sends.lock().unwrap().is_empty());
    assert_eq!(hub.stored_variables(session).await?, variables);
    Ok(())
}

#[tokio::test]
async fn shutdown_cancels_in_flight_replay_and_closes_admission() -> Result<()> {
    let (hub, fence) = fixture().await?;
    let started = Arc::new(Notify::new());
    let dispatch: Arc<Dispatch> = Arc::new({
        let started = Arc::clone(&started);
        move |_| -> BoxFut<'static, Result<LiveWake, DomainError>> {
            started.notify_one();
            Box::pin(std::future::pending())
        }
    });
    let replay = WakeReplay::new(Arc::clone(&hub.pool), LOCAL, dispatch);
    let session = id(10);
    hub.session(session, "idle", 0, "terminal", None).await?;
    replay.open(fence).await?;
    let turn_end = Utc::now();
    set_status(&hub, session, "idle", turn_end).await?;
    message(&hub, session, turn_end - TimeDelta::seconds(1)).await?;
    let (sent, closed) = tokio::join!(
        replay.transition(effects(session, "idle", turn_end)),
        async {
            tokio::time::timeout(Duration::from_secs(2), started.notified()).await?;
            tokio::time::timeout(Duration::from_secs(2), replay.close()).await??;
            Ok::<_, anyhow::Error>(())
        }
    );

    closed?;
    assert_eq!(sent?, None);
    assert_eq!(
        replay
            .transition(effects(session, "idle", turn_end))
            .await?,
        None
    );
    Ok(())
}
