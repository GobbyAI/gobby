use std::sync::mpsc::{self, TryRecvError};
use std::time::Duration;

use anyhow::Result;
use gobby_core::domain_error::DomainErrorClass;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::SchemaRunner;
use gobby_skills::model::{RegistryEvent, SkillUpdate};
use gobby_skills::registry::Registry;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use serde_json::{Value, json};
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

struct Fixture {
    client: Client,
    run: RunDatabase,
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
            SchemaRunner::new(&mut connection, "public")?.apply()?;
            Ok(run)
        })
        .await??;
        let client = connect(run.url()).await?;
        Ok(Some(Self { client, run }))
    }

    fn registry(
        &self,
        publish: impl Fn(RegistryEvent) + Send + Sync + 'static,
    ) -> Result<Registry> {
        let pool = Pool::build(
            self.run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-skills-tests".to_owned(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        Ok(Registry::new(pool, publish))
    }

    async fn skill(&self, name: &str, project: Option<Uuid>) -> Result<Uuid> {
        let id = Uuid::new_v4();
        let source = if project.is_some() {
            "project"
        } else {
            "installed"
        };
        self.client
            .execute(
                "INSERT INTO skills (id, name, description, content, project_id, source, metadata)
                 VALUES ($1, $2, 'Original', '# Synthetic', $3, $4, '{\"category\":\"synthetic\"}')",
                &[&id, &name, &project, &source],
            )
            .await?;
        Ok(id)
    }

    async fn file(&self, skill: Uuid) -> Result<()> {
        self.client
            .execute(
                "INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash)
                 VALUES ($1, $2, 'guide.md', 'reference', 'a',
                 'ca978112ca1bbdcafac231b39a23dc4da786eff8147c4e72b9807785afee48bb')",
                &[&Uuid::new_v4(), &skill],
            )
            .await?;
        Ok(())
    }
}

async fn connect(url: &str) -> Result<Client> {
    let (client, io) = tokio_postgres::connect(url, NoTls).await?;
    tokio::spawn(async move { io.await.expect("isolated Skills test connection") });
    Ok(client)
}

async fn deleted(client: &Client, id: Uuid) -> Result<(bool, bool)> {
    let row = client
        .query_one(
            "SELECT s.deleted_at IS NOT NULL, f.deleted_at IS NOT NULL
               FROM skills s JOIN skill_files f ON f.skill_id = s.id WHERE s.id = $1",
            &[&id],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

#[tokio::test]
async fn scoped_rows_precede_projection_and_stats() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let caller = Uuid::new_v4();
    let foreign = Uuid::new_v4();
    fixture
        .client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'skills-caller'), ($2, 'skills-foreign')",
            &[&caller, &foreign],
        )
        .await?;
    let global = fixture.skill("a-synthetic-global", None).await?;
    let own = fixture.skill("b-synthetic-caller", Some(caller)).await?;
    fixture.skill("c-synthetic-foreign", Some(foreign)).await?;
    let retired = fixture.skill("d-synthetic-retired", Some(caller)).await?;
    fixture
        .client
        .execute(
            "UPDATE skills SET deleted_at = now() WHERE id = $1",
            &[&retired],
        )
        .await?;

    let registry = fixture.registry(|_| {})?;
    let rows = registry.list(Some(caller)).await?;
    assert_eq!(
        rows.into_iter().map(|row| row.id).collect::<Vec<_>>(),
        [global, own]
    );
    assert_eq!(registry.stats(Some(caller)).await?.total, 2);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn registry_transactions_are_atomic_and_emit_once() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let success = fixture.skill("synthetic-delete", None).await?;
    let failure = fixture.skill("synthetic-rollback", None).await?;
    fixture.file(success).await?;
    fixture.file(failure).await?;
    fixture
        .client
        .batch_execute(&format!(
            "ALTER TABLE skill_files ADD CONSTRAINT test_reject_delete
             CHECK (skill_id <> '{failure}' OR deleted_at IS NULL)"
        ))
        .await?;
    let observer = connect(fixture.run.url()).await?;
    let runtime = tokio::runtime::Handle::current();
    let (send, events) = mpsc::channel();
    let registry = fixture.registry(move |event| {
        let RegistryEvent::Deleted { skill_id } = event;
        let state = tokio::task::block_in_place(|| runtime.block_on(deleted(&observer, skill_id)));
        send.send((skill_id, state))
            .expect("event receiver stays open");
    })?;

    registry.delete(success).await?;
    assert_eq!(deleted(&fixture.client, success).await?, (true, true));
    let (subject, visible_at_publish) = events.try_recv()?;
    assert_eq!(subject, success);
    assert_eq!(visible_at_publish?, (true, true));
    assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));

    assert!(registry.delete(failure).await.is_err());
    assert_eq!(deleted(&fixture.client, failure).await?, (false, false));
    assert!(matches!(events.try_recv(), Err(TryRecvError::Empty)));
    Ok(())
}

