use std::time::Duration;

use anyhow::Result;
use chrono::{TimeZone, Utc};
use gobby_agents::messaging::mailbox::{Message, get_in, insert_in};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::json;
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

struct Fixture {
    client: Client,
    pool: Pool,
    _database: RunDatabase,
}

impl Fixture {
    async fn open() -> Result<Self> {
        let url = database_url_for_tests()?;
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        let database = tokio::task::spawn_blocking(move || {
            let identity = schema_identity();
            start_migrated_run_database(
                &guard,
                identity.runner_protocol_version,
                &identity.root_hash,
                |url| {
                    let mut client = connect_readwrite_without_grant(url)?;
                    SchemaRunner::new(&mut client, "public")?.apply()?;
                    Ok(())
                },
            )
        })
        .await??;
        let (client, conn) = tokio_postgres::connect(database.url(), NoTls).await?;
        tokio::spawn(conn);
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-mailbox-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        Ok(Self {
            client,
            pool,
            _database: database,
        })
    }

    async fn message(&self) -> Result<Message> {
        let user = Uuid::new_v4();
        let machine = Uuid::new_v4();
        let project = Uuid::new_v4();
        let sender = Uuid::new_v4();
        let recipient = Uuid::new_v4();
        self.client
            .execute(
                "INSERT INTO users (id, email, name, password_hash)
                 VALUES ($1, 'mailbox@example.invalid', 'fixture', 'fixture')",
                &[&user],
            )
            .await?;
        self.client
            .execute(
                "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
                &[&machine, &user],
            )
            .await?;
        self.client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'mailbox-fixture')",
                &[&project],
            )
            .await?;
        for (id, name) in [(sender, "sender"), (recipient, "recipient")] {
            self.client
                .execute(
                    "INSERT INTO sessions (id, external_id, machine_id, source, project_id, status)
                     VALUES ($1, $2, $3, 'codex', $4, 'idle')",
                    &[&id, &name, &machine, &project],
                )
                .await?;
        }
        Ok(Message {
            id: Uuid::new_v4(),
            from_session: sender,
            to_session: recipient,
            content: "synthetic hello".into(),
            priority: "normal".into(),
            sent_at: Utc
                .with_ymd_and_hms(2026, 11, 3, 10, 0, 0)
                .single()
                .unwrap(),
            message_type: "message".into(),
            metadata: Some(json!({"wake_requested": true})),
            delivered_at: None,
        })
    }
}

#[tokio::test]
async fn committed_message_is_durable_before_any_wake() -> Result<()> {
    let fixture = Fixture::open().await?;
    let message = fixture.message().await?;
    fixture
        .pool
        .transaction(None, async |tx| insert_in(tx, &message).await)
        .await?;

    // Independent connection observes persistence before any wake is attempted.
    let raw = fixture
        .client
        .query_opt(
            "SELECT from_session, to_session, content, priority, sent_at,
                    message_type, metadata_json, delivered_at
             FROM inter_session_messages WHERE id = $1",
            &[&message.id],
        )
        .await?;
    assert!(
        raw.is_some(),
        "a committed send must persist before wake dispatch"
    );
    let raw = raw.unwrap();
    assert_eq!(raw.get::<_, Uuid>(0), message.from_session);
    assert_eq!(raw.get::<_, Uuid>(1), message.to_session);
    assert_eq!(raw.get::<_, String>(2), message.content);
    assert_eq!(raw.get::<_, String>(3), message.priority);
    assert_eq!(raw.get::<_, chrono::DateTime<Utc>>(4), message.sent_at);
    assert_eq!(raw.get::<_, String>(5), message.message_type);
    assert_eq!(raw.get::<_, Option<serde_json::Value>>(6), message.metadata);
    assert_eq!(raw.get::<_, Option<chrono::DateTime<Utc>>>(7), None);
    let stored = fixture
        .pool
        .transaction(None, async |tx| get_in(tx, message.id).await)
        .await?;
    assert_eq!(stored, Some(message));
    Ok(())
}

#[tokio::test]
async fn aborted_message_transaction_leaves_no_row() -> Result<()> {
    let fixture = Fixture::open().await?;
    let message = fixture.message().await?;
    let outcome: Result<(), TransactionError> = fixture
        .pool
        .transaction(None, async |tx| {
            insert_in(tx, &message).await?;
            assert_eq!(get_in(tx, message.id).await?, Some(message.clone()));
            Err(TransactionError::Aborted)
        })
        .await;
    assert!(matches!(outcome, Err(TransactionError::Aborted)));
    let raw = fixture
        .client
        .query_opt(
            "SELECT id FROM inter_session_messages WHERE id = $1",
            &[&message.id],
        )
        .await?;
    assert!(
        raw.is_none(),
        "an aborted send must leave no queued message"
    );
    Ok(())
}
