use std::cell::Cell;
use std::collections::BTreeMap;
use std::time::Duration;

use anyhow::Result;
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::SchemaRunner;
use gobby_skills::refresh::{RefreshSource, refresh};
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

struct Fixture {
    client: Client,
    pool: Pool,
    id: Uuid,
    _run: RunDatabase,
}

impl Fixture {
    async fn open() -> Result<Option<Self>> {
        let url = match database_url_for_tests() {
            Ok(url) => url,
            Err(DbUrlError::Unset) => return Ok(None),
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
        let (client, connection) = tokio_postgres::connect(run.url(), NoTls).await?;
        tokio::spawn(connection);
        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-skills-tests".to_owned(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        let id = Uuid::new_v4();
        client
            .execute(
                "INSERT INTO skills (id, name, description, content, source, updated_at)
                 VALUES ($1, 'synthetic-refresh', 'Original', 'Original body', 'installed',
                         '2025-01-01T00:00:00Z')",
                &[&id],
            )
            .await?;
        client
            .execute(
                "INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash)
                 VALUES ($1, $2, 'guide.md', 'reference', 'a',
                         'ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb')",
                &[&Uuid::new_v4(), &id],
            )
            .await?;
        Ok(Some(Self {
            client,
            pool,
            id,
            _run: run,
        }))
    }

    async fn state(&self) -> Result<Value, tokio_postgres::Error> {
        self.client
            .query_one(
                "SELECT jsonb_build_object(
                  'description', s.description, 'content', s.content,
                  'updated_at', s.updated_at, 'files', COALESCE((
                      SELECT jsonb_object_agg(f.path, f.content)
                        FROM skill_files f
                       WHERE f.skill_id = s.id AND f.deleted_at IS NULL
                  ), '{}'::jsonb))
               FROM skills s WHERE s.id = $1",
                &[&self.id],
            )
            .await?
            .try_get(0)
    }
}

fn source() -> RefreshSource {
    RefreshSource {
        document: b"---\nname: synthetic-refresh\ndescription: Refreshed\n---\nRefreshed body\n"
            .to_vec(),
        files: Some(BTreeMap::from([(
            "notes.md".to_owned(),
            "Refreshed notes".to_owned(),
        )])),
    }
}

#[tokio::test]
async fn refresh_prepare_failure_preserves_current_snapshot() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let before = fixture.state().await?;
    let notified = Cell::new(false);
    let failure = refresh(
        &fixture.pool,
        fixture.id,
        async || {
            Err(DomainError::new(
                DomainErrorClass::Validation,
                "Fixture acquisition failed",
            ))
        },
        |_| notified.set(true),
    )
    .await
    .expect_err("acquisition failure must be returned");
    assert_eq!(failure.class(), DomainErrorClass::Validation);
    assert_eq!(failure.message(), "Fixture acquisition failed");
    assert_eq!(fixture.state().await?, before);
    assert!(!notified.get());
    Ok(())
}

#[tokio::test]
async fn stale_refresh_preserves_newer_snapshot() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let notified = Cell::new(false);
    let newer = Cell::new(None::<Value>);
    let result = refresh(
        &fixture.pool,
        fixture.id,
        async || {
            fixture.client.execute(
                "UPDATE skill_files SET content = 'Concurrent companion edit', updated_at = now()
                   WHERE skill_id = $1 AND path = 'guide.md'",
                &[&fixture.id],
            ).await.map_err(DomainError::internal)?;
            newer.set(Some(fixture.state().await.map_err(DomainError::internal)?));
            Ok(source())
        },
        |_| notified.set(true),
    )
    .await;
    assert!(matches!(result, Err(error) if error.class() == DomainErrorClass::Conflict));
    let newer = newer
        .into_inner()
        .expect("the acquisition performed a concurrent write");
    assert_eq!(
        newer["files"],
        json!({"guide.md": "Concurrent companion edit"})
    );
    assert_eq!(fixture.state().await?, newer);
    assert!(!notified.get());
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn fresh_refresh_publishes_once_after_commit() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let before = fixture.state().await?;
    let observed = Cell::new(None);
    let runtime = tokio::runtime::Handle::current();
    refresh(
        &fixture.pool,
        fixture.id,
        async || Ok(source()),
        |id| {
            let state = tokio::task::block_in_place(|| runtime.block_on(fixture.state()));
            observed.set(Some((id, state)));
        },
    )
    .await
    .expect("a fresh snapshot must publish");
    let (published_id, at_notification) = observed.into_inner().expect("notification after commit");
    assert_eq!(published_id, fixture.id);
    let after = fixture.state().await?;
    assert_eq!(at_notification?, after);
    assert_eq!(after["description"], "Refreshed");
    assert_eq!(after["content"], "Refreshed body");
    assert_eq!(after["files"], json!({"notes.md": "Refreshed notes"}));
    assert_ne!(after["updated_at"], before["updated_at"]);
    Ok(())
}
