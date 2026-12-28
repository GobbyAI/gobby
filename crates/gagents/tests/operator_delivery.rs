//! The operator's inbound communications reach a session's mailbox once, under the lease, and
//! keep the wake they owe.

#[allow(dead_code, reason = "shared with tests/mailbox.rs")]
mod mailbox_support;

use std::sync::Arc;

use anyhow::Result;
use gobby_agents::messaging::operator::{OperatorDelivery, OperatorMailbox};
use gobby_agents::messaging::{Mailbox, Message, WakeDispatcher, WakeOutcome};
use gobby_core::hub_identity::system_session_id;
use gobby_core::postgres_pool::Pool;
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::RunDatabase;
use mailbox_support::{Fixture, RecordingWake};
use serde_json::{Map, Value, json};
use tokio_postgres::Client;
use uuid::Uuid;

const DEPLOYMENT: &str = "operator-delivery-fixture";
const CONTENT: &str = "  keep my spacing\n";

struct Hub {
    client: Client,
    pool: Arc<Pool>,
    machine: Uuid,
    recipient: Uuid,
    other: Uuid,
    message_id: Uuid,
    _database: RunDatabase,
}

type StoredRow = (Uuid, Uuid, Uuid, String, String, String, Option<Value>);

impl Hub {
    async fn open() -> Result<Self> {
        let fixture = Fixture::open().await?;
        let seeded = fixture.message().await?;
        let machine = fixture
            .client
            .query_one(
                "SELECT machine_id FROM sessions WHERE id = $1",
                &[&seeded.to_session],
            )
            .await?
            .get(0);
        let Fixture {
            client,
            pool,
            _database,
        } = fixture;
        Ok(Self {
            client,
            pool: Arc::new(pool),
            machine,
            recipient: seeded.to_session,
            other: seeded.from_session,
            message_id: Uuid::new_v4(),
            _database,
        })
    }

    /// A mailbox whose dispatcher checks that the row is committed before any wake.
    fn mailbox(&self, wake_fails: bool) -> (OperatorMailbox, Arc<RecordingWake>) {
        let wake = RecordingWake::new(self.pool.clone(), vec![self.message_id], wake_fails);
        let mailbox = Arc::new(Mailbox::new(self.pool.clone(), wake.clone()));
        (OperatorMailbox::new(mailbox, self.machine), wake)
    }

    fn delivery(&self) -> OperatorDelivery {
        OperatorDelivery {
            message_id: self.message_id,
            recipient: self.recipient,
            content: CONTENT.into(),
            metadata: metadata("4200"),
            operator_comms: true,
        }
    }

    async fn rows(&self) -> Result<Vec<StoredRow>> {
        Ok(self
            .client
            .query(
                "SELECT id, from_session, to_session, content, priority, message_type, \
                 metadata_json FROM inter_session_messages ORDER BY id",
                &[],
            )
            .await?
            .iter()
            .map(|row| {
                (
                    row.get(0),
                    row.get(1),
                    row.get(2),
                    row.get(3),
                    row.get(4),
                    row.get(5),
                    row.get(6),
                )
            })
            .collect())
    }

    fn expected(&self) -> StoredRow {
        (
            self.message_id,
            system_session_id(self.machine),
            self.recipient,
            CONTENT.into(),
            "normal".into(),
            "telegram_message".into(),
            Some(json!({
                "telegram_chat_id": "4200",
                "operator_comms": true,
                "wake_requested": true,
            })),
        )
    }
}

fn metadata(chat: &str) -> Map<String, Value> {
    Map::from_iter([("telegram_chat_id".into(), json!(chat))])
}

#[tokio::test]
async fn a_repeated_delivery_keeps_one_row_and_its_owed_wake() -> Result<()> {
    let hub = Hub::open().await?;
    // The first attempt commits and never wakes the seat.
    let (first, _) = hub.mailbox(true);
    first.deliver(hub.delivery()).await?;
    assert_eq!(hub.rows().await?, vec![hub.expected()]);

    let (retry, wake) = hub.mailbox(false);
    let wakes = retry.deliver(hub.delivery()).await?.wakes;
    assert_eq!(hub.rows().await?, vec![hub.expected()]);
    assert_eq!(*wake.seen.lock().unwrap(), vec![hub.message_id]);
    assert_eq!(wakes.len(), 1);
    assert!(wakes[0].delivered);

    hub.client
        .execute(
            "UPDATE inter_session_messages SET delivered_at = now()",
            &[],
        )
        .await?;
    retry.deliver(hub.delivery()).await?;
    assert_eq!(
        *wake.seen.lock().unwrap(),
        vec![hub.message_id],
        "a consumed row owes no wake"
    );
    Ok(())
}

