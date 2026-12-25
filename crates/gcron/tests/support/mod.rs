use anyhow::Result;
use chrono::{DateTime, Utc};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::SchemaRunner;
use gobby_core::write_fence::WriteFence;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

pub struct TestDb {
    pub client: Client,
    #[allow(
        dead_code,
        reason = "read-only test targets use the raw fixture client"
    )]
    pub pool: Arc<Pool>,
    #[allow(
        dead_code,
        reason = "only explicit fixture teardown joins the client task"
    )]
    io: tokio::task::JoinHandle<Result<(), tokio_postgres::Error>>,
    run: RunDatabase,
    pub project: Uuid,
    pub other_project: Uuid,
}

impl TestDb {
    #[allow(
        clippy::print_stderr,
        reason = "isolated database tests report when DATABASE_URL is unset"
    )]
    pub async fn open() -> Result<Option<Self>> {
        let url = match database_url_for_tests() {
            Ok(url) => url,
            Err(DbUrlError::Unset) => {
                eprintln!("skipped: DATABASE_URL is not set");
                return Ok(None);
            }
            Err(error) => return Err(error.into()),
        };
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        let run = tokio::task::spawn_blocking(move || -> Result<RunDatabase> {
            let run = start_run_database(&guard)?;
            let mut connection = connect_readwrite_without_grant(run.url())?;
            SchemaRunner::new(&mut connection, "public")?
                .with_catalog_lock_wait(
                    SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                    SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                )
                .apply()?;
            Ok(run)
        })
        .await??;
        let (client, io) = tokio_postgres::connect(run.url(), NoTls).await?;
        let io = tokio::spawn(io);
        let project = Uuid::new_v4();
        let other_project = Uuid::new_v4();
        client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'cron-fixture'), ($2, 'cron-foreign')",
                &[&project, &other_project],
            )
            .await?;
        client.batch_execute(
            "INSERT INTO deployment_runtime (deployment_token, fencing_epoch, grant_signing_secret)
             VALUES ('cron-job-fence', 1, 'fixture')",
        ).await?;
        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 4,
                application_name: "gobby-gdaemon-cron-test".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?
        .with_fence(WriteFence::new("cron-job-fence", 1));
        Ok(Some(Self {
            client,
            pool: Arc::new(pool),
            io,
            run,
            project,
            other_project,
        }))
    }

    pub fn url(&self) -> &str {
        self.run.url()
    }

    /// Finish the connection before the run database is dropped with FORCE.
    #[allow(dead_code, reason = "some test targets let the run database drop")]
    pub async fn close(self) -> Result<()> {
        drop(self.pool);
        drop(self.client);
        self.io.await??;
        self.run.teardown()?;
        Ok(())
    }

    pub async fn connect(&self) -> Result<Client> {
        connect(self.url()).await
    }
}

async fn connect(url: &str) -> Result<Client> {
    let (client, io) = tokio_postgres::connect(url, NoTls).await?;
    tokio::spawn(async move { io.await.expect("isolated Cron test connection") });
    Ok(client)
}

pub fn service_case(id: &str) -> Value {
    let catalog: Value = serde_json::from_str(include_str!(
        "../../../../tests/contracts/catalog/catalog_cron/services.json"
    ))
    .expect("parse recorded Cron service vectors");
    catalog["cases"]
        .as_array()
        .expect("cases")
        .iter()
        .find(|case| case["id"] == id)
        .unwrap_or_else(|| panic!("missing case {id}"))
        .clone()
}

pub fn fixed_now() -> DateTime<Utc> {
    "2027-01-15T12:00:00Z".parse().expect("fixed test instant")
}

pub async fn seed_job(
    client: &Client,
    id: Uuid,
    project: Uuid,
    name: &str,
    is_system: bool,
    created: DateTime<Utc>,
) -> Result<()> {
    client
        .execute(
            "INSERT INTO cron_jobs (id, project_id, name, schedule_type, interval_seconds,
          timezone, action_type, action_config, is_system, next_run_at, created_at, updated_at)
         VALUES ($1, $2, $3, 'interval', 90, 'UTC', 'shell', '{\"command\":\"true\"}', $4,
                 $5, $5, $5)",
            &[&id, &project, &name, &is_system, &created],
        )
        .await?;
    Ok(())
}
