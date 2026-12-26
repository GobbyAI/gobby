use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use gobby_agents::messaging::wake::LiveWake;
use gobby_core::domain_error::DomainError;
use gobby_core::family::FamilyContext;
use gobby_core::postgres_pool::FenceCapture;
use gobby_core::recovery_step::{RecoveryRegistry, RecoverySlot, StepTiming};
use gobby_core::route_family::BoxFut;
use gobby_core::write_fence::WriteFence;
use gobby_sessions::events::{StatusEffects, StatusTransition};
use gobby_sessions::{StatusWorker, mutate::update_status_in, status_sink_from};
use serde_json::Value;
use tokio::sync::Notify;
use uuid::Uuid;

use super::{Dispatch, WakeReplay};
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
    let (replay, sends) = recorder(&hub);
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
            &[&session, &(at + TimeDelta::seconds(1))],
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
