use std::sync::Arc;

use anyhow::Result;
use gobby_core::write_fence::WriteFence;
use gobby_daemon::mcp::task_close_candidate::LandingMailbox;
use gobby_tasks::landing::{LandingMessages, MessageNotStored};
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

use super::{CALLER, FENCE, HOLDER, Hub};

const CONTENT: &str = "Landed the disposable candidate.";

async fn client(hub: &Hub) -> Result<Client> {
    let (client, connection) = tokio_postgres::connect(hub._database.url(), NoTls).await?;
    tokio::spawn(connection);
    Ok(client)
}

async fn count(client: &Client) -> Result<i64> {
    Ok(client
        .query_one("SELECT count(*) FROM inter_session_messages", &[])
        .await?
        .get(0))
}

#[tokio::test]
async fn landing_mailbox_stores_one_exact_message_without_wake() -> Result<()> {
    let hub = Hub::open().await?;
    let sender = Uuid::parse_str(CALLER)?;
    let recipient = Uuid::parse_str(HOLDER)?;
    let mailbox = LandingMailbox::new(Arc::clone(&hub.pool));
    assert_eq!(mailbox.store(sender, recipient, CONTENT).await, Ok(()));

    let client = client(&hub).await?;
    let row = client
        .query_one(
            "SELECT from_session, to_session, content, delivered_at IS NULL,
                    (metadata_json ->> 'wake_requested') IS NOT DISTINCT FROM 'true'
             FROM inter_session_messages",
            &[],
        )
        .await?;
    assert_eq!(count(&client).await?, 1);
    assert_eq!(row.get::<_, Uuid>(0), sender);
    assert_eq!(row.get::<_, Uuid>(1), recipient);
    assert_eq!(row.get::<_, &str>(2), CONTENT);
    assert!(row.get::<_, bool>(3), "the notice is still pending");
    assert!(!row.get::<_, bool>(4), "the notice has no wake intent");
    Ok(())
}

#[tokio::test]
async fn landing_mailbox_rejects_lost_and_replaced_leases() -> Result<()> {
    let hub = Hub::open().await?;
    let client = client(&hub).await?;
    let sender = Uuid::parse_str(CALLER)?;
    let recipient = Uuid::parse_str(HOLDER)?;
    let mailbox = LandingMailbox::new(Arc::clone(&hub.pool));

    hub.pool.revoke_fence();
    assert_eq!(
        mailbox.store(sender, recipient, "lost lease").await,
        Err(MessageNotStored)
    );
    assert_eq!(count(&client).await?, 0);

    hub.pool.rebind_fence(WriteFence::new(FENCE, 1));
    assert_eq!(
        client
            .execute(
                "UPDATE deployment_runtime SET fencing_epoch = 2 WHERE deployment_token = $1",
                &[&FENCE],
            )
            .await?,
        1
    );
    assert_eq!(
        mailbox.store(sender, recipient, "replaced lease").await,
        Err(MessageNotStored)
    );
    assert_eq!(count(&client).await?, 0);
    Ok(())
}

#[tokio::test]
async fn landing_mailbox_reports_an_unobserved_commit_without_resending() -> Result<()> {
    let hub = Hub::open().await?;
    let client = client(&hub).await?;
    client
        .batch_execute(
            "CREATE SEQUENCE landing_commit_attempt;
             CREATE FUNCTION end_landing_message_writer() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 PERFORM nextval('landing_commit_attempt');
                 PERFORM pg_catalog.pg_terminate_backend(pg_catalog.pg_backend_pid());
                 RETURN NEW;
             END
             $$;
             CREATE CONSTRAINT TRIGGER end_landing_message_writer
               AFTER INSERT ON inter_session_messages DEFERRABLE INITIALLY DEFERRED
               FOR EACH ROW EXECUTE FUNCTION end_landing_message_writer();",
        )
        .await?;
    let mailbox = LandingMailbox::new(Arc::clone(&hub.pool));
    assert_eq!(
        mailbox
            .store(Uuid::parse_str(CALLER)?, Uuid::parse_str(HOLDER)?, CONTENT)
            .await,
        Err(MessageNotStored)
    );
    let attempts = client
        .query_one(
            "SELECT is_called, last_value FROM landing_commit_attempt",
            &[],
        )
        .await?;
    assert!(
        attempts.get::<_, bool>(0),
        "the deferred trigger ran during COMMIT"
    );
    assert_eq!(attempts.get::<_, i64>(1), 1, "the adapter did not resend");
    assert_eq!(count(&client).await?, 0, "the terminated write rolled back");
    Ok(())
}
