use std::sync::atomic::Ordering;

use anyhow::Result;
use serde_json::json;
use uuid::Uuid;

use super::{CompletionHandoff, FIRST, Hub, MACHINE, RUN, SECOND};
use crate::completion_delivery::native::DeliveryResult;

#[tokio::test]
async fn native_delivery_recovers_committed_wake_intent_once() -> Result<()> {
    let hub = Hub::new().await?;
    // The first owner committed the notice and consumed the subscriber, then stopped
    // before it could dispatch the wake. Only the mailbox row survives the crash.
    hub.run(RUN, MACHINE, "success", None, &[]).await?;
    let result = json!({"status": "success", "run_id": RUN, "wake_requested": true});
    let id = hub
        .mailbox
        .write_completion_notice(FIRST, RUN, result.as_object().unwrap(), "Done")
        .await?
        .expect("the fixture session exists");

    hub.delivery().recover().await?;
    hub.delivery().recover().await?;
    assert_eq!(*hub.wakes.delivered.lock().unwrap(), [(id, FIRST)]);
    assert_eq!(hub.notices(RUN).await?.len(), 1);
    assert!(hub.subscribers(RUN).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn native_delivery_retries_a_transient_wake_without_writing_another_notice() -> Result<()> {
    let hub = Hub::new().await?;
    hub.run(RUN, MACHINE, "success", None, &[FIRST]).await?;
    hub.wakes.fail_next.store(true, Ordering::Release);

    assert_eq!(hub.delivery().recover().await?, DeliveryResult::RetryWake);
    assert!(hub.subscribers(RUN).await?.is_empty());
    assert_eq!(hub.notices(RUN).await?.len(), 1);
    assert!(hub.wakes.sessions().is_empty());

    hub.wakes.defer_next.store(true, Ordering::Release);
    assert_eq!(hub.delivery().recover().await?, DeliveryResult::Settled);
    assert!(hub.wakes.sessions().is_empty());

    assert_eq!(hub.delivery().recover().await?, DeliveryResult::Settled);
    assert_eq!(hub.notices(RUN).await?.len(), 1);
    assert_eq!(hub.wakes.sessions(), [FIRST]);
    Ok(())
}

#[tokio::test]
async fn native_delivery_leaves_a_foreign_recipient_wake_intent_untouched() -> Result<()> {
    let hub = Hub::new().await?;
    hub.run(RUN, MACHINE, "success", None, &[]).await?;
    let client = hub.pool.get().await?;
    client
        .execute(
            "UPDATE sessions SET machine_id = $1 WHERE id = $2",
            &[&super::FOREIGN, &SECOND],
        )
        .await?;
    drop(client);
    let result = json!({"status": "success", "run_id": RUN, "wake_requested": true});
    hub.mailbox
        .write_completion_notice(SECOND, RUN, result.as_object().unwrap(), "Done")
        .await?
        .expect("the fixture session exists");
    let original = hub.notices(RUN).await?;
    let message_id = hub
        .pool
        .get()
        .await?
        .query_one(
            "SELECT id FROM inter_session_messages WHERE to_session = $1",
            &[&SECOND],
        )
        .await?
        .get(0);

    hub.delivery().recover().await?;
    assert_eq!(hub.notices(RUN).await?, original);
    assert!(
        hub.mailbox
            .get(message_id)
            .await?
            .expect("the notice was retained")
            .delivered_at
            .is_none()
    );
    assert!(hub.wakes.sessions().is_empty());
    Ok(())
}

#[tokio::test]
async fn native_delivery_live_and_recovery_coalesce() -> Result<()> {
    let hub = Hub::new().await?;
    hub.run(RUN, MACHINE, "success", None, &[FIRST, SECOND])
        .await?;
    let first = hub.delivery();
    let restarted = hub.delivery();
    let handoff = CompletionHandoff::Existing {
        run_id: RUN,
        message: Some("The live ending committed".into()),
    };
    let (live, recovered) = tokio::join!(first.deliver(&handoff), restarted.recover());
    live?;
    recovered?;
    assert_eq!(hub.notices(RUN).await?.len(), 2);
    assert!(hub.subscribers(RUN).await?.is_empty());
    assert_eq!(hub.wakes.sessions(), [FIRST, SECOND]);
    Ok(())
}

#[tokio::test]
async fn native_delivery_ignores_an_externally_originated_completion_row() -> Result<()> {
    let hub = Hub::new().await?;
    hub.run(RUN, MACHINE, "success", None, &[FIRST]).await?;
    let external = Uuid::new_v4();
    let metadata = json!({"completion_id": RUN, "wake_requested": true});
    let client = hub.pool.get().await?;
    client
        .execute(
            "INSERT INTO inter_session_messages
                 (id, from_session, to_session, content, priority, sent_at, message_type, metadata_json)
             VALUES ($1, $2, $3, 'External notice', 'normal', now(), 'completion_notification', $4)",
            &[&external, &SECOND, &FIRST, &metadata],
        )
        .await?;
    drop(client);

    hub.delivery().recover().await?;
    assert!(hub.subscribers(RUN).await?.is_empty());
    assert_eq!(hub.notices(RUN).await?.len(), 2);
    let wakes = hub.wakes.delivered.lock().unwrap();
    let [(woken, session)] = wakes.as_slice() else {
        panic!("expected one wake");
    };
    assert_ne!(*woken, external);
    assert_eq!(*session, FIRST);
    Ok(())
}
