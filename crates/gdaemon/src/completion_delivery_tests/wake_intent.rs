use anyhow::Result;
use serde_json::json;

use super::{CompletionHandoff, FIRST, Hub, MACHINE, RUN, SECOND};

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
    assert_eq!(*hub.wakes.0.lock().unwrap(), [(id, FIRST)]);
    assert_eq!(hub.notices(RUN).await?.len(), 1);
    assert!(hub.subscribers(RUN).await?.is_empty());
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

    hub.delivery().recover().await?;
    assert_eq!(hub.notices(RUN).await?, original);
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
