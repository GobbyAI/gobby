use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::SchemaRunner;
use gobby_skills::registry::Registry;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use serde_json::json;
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

struct Fixture {
    client: Client,
    registry: Registry,
    _database: RunDatabase,
}

impl Fixture {
    async fn open() -> Result<Option<Self>> {
        let url = match database_url_for_tests() {
            Ok(url) => url,
            Err(DbUrlError::Unset) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
        let database = tokio::task::spawn_blocking(move || -> Result<RunDatabase> {
            let database = start_run_database(&guard)?;
            let mut connection = connect_readwrite_without_grant(database.url())?;
            SchemaRunner::new(&mut connection, "public")?.apply()?;
            Ok(database)
        })
        .await??;
        let (client, connection) = tokio_postgres::connect(database.url(), NoTls).await?;
        tokio::spawn(async move { connection.await.expect("isolated startup test connection") });
        let pool = Pool::build(
            database.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-skills-startup-tests".into(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        Ok(Some(Self {
            client,
            registry: Registry::new(pool, |_| {}),
            _database: database,
        }))
    }

    async fn retired(&self, skill: Uuid) -> Result<bool> {
        let row = self
            .client
            .query_one(
                "SELECT deleted_at IS NOT NULL FROM skills WHERE id = $1",
                &[&skill],
            )
            .await?;
        Ok(row.try_get(0)?)
    }
}

struct Checkout(PathBuf);

impl Checkout {
    fn new() -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!("gobby-skills-startup-{}", Uuid::new_v4()));
        fs::create_dir(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Checkout {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn bundled_sync_uses_embedded_tree_and_preserves_overrides() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let restored = Uuid::new_v4();
    let override_id = Uuid::new_v4();
    fixture
        .client
        .execute(
            "INSERT INTO skills (id, name, description, content, source, metadata, deleted_at)
         VALUES ($1, 'synthetic-restore', 'Old', 'Old', 'installed', '{\"gobby\":{}}', now()),
                ($2, 'synthetic-override', 'User override', 'Keep me', 'installed', '{}', NULL)",
            &[&restored, &override_id],
        )
        .await?;
    let assets: [(&str, &[u8]); 3] = [
        ("skills/synthetic-restore/SKILL.md", b"---\nname: synthetic-restore\ndescription: Restored asset\nmetadata:\n  gobby: {}\n---\n\nBundled body.\n"),
        ("skills/synthetic-new/SKILL.md", b"---\nname: synthetic-new\ndescription: New asset\nmetadata:\n  gobby: {}\n---\n\nNew bundled body.\n"),
        ("skills/synthetic-override/SKILL.md", b"---\nname: synthetic-override\ndescription: Bundle copy\nmetadata:\n  gobby: {}\n---\n\nBundle copy.\n"),
    ];

    fixture
        .registry
        .reconcile_bundled_skills(assets)
        .await
        .context("expected embedded Skills reconciliation to succeed")?;
    let restored_row = fixture.client.query_one(
        "SELECT description, content, source_path, deleted_at IS NULL FROM skills WHERE id = $1",
        &[&restored],
    ).await?;
    assert_eq!(restored_row.try_get::<_, String>(0)?, "Restored asset");
    assert!(
        restored_row
            .try_get::<_, String>(1)?
            .contains("Bundled body.")
    );
    let source_path: String = restored_row.try_get(2)?;
    assert!(
        source_path.ends_with("skills/synthetic-restore/SKILL.md"),
        "{source_path}"
    );
    assert!(restored_row.try_get::<_, bool>(3)?);
    let new_row = fixture.client.query_one(
        "SELECT content, source FROM skills WHERE name = 'synthetic-new' AND deleted_at IS NULL",
        &[],
    ).await?;
    assert!(
        new_row
            .try_get::<_, String>(0)?
            .contains("New bundled body.")
    );
    assert_eq!(new_row.try_get::<_, String>(1)?, "installed");
    let override_row = fixture
        .client
        .query_one(
            "SELECT description, content FROM skills WHERE id = $1 AND deleted_at IS NULL",
            &[&override_id],
        )
        .await?;
    assert_eq!(override_row.try_get::<_, String>(0)?, "User override");
    assert_eq!(override_row.try_get::<_, String>(1)?, "Keep me");
    Ok(())
}

#[tokio::test]
async fn project_sync_refuses_retirement_after_partial_scan_or_listing() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let checkout = Checkout::new()?;
    let unreadable = checkout.0.join(".gobby/skills/malformed");
    fs::create_dir_all(&unreadable)?;
    fs::write(unreadable.join("SKILL.md"), [0xff])?;
    let project_id = Uuid::new_v4();
    fs::write(
        checkout.0.join(".gobby/project.json"),
        json!({"id": project_id}).to_string(),
    )?;
    let owned = Uuid::new_v4();
    let manual = Uuid::new_v4();
    fixture
        .client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'Startup fixture')",
            &[&project_id],
        )
        .await?;
    fixture.client.execute(
        "INSERT INTO skills (id, name, description, content, source, project_id, metadata)
         VALUES ($1, 'synthetic-orphan', 'Owned', 'Owned', 'project', $3, '{\"project_sync\":{\"owner\":\"gobby\"}}'),
                ($2, 'synthetic-manual', 'Manual', 'Manual', 'project', $3, '{}')",
        &[&owned, &manual, &project_id],
    ).await?;

    let _partial = fixture
        .registry
        .reconcile_project_skills(project_id, &checkout.0)
        .await;
    assert!(!fixture.retired(owned).await?);
    assert!(!fixture.retired(manual).await?);

    fs::remove_dir_all(unreadable)?;
    fixture
        .client
        .batch_execute("ALTER TABLE skills RENAME TO skills_offline")
        .await?;
    let listing = fixture
        .registry
        .reconcile_project_skills(project_id, &checkout.0)
        .await;
    fixture
        .client
        .batch_execute("ALTER TABLE skills_offline RENAME TO skills")
        .await?;
    assert!(
        listing.is_err(),
        "an unavailable live-row listing must fail"
    );
    assert!(!fixture.retired(owned).await?);
    assert!(!fixture.retired(manual).await?);

    fixture
        .registry
        .reconcile_project_skills(project_id, &checkout.0)
        .await
        .context("expected complete project Skills reconciliation to succeed")?;
    assert!(fixture.retired(owned).await?);
    assert!(!fixture.retired(manual).await?);
    Ok(())
}
