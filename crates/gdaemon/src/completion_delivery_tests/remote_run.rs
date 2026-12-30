//! Runs whose process lived on another machine. Nodes deliver nothing themselves, so
//! the hub settles their endings; each recipient is still woken by its own machine.

use anyhow::Result;

use super::{CompletionHandoff, FIRST, FOREIGN, Hub, RUN, SECOND};

fn ending() -> CompletionHandoff {
    CompletionHandoff::Existing {
        run_id: RUN,
        message: Some("The remote ending committed".into()),
    }
}

#[tokio::test]
async fn native_delivery_settles_a_remote_run_live_once() -> Result<()> {
    let hub = Hub::new().await?;
    hub.run(RUN, FOREIGN, "success", None, &[FIRST]).await?;

    hub.delivery().deliver(&ending()).await?;
    assert_eq!(hub.notices(RUN).await?.len(), 1);
    assert!(hub.subscribers(RUN).await?.is_empty());
    assert_eq!(hub.wakes.sessions(), [FIRST]);

    hub.delivery().recover().await?;
    assert_eq!(hub.notices(RUN).await?.len(), 1);
    assert_eq!(hub.wakes.sessions(), [FIRST]);
    Ok(())
}

#[tokio::test]
async fn native_delivery_recovers_a_remote_run_after_a_refused_handoff_once() -> Result<()> {
    let hub = Hub::new().await?;
    // The run's ending is committed before its handoff, so a refusal leaves only the
    // terminal row and its subscriber behind.
    hub.run(RUN, FOREIGN, "success", None, &[FIRST]).await?;
    let owner = hub.refuse_settlement().await?;
    assert!(hub.delivery().deliver(&ending()).await.is_err());
    assert_eq!(hub.subscribers(RUN).await?, [FIRST]);
    assert!(hub.notices(RUN).await?.is_empty());
    assert!(hub.wakes.sessions().is_empty());
    owner
        .batch_execute("DROP TRIGGER refuse_native_completion ON completion_subscribers")
        .await?;

    hub.delivery().recover().await?;
    hub.delivery().recover().await?;
    assert!(hub.subscribers(RUN).await?.is_empty());
    assert_eq!(hub.notices(RUN).await?.len(), 1);
    assert_eq!(hub.wakes.sessions(), [FIRST]);
    Ok(())
}

#[tokio::test]
async fn native_delivery_leaves_a_remote_recipients_wake_to_its_own_machine() -> Result<()> {
    let hub = Hub::new().await?;
    hub.run(RUN, FOREIGN, "success", None, &[FIRST, SECOND])
        .await?;
    hub.pool
        .get()
        .await?
        .execute(
            "UPDATE sessions SET machine_id = $1 WHERE id = $2",
            &[&FOREIGN, &SECOND],
        )
        .await?;

    hub.delivery().deliver(&ending()).await?;
    hub.delivery().recover().await?;
    let notices = hub.notices(RUN).await?;
    let recipients: Vec<_> = notices.iter().map(|(session, ..)| *session).collect();
    assert_eq!(recipients, [FIRST, SECOND]);
    assert!(hub.subscribers(RUN).await?.is_empty());
    assert_eq!(hub.wakes.sessions(), [FIRST]);
    Ok(())
}