#[tokio::test]
async fn another_row_under_the_message_id_is_refused() -> Result<()> {
    for (field, other) in [
        ("from_session", None),
        ("message_type", Some("message")),
        ("content", Some(CONTENT.trim())),
    ] {
        let hub = Hub::open().await?;
        hub.mailbox(true).0.deliver(hub.delivery()).await?;
        let other = other.map_or_else(|| hub.other.to_string(), str::to_owned);
        hub.client
            .batch_execute(&format!(
                "UPDATE inter_session_messages SET {field} = '{other}'"
            ))
            .await?;
        let stored = hub.rows().await?;
        assert_eq!(stored.len(), 1, "{field}");

        let (mailbox, wake) = hub.mailbox(false);
        let refused = mailbox.deliver(hub.delivery()).await;
        let error = refused.expect_err(field).to_string();
        assert!(!error.contains(CONTENT.trim()), "{field}: {error}");
        assert_eq!(hub.rows().await?, stored, "{field}");
        assert!(wake.seen.lock().unwrap().is_empty(), "{field}");
    }
    Ok(())
}

/// The operator chose another agent between the commit and the retry.
#[tokio::test]
async fn a_retry_after_the_target_changed_keeps_the_first_delivery() -> Result<()> {
    let hub = Hub::open().await?;
    hub.mailbox(true).0.deliver(hub.delivery()).await?;

    let mut changed = hub.delivery();
    changed.recipient = hub.other;
    changed.metadata = metadata("other");
    changed.operator_comms = false;
    let (retry, wake) = hub.mailbox(false);
    let delivered = retry.deliver(changed).await?;
    assert_eq!(delivered.recipient, hub.recipient);
    assert_eq!(hub.rows().await?, vec![hub.expected()]);
    assert_eq!(delivered.wakes.len(), 1);
    assert_eq!(delivered.wakes[0].session_id, hub.recipient);
    assert_eq!(*wake.seen.lock().unwrap(), vec![hub.message_id]);
    Ok(())
}

#[tokio::test]
async fn two_deliveries_at_once_store_one_row() -> Result<()> {
    let hub = Hub::open().await?;
    let (mailbox, _) = hub.mailbox(false);
    let (one, two) = tokio::join!(
        mailbox.deliver(hub.delivery()),
        mailbox.deliver(hub.delivery())
    );
    one?;
    two?;
    assert_eq!(hub.rows().await?, vec![hub.expected()]);
    Ok(())
}

/// Only the owner's own check may mark a message as the operator's.
#[tokio::test]
async fn the_operator_mark_never_comes_from_metadata() -> Result<()> {
    let hub = Hub::open().await?;
    let mut delivery = hub.delivery();
    delivery.operator_comms = false;
    delivery.metadata.extend([
        ("operator_comms".into(), json!(true)),
        ("wake_requested".into(), json!(false)),
        ("broadcast_id".into(), json!("forged")),
        ("broadcast".into(), json!({"target": "global"})),
    ]);
    hub.mailbox(false).0.deliver(delivery).await?;
    let mut expected = hub.expected();
    expected.6 = Some(json!({"telegram_chat_id": "4200", "wake_requested": true}));
    assert_eq!(hub.rows().await?, vec![expected]);
    Ok(())
}

#[tokio::test]
async fn blank_content_is_refused() -> Result<()> {
    let hub = Hub::open().await?;
    let mut delivery = hub.delivery();
    delivery.content = " \n".into();
    assert!(hub.mailbox(false).0.deliver(delivery).await.is_err());
    assert!(hub.rows().await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn a_message_is_delivered_only_under_the_lease() -> Result<()> {
    let hub = Hub::open().await?;
    hub.client
        .execute(
            "INSERT INTO deployment_runtime \
               (deployment_token, fencing_epoch, grant_signing_secret) \
             VALUES ($1, 2, 'synthetic')",
            &[&DEPLOYMENT],
        )
        .await?;
    let (mailbox, wake) = hub.mailbox(false);

    hub.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 1));
    let superseded = mailbox.deliver(hub.delivery()).await;
    assert!(superseded.is_err(), "a superseded lease delivered");
    hub.pool.revoke_fence();
    let revoked = mailbox.deliver(hub.delivery()).await;
    assert!(revoked.is_err(), "a revoked lease delivered");
    assert!(hub.rows().await?.is_empty());
    assert!(wake.seen.lock().unwrap().is_empty());

    hub.pool.rebind_fence(WriteFence::new(DEPLOYMENT, 2));
    mailbox.deliver(hub.delivery()).await?;
    assert_eq!(hub.rows().await?, vec![hub.expected()]);
    assert_eq!(*wake.seen.lock().unwrap(), vec![hub.message_id]);
    Ok(())
}
