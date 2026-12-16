#![allow(dead_code)] // Each test binary uses a different subset.

//! An isolated run database with the recorded message captures
//! (`tests/contracts/v3/comms_ext_messages_row_*.json`) planted verbatim, as Python's
//! `LocalCommunicationsStore` (`src/gobby/storage/communications.py`) wrote them.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::{SchemaRunner, schema_identity};
use gobby_test_support::database::{RunDatabase, start_migrated_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use serde_json::Value;
use tokio_postgres::{Client, NoTls};

use crate::captures;

/// The recorded row captures, oldest first, each with the instant its `@ts:1@` stands for:
/// one with microseconds, as Python's `datetime.now(UTC)` writes them.
const CAPTURES: [(&str, &str); 3] = [
    (
        "comms_ext_messages_row_outbound_sent",
        "2026-01-02T03:04:05.123456Z",
    ),
    (
        "comms_ext_messages_row_inbound_threaded",
        "2026-01-02T03:04:06Z",
    ),
    ("comms_ext_messages_row_failed", "2026-01-02T03:04:07Z"),
];

/// The project the planted session belongs to.
pub const PROJECT: &str = "7c1d2e3f-0000-4000-8000-0000000000c3";

/// The planted session's sequence number in [`PROJECT`].
pub const SESSION_SEQ: i32 = 7;

/// The user, machine and project the planted session hangs from. The threaded capture's
/// session and identity ids reference rows the capture does not record; `plant_parents`
/// writes those under these.
const PARENT_ROWS: &str = "
INSERT INTO users (id, email, name, password_hash)
VALUES ('7c1d2e3f-0000-4000-8000-0000000000c1', 'comms-store@test.local', 'test', 'x');
INSERT INTO machines (id, hostname, owner_user_id)
VALUES ('7c1d2e3f-0000-4000-8000-0000000000c2', 'comms-store',
        '7c1d2e3f-0000-4000-8000-0000000000c1');
INSERT INTO projects (id, name)
VALUES ('7c1d2e3f-0000-4000-8000-0000000000c3', 'comms-store');
";

pub struct Fixture {
    pub client: Client,
    pub pool: Arc<Pool>,
    _database: RunDatabase,
}

impl Fixture {
    /// `None` when no test hub is configured.
    pub async fn open() -> Result<Option<Self>> {
        let url = match database_url_for_tests() {
            Ok(url) => url,
            Err(DbUrlError::Unset) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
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
        let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
        tokio::spawn(connection);
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-comms-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        Ok(Some(Self {
            client,
            pool: Arc::new(pool),
            _database: database,
        }))
    }

    /// Plant the comms_ext startup channels, then each capture's message row with the rows
    /// its identity and session ids reference. Returns the message rows, oldest first.
    pub async fn plant_captures(&self) -> Result<Vec<Value>> {
        captures::plant(
            &self.client,
            "comms_channels",
            &captures::startup_channels("comms_ext")?,
        )
        .await?;
        self.client.batch_execute(PARENT_ROWS).await?;
        let mut planted = Vec::new();
        for (case, (name, instant)) in (1_u16..).zip(CAPTURES) {
            for row in captures::recorded_rows(name, "comms_messages", case, &[instant])? {
                self.plant_parents(&row).await?;
                captures::plant(&self.client, "comms_messages", std::slice::from_ref(&row)).await?;
                planted.push(row);
            }
        }
        Ok(planted)
    }

    /// The session and identity a captured row names, keyed by its own ids.
    async fn plant_parents(&self, row: &Value) -> Result<()> {
        if let Some(session) = row["session_id"].as_str() {
            self.client
                .execute(
                    "INSERT INTO sessions \
                       (id, external_id, machine_id, source, project_id, seq_num) \
                     VALUES ($1::text::uuid, $1, '7c1d2e3f-0000-4000-8000-0000000000c2', \
                             'test', '7c1d2e3f-0000-4000-8000-0000000000c3', $2)",
                    &[&session, &SESSION_SEQ],
                )
                .await
                .context("plant the captured session")?;
        }
        if let Some(identity) = row["identity_id"].as_str() {
            let channel = row["channel_id"]
                .as_str()
                .context("a captured channel id")?;
            let user = row["metadata_json"]["external_user_id"]
                .as_str()
                .context("the captured sender")?;
            self.client
                .execute(
                    "INSERT INTO comms_identities \
                       (id, channel_id, external_user_id, external_username, session_id) \
                     VALUES ($1::text::uuid, $2::text::uuid, $3, $3, $4::text::uuid)",
                    &[&identity, &channel, &user, &row["session_id"].as_str()],
                )
                .await
                .context("plant the captured identity")?;
        }
        Ok(())
    }
}
