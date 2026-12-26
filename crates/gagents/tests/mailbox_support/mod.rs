use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use chrono::{TimeZone, Utc};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::json;
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

use super::{Message, WakeDispatcher, WakeOutcome};

pub(super) struct Fixture {
    pub(super) client: Client,
    pub(super) pool: Pool,
    pub(super) _database: RunDatabase,
}

impl Fixture {
    pub(super) async fn open() -> Result<Self> {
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

    pub(super) async fn message(&self) -> Result<Message> {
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

pub(super) struct RecordingWake {
    pool: Arc<Pool>,
    committed_ids: Vec<Uuid>,
    pub(super) seen: Mutex<Vec<Uuid>>,
    fail: bool,
}

impl WakeDispatcher for RecordingWake {
    fn dispatch<'a>(
        &'a self,
        messages: &'a [Message],
    ) -> BoxFut<'a, Result<Vec<WakeOutcome>, DomainError>> {
        Box::pin(async move {
            // A different transaction must see the entire batch before any wake.
            self.pool
                .transaction(None, async |tx| {
                    for id in &self.committed_ids {
                        assert!(
                            tx.query_opt(
                                "SELECT id FROM inter_session_messages WHERE id = $1",
                                &[id],
                            )
                            .await?
                            .is_some(),
                            "wake preceded durable commit"
                        );
                    }
                    Ok::<_, TransactionError>(())
                })
                .await
                .map_err(DomainError::internal)?;
            self.seen
                .lock()
                .unwrap()
                .extend(messages.iter().map(|message| message.id));
            if self.fail {
                return Err(DomainError::new(
                    DomainErrorClass::Unavailable,
                    "fixture wake failed",
                ));
            }
            Ok(messages
                .iter()
                .map(|message| WakeOutcome {
                    message_id: message.id,
                    session_id: message.to_session,
                    delivered: true,
                    details: json!({"method": "fixture"}),
                })
                .collect())
        })
    }
}

impl RecordingWake {
    pub(super) fn new(pool: Arc<Pool>, committed_ids: Vec<Uuid>, fail: bool) -> Arc<Self> {
        Arc::new(Self {
            pool,
            committed_ids,
            seen: Mutex::new(Vec::new()),
            fail,
        })
    }
}