#[tokio::test]
async fn live_name_slot_null_scope_and_restore_conflict() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let name = "synthetic-reused-slot";
    let original = fixture.skill(name, None).await?;
    let replacement = Uuid::new_v4();
    let registry = fixture.registry(|_| {})?;

    registry.delete(original).await?;
    assert!(registry.create_installed(replacement, name).await.is_ok());
    let restore = registry.restore(original).await;
    assert!(matches!(restore, Err(ref error) if error.class() == DomainErrorClass::Conflict));
    let ids = fixture
        .client
        .query(
            "SELECT id FROM skills WHERE name = $1 AND project_id IS NULL AND deleted_at IS NULL",
            &[&name],
        )
        .await?;
    assert_eq!(
        ids.into_iter()
            .map(|row| row.get::<_, Uuid>(0))
            .collect::<Vec<_>>(),
        [replacement]
    );
    Ok(())
}

#[tokio::test]
async fn project_override_precedes_global_in_lookup_and_list() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let project = Uuid::new_v4();
    fixture
        .client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'skills-override')",
            &[&project],
        )
        .await?;
    let name = "nested/topic";
    let global = fixture.skill(name, None).await?;
    let own = fixture.skill(name, Some(project)).await?;
    assert_ne!(global, own);
    let registry = fixture.registry(|_| {})?;
    let rows = registry.list(Some(project)).await?;
    let matches: Vec<_> = rows.iter().filter(|row| row.name == name).collect();
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].id, own);
    let found = registry.delivery_lookup(Some(project), name).await?;
    assert_eq!(found.map(|row| row.id), Some(own));
    let found = registry.delivery_lookup(None, name).await?;
    assert_eq!(found.map(|row| row.id), Some(global));
    Ok(())
}

#[tokio::test]
async fn http_update_retains_absent_fields() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let id = fixture.skill("synthetic-edit", None).await?;
    let registry = fixture.registry(|_| {})?;
    let request: SkillUpdate = serde_json::from_str(r#"{"description":"Revised"}"#)?;
    let updated = registry.update(id, request).await?;
    assert_eq!(updated.metadata, Some(json!({"category": "synthetic"})));
    assert_eq!(updated.description, "Revised");
    let stored = fixture
        .client
        .query_one(
            "SELECT description, metadata FROM skills WHERE id = $1",
            &[&id],
        )
        .await?;
    assert_eq!(stored.get::<_, String>(0), "Revised");
    assert_eq!(stored.get::<_, Value>(1), json!({"category": "synthetic"}));
    Ok(())
}

#[tokio::test]
async fn update_rolls_back_when_legacy_metadata_cannot_be_decoded() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let id = fixture.skill("synthetic-legacy-metadata", None).await?;
    fixture
        .client
        .execute(
            "UPDATE skills SET metadata = '{\"legacy_number\":1e400}'::jsonb WHERE id = $1",
            &[&id],
        )
        .await?;
    let registry = fixture.registry(|_| {})?;
    let request: SkillUpdate = serde_json::from_str(r#"{"description":"Revised"}"#)?;
    assert!(registry.update(id, request).await.is_err());
    let stored = fixture
        .client
        .query_one("SELECT description FROM skills WHERE id = $1", &[&id])
        .await?;
    assert_eq!(stored.get::<_, String>(0), "Original");
    Ok(())
}
