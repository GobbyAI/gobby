use std::sync::mpsc::{self, TryRecvError};
use std::time::Duration;

use anyhow::Result;
use gobby_core::domain_error::DomainErrorClass;
use gobby_core::mcp::ToolContext;
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::SchemaRunner;
use gobby_skills::delivery::{Completion, DeliveryTool};
use gobby_skills::model::{RegistryEvent, SkillMetadata, SkillUpdate};
use gobby_skills::registry::{
    Registry, installed_bundled_body, installed_bundled_file, installed_trigger_metadata,
    visible_skill_metadata,
};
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
            SchemaRunner::new(&mut connection, "public")?
                .with_catalog_lock_wait(
                    SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                    SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                )
                .apply()?;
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
        Ok(Registry::new(self.pool()?, publish))
    }

    fn pool(&self) -> Result<Pool> {
        Ok(Pool::build(
            self.run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-skills-tests".to_owned(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?)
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
        let RegistryEvent::Deleted { skill_id } = event else {
            panic!("unexpected registry event: {event:?}");
        };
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
async fn installed_trigger_metadata_respects_scope_enablement_and_order() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let project = fixture.project("hint-project").await?;
    let other = fixture.project("hint-other-project").await?;
    let global_override = fixture.skill("hint-a", None).await?;
    let local_override = fixture.skill("hint-a", Some(project)).await?;
    let local_disabled = fixture.skill("hint-b", Some(project)).await?;
    let global_fallback = fixture.skill("hint-b", None).await?;
    let deleted = fixture.skill("hint-c", None).await?;
    let foreign = fixture.skill("hint-d", Some(other)).await?;
    for (id, keyword) in [
        (global_override, "global"),
        (local_override, "local"),
        (local_disabled, "disabled"),
        (global_fallback, "fallback"),
        (deleted, "deleted"),
        (foreign, "foreign"),
    ] {
        let metadata = json!({"gobby": {"triggers": [keyword]}}).to_string();
        fixture
            .client
            .execute(
                "UPDATE skills SET metadata = $2::text::jsonb WHERE id = $1",
                &[&id, &metadata],
            )
            .await?;
    }
    fixture
        .client
        .execute(
            "UPDATE skills SET enabled = FALSE WHERE id = $1",
            &[&local_disabled],
        )
        .await?;
    fixture.retire(deleted).await?;

    let pool = fixture.pool()?;
    let expected = |winner| {
        vec![
            (
                "hint-a".to_owned(),
                Some(json!({"gobby": {"triggers": [winner]}})),
            ),
            (
                "hint-b".to_owned(),
                Some(json!({"gobby": {"triggers": ["fallback"]}})),
            ),
        ]
    };
    assert_eq!(
        installed_trigger_metadata(&pool, Some(project)).await?,
        expected("local")
    );
    assert_eq!(
        installed_trigger_metadata(&pool, None).await?,
        expected("global")
    );
    Ok(())
}

#[tokio::test]
async fn visible_skill_metadata_respects_scope_and_enablement() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let project = fixture.project("visible-project").await?;
    let other = fixture.project("visible-other-project").await?;
    for (name, scope, description, enabled) in [
        ("visible-a", None, "global a", true),
        ("visible-a", Some(project), "local a", true),
        ("visible-b", None, "global b", true),
        ("visible-b", Some(project), "disabled local b", false),
        ("visible-c", None, "disabled global c", false),
        ("visible-d", Some(other), "foreign d", true),
        ("visible-e", None, "deleted e", true),
    ] {
        let id = fixture.skill(name, scope).await?;
        fixture
            .client
            .execute(
                "UPDATE skills SET description = $2, enabled = $3 WHERE id = $1",
                &[&id, &description, &enabled],
            )
            .await?;
        if name == "visible-e" {
            fixture.retire(id).await?;
        }
    }

    let pool = fixture.pool()?;
    for (scope, enabled_only, expected) in [
        (Some(project), true, vec!["local a", "global b"]),
        (
            Some(project),
            false,
            vec!["local a", "disabled local b", "disabled global c"],
        ),
        (None, true, vec!["global a", "global b"]),
        (
            None,
            false,
            vec!["global a", "global b", "disabled global c"],
        ),
    ] {
        let descriptions: Vec<String> = visible_skill_metadata(&pool, scope, enabled_only)
            .await?
            .into_iter()
            .map(|skill| skill.description)
            .collect();
        assert_eq!(descriptions, expected, "{scope:?} {enabled_only}");
    }
    Ok(())
}

#[tokio::test]
async fn visible_skill_metadata_returns_columns() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let nested = fixture.skill("columns-a", None).await?;
    fixture.skill("columns-b", None).await?;
    let bare = fixture.skill("columns-c", None).await?;
    fixture
        .client
        .execute(
            "UPDATE skills SET source_type = 'fixture',
                    metadata = '{\"gobby\": {\"internal\": true}}' WHERE id = $1",
            &[&nested],
        )
        .await?;
    fixture
        .client
        .execute("UPDATE skills SET metadata = NULL WHERE id = $1", &[&bare])
        .await?;

    let skill = |name: &str, internal, source_type: Option<&str>, metadata| SkillMetadata {
        name: name.to_owned(),
        description: "Original".to_owned(),
        internal,
        source_type: source_type.map(str::to_owned),
        metadata,
    };
    assert_eq!(
        visible_skill_metadata(&fixture.pool()?, None, true).await?,
        [
            skill(
                "columns-a",
                true,
                Some("fixture"),
                Some(json!({"gobby": {"internal": true}})),
            ),
            skill(
                "columns-b",
                false,
                None,
                Some(json!({"category": "synthetic"})),
            ),
            skill("columns-c", false, None, None),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn installed_bundled_body_reads_only_the_live_global_synced_row() -> Result<()> {
    database_url_for_tests()?;
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let pool = fixture.pool()?;
    let project = fixture.project("bundled-body-project").await?;
    let path = |name: &str| format!("synthetic/{name}/SKILL.md");
    for (name, project, source_type, deleted, expected) in [
        ("body-live", None, "filesystem", false, true),
        ("body-project", Some(project), "filesystem", false, false),
        ("body-deleted", None, "filesystem", true, false),
        ("body-other-source", None, "github", false, false),
    ] {
        let id = fixture.skill(name, project).await?;
        fixture
            .client
            .execute(
                "UPDATE skills SET content = $2, source_path = $3, source_type = $4,
                        deleted_at = CASE WHEN $5 THEN now() END
                  WHERE id = $1",
                &[
                    &id,
                    &format!("Body of {name}"),
                    &path(name),
                    &source_type,
                    &deleted,
                ],
            )
            .await?;
        assert_eq!(
            installed_bundled_body(&pool, &path(name)).await?,
            expected.then(|| format!("Body of {name}")),
            "{name}"
        );
    }
    let nested = format!("gobby/{}", path("body-live"));
    assert_eq!(installed_bundled_body(&pool, &nested).await?, None);
    Ok(())
}

impl Fixture {
    /// Installs global skill `name` as bundled sync records it from `source_path`.
    async fn synced(&self, name: &str, source_path: &str) -> Result<Uuid> {
        let id = self.skill(name, None).await?;
        self.client
            .execute(
                "UPDATE skills SET source_type = 'filesystem', source_path = $2 WHERE id = $1",
                &[&id, &source_path],
            )
            .await?;
        Ok(id)
    }

    /// Adds `path` with `content` to skill `skill`, and answers the file row's id.
    async fn bundled_file(&self, skill: Uuid, path: &str, content: &str) -> Result<Uuid> {
        let id = Uuid::new_v4();
        self.client
            .execute(
                "INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash,
                                          size_bytes)
                 VALUES ($1, $2, $3, 'resource', $4,
                         encode(sha256(convert_to($4, 'UTF8')), 'hex'), octet_length($4))",
                &[&id, &skill, &path, &content],
            )
            .await?;
        Ok(id)
    }
}

// G1: the file of the live global synced row.
#[tokio::test]
async fn installed_bundled_file_reads_the_live_global_synced_rows_file() -> Result<()> {
    database_url_for_tests()?;
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let pool = fixture.pool()?;
    let id = fixture
        .synced("file-live", "synthetic/file-live/SKILL.md")
        .await?;
    fixture
        .bundled_file(id, "index.json", "{\"rows\": 1}")
        .await?;
    assert_eq!(
        installed_bundled_file(&pool, "synthetic/file-live/SKILL.md", "index.json").await?,
        Some("{\"rows\": 1}".to_owned())
    );
    Ok(())
}

// G2: no file for a deleted file row, a deleted skill, a project-scoped skill, another source
// type or another file name.
#[tokio::test]
async fn installed_bundled_file_reads_nothing_outside_the_live_global_synced_row() -> Result<()> {
    database_url_for_tests()?;
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let pool = fixture.pool()?;
    let project = fixture.project("bundled-file-project").await?;
    let path = |name: &str| format!("synthetic/{name}/SKILL.md");

    let id = fixture
        .synced("file-row-deleted", &path("file-row-deleted"))
        .await?;
    let file = fixture.bundled_file(id, "index.json", "{}").await?;
    fixture
        .client
        .execute(
            "UPDATE skill_files SET deleted_at = now() WHERE id = $1",
            &[&file],
        )
        .await?;

    let id = fixture
        .synced("file-skill-deleted", &path("file-skill-deleted"))
        .await?;
    fixture.bundled_file(id, "index.json", "{}").await?;
    fixture
        .client
        .execute("UPDATE skills SET deleted_at = now() WHERE id = $1", &[&id])
        .await?;

    let id = fixture
        .synced("file-project", &path("file-project"))
        .await?;
    fixture.bundled_file(id, "index.json", "{}").await?;
    fixture
        .client
        .execute(
            "UPDATE skills SET project_id = $2, source = 'project' WHERE id = $1",
            &[&id, &project],
        )
        .await?;

    let id = fixture
        .synced("file-other-source", &path("file-other-source"))
        .await?;
    fixture.bundled_file(id, "index.json", "{}").await?;
    fixture
        .client
        .execute(
            "UPDATE skills SET source_type = 'github' WHERE id = $1",
            &[&id],
        )
        .await?;

    let id = fixture
        .synced("file-other-name", &path("file-other-name"))
        .await?;
    fixture.bundled_file(id, "other.json", "{}").await?;

    for name in [
        "file-row-deleted",
        "file-skill-deleted",
        "file-project",
        "file-other-source",
        "file-other-name",
    ] {
        assert_eq!(
            installed_bundled_file(&pool, &path(name), "index.json").await?,
            None,
            "{name}"
        );
    }
    Ok(())
}

// G8a and G8b: two live global synced rows at one source path are ambiguous, whether both or
// only one of them has the file.
#[tokio::test]
async fn installed_bundled_file_refuses_two_live_rows_at_one_source_path() -> Result<()> {
    database_url_for_tests()?;
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let pool = fixture.pool()?;
    let mut reads = Vec::new();
    for (name, both) in [("file-twice-both", true), ("file-twice-one", false)] {
        let path = &format!("synthetic/{name}/SKILL.md");
        let first = fixture.synced(&format!("{name}-first"), path).await?;
        let second = fixture.synced(&format!("{name}-second"), path).await?;
        fixture
            .bundled_file(first, "index.json", "{\"rows\": 1}")
            .await?;
        if both {
            fixture
                .bundled_file(second, "index.json", "{\"rows\": 2}")
                .await?;
        }
        let read = installed_bundled_file(&pool, path, "index.json").await;
        reads.push((name, read.is_err(), format!("{read:?}")));
    }
    assert!(
        reads.iter().all(|(_, refused, _)| *refused),
        "every seed must be refused: {reads:?}"
    );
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

// Red 8b: `delivery_lookup` answers as Python `get_by_name`
// (`src/gobby/storage/skills/_metadata.py:293-362`). Source paths are data
// naming a synthetic skill directory, never a file on disk.

const BUNDLED_SOURCE: &str = "/synthetic/gobby/install/shared/skills/synthetic-skill/SKILL.md";

impl Fixture {
    async fn project(&self, name: &str) -> Result<Uuid> {
        let id = Uuid::new_v4();
        self.client
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, $2)",
                &[&id, &name],
            )
            .await?;
        Ok(id)
    }

    async fn sourced(&self, id: Uuid, source_path: &str) -> Result<()> {
        self.client
            .execute(
                "UPDATE skills SET source_path = $2 WHERE id = $1",
                &[&id, &source_path],
            )
            .await?;
        Ok(())
    }

    async fn retire(&self, id: Uuid) -> Result<()> {
        self.client
            .execute("UPDATE skills SET deleted_at = now() WHERE id = $1", &[&id])
            .await?;
        Ok(())
    }
}

type Lookup = (Option<Uuid>, String, Option<Uuid>);

async fn lookups(registry: &Registry, cases: &[(Option<Uuid>, &str)]) -> Result<Vec<Lookup>> {
    let mut found = Vec::new();
    for (scope, name) in cases {
        let row = registry.delivery_lookup(*scope, name).await?;
        found.push((*scope, (*name).to_owned(), row.map(|row| row.id)));
    }
    Ok(found)
}

#[tokio::test]
async fn delivery_lookup_matches_get_by_name() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let project = fixture.project("skills-lookup").await?;
    let mut expected: Vec<Lookup> = Vec::new();

    // Python: _metadata.py:336-356 with _bundled.py:25-38 (a project row from
    // the bundled template tree is a stale shadow; the global row answers)
    let global = fixture.skill("shadowed", None).await?;
    let own = fixture.skill("shadowed", Some(project)).await?;
    fixture.sourced(own, BUNDLED_SOURCE).await?;
    expected.push((Some(project), "shadowed".to_owned(), Some(global)));
    // `PurePath(...).parts` drops `.` and empty components.
    let global = fixture.skill("relative-shadow", None).await?;
    let own = fixture.skill("relative-shadow", Some(project)).await?;
    fixture
        .sourced(own, "./gobby//install/shared/skills/synthetic-skill")
        .await?;
    expected.push((Some(project), "relative-shadow".to_owned(), Some(global)));
    // Whole components only, and `\` is not a POSIX separator.
    fixture.skill("near-miss", None).await?;
    let own = fixture.skill("near-miss", Some(project)).await?;
    fixture
        .sourced(
            own,
            "/synthetic/gobby/install/shared/skillsx/synthetic-skill/SKILL.md",
        )
        .await?;
    expected.push((Some(project), "near-miss".to_owned(), Some(own)));
    fixture.skill("backslash", None).await?;
    let own = fixture.skill("backslash", Some(project)).await?;
    fixture
        .sourced(
            own,
            "C:\\synthetic\\gobby\\install\\shared\\skills\\synthetic-skill",
        )
        .await?;
    expected.push((Some(project), "backslash".to_owned(), Some(own)));

    // Python: _metadata.py:330-335, :352-356 (a project miss reads the global row)
    let global = fixture.skill("global-only", None).await?;
    expected.push((Some(project), "global-only".to_owned(), Some(global)));
    // Python: _metadata.py:321-322 (deleted rows are not live)
    let global = fixture.skill("retired-own", None).await?;
    let own = fixture.skill("retired-own", Some(project)).await?;
    fixture.retire(own).await?;
    expected.push((Some(project), "retired-own".to_owned(), Some(global)));
    // Python: _metadata.py:330-335 (a live, unshadowed project row first)
    fixture.skill("own-first", None).await?;
    let own = fixture.skill("own-first", Some(project)).await?;
    expected.push((Some(project), "own-first".to_owned(), Some(own)));

    let registry = fixture.registry(|_| {})?;
    let cases: Vec<(Option<Uuid>, &str)> = expected
        .iter()
        .map(|(scope, name, _)| (*scope, name.as_str()))
        .collect();
    assert_eq!(lookups(&registry, &cases).await?, expected);
    Ok(())
}

#[tokio::test]
async fn delivery_lookup_misses_answer_none_born_passing() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let project = fixture.project("skills-lookup-misses").await?;
    // Python: _metadata.py:336-356 (a shadowed project row with no global row)
    let own = fixture.skill("shadow-alone", Some(project)).await?;
    fixture.sourced(own, BUNDLED_SOURCE).await?;
    // Python: _metadata.py:321-322 (deleted rows in either scope)
    let global = fixture.skill("retired-global", None).await?;
    fixture.retire(global).await?;
    let own = fixture.skill("retired-alone", Some(project)).await?;
    fixture.retire(own).await?;
    // Python: _metadata.py:357-361 (no project: the global row only)
    fixture.skill("project-only", Some(project)).await?;

    let registry = fixture.registry(|_| {})?;
    let cases = [
        (Some(project), "shadow-alone"),
        (Some(project), "retired-global"),
        (None, "retired-global"),
        (Some(project), "retired-alone"),
        (None, "project-only"),
        (Some(project), "nowhere"),
        (None, "nowhere"),
    ];
    let expected: Vec<Lookup> = cases
        .iter()
        .map(|(scope, name)| (*scope, (*name).to_owned(), None))
        .collect();
    assert_eq!(lookups(&registry, &cases).await?, expected);
    Ok(())
}

#[tokio::test]
async fn embedded_delivery_uses_owner_provenance_for_reference() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let project = fixture.project("snapshot-project").await?;
    let name = "snapshot-guide";
    let global = fixture.skill(name, None).await?;
    let external = fixture.skill(name, Some(project)).await?;
    fixture.file(global).await?;
    fixture.file(external).await?;
    fixture
        .client
        .execute(
            "UPDATE skills SET source_type = 'zip' WHERE id = $1",
            &[&external],
        )
        .await?;
    let registry = fixture.registry(|_| {})?;
    let context = ToolContext {
        project_id: Some(project.to_string()),
        ..ToolContext::default()
    };
    let request = json!({"name": name, "path": "guide.md", "brief": false});
    let snapshot = registry
        .delivery_snapshot(&context, name)
        .await?
        .expect("the caller's project skill has a delivery snapshot");
    let deliver = |snapshot: &gobby_skills::delivery::DeliverySnapshot| {
        snapshot.deliver(DeliveryTool::Reference, &request, |_| Ok(()), |_| {})
    };
    assert_eq!(
        deliver(&snapshot)["result"]["file"]["skill_id"],
        external.to_string()
    );

    // The scanner receives the whole stored companion, even for the first page.
    let large_reference = "a".repeat(10 * 1024 * 1024 + 1);
    registry
        .write_file(Some(project), external, "guide.md", &large_reference)
        .await?;
    let updated = registry
        .delivery_snapshot(&context, name)
        .await?
        .expect("the updated skill has a delivery snapshot");
    assert_eq!(deliver(&updated)["error_code"], "security_scan_failed");
    assert_eq!(deliver(&snapshot)["result"]["file"]["content"], "a");

    let global_snapshot = registry
        .delivery_snapshot(&ToolContext::default(), name)
        .await?
        .expect("the unscoped lookup selects the global skill");
    assert_eq!(
        deliver(&global_snapshot)["result"]["file"]["skill_id"],
        global.to_string()
    );
    Ok(())
}

#[tokio::test]
async fn page_completion_rolls_back_usage_ledgers_and_level() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let project = fixture.project("completion-project").await?;
    let user = Uuid::new_v4();
    let machine = Uuid::new_v4();
    let session = Uuid::new_v4();
    fixture
        .client
        .execute(
            "INSERT INTO users (id, email, name, password_hash)
         VALUES ($1, 'completion@example.test', 'Completion fixture', 'fixture')",
            &[&user],
        )
        .await?;
    fixture
        .client
        .execute(
            "INSERT INTO machines (id, owner_user_id) VALUES ($1, $2)",
            &[&machine, &user],
        )
        .await?;
    fixture
        .client
        .execute(
            "INSERT INTO sessions (id, external_id, machine_id, source, project_id)
         VALUES ($1, 'completion-session', $2, 'codex', $3)",
            &[&session, &machine, &project],
        )
        .await?;
    let initial = json!({"loaded_skills": ["previous"], "other": "preserved"});
    fixture
        .client
        .execute(
            "INSERT INTO session_variables (session_id, variables) VALUES ($1, $2)",
            &[&session, &initial],
        )
        .await?;
    fixture
        .client
        .batch_execute(
            "ALTER TABLE session_variables ADD CONSTRAINT reject_fixture_level
         CHECK (NOT (variables ? 'stage_zeta_level'))",
        )
        .await?;

    let completed = [
        Completion {
            identity: "stage-zeta",
            level: Some("full"),
        },
        Completion {
            identity: "stage-zeta:references/guide.md",
            level: None,
        },
        Completion {
            identity: "stage-alpha",
            level: None,
        },
        Completion {
            identity: "stage-alpha:references/start.md",
            level: None,
        },
    ];
    let registry = fixture.registry(|_| {})?;
    let refused = registry
        .record_delivery_completion(session, &completed)
        .await;
    assert!(
        refused.is_err(),
        "the level constraint must reject the completion"
    );
    assert_eq!(
        completion_state(&fixture.client, session).await?,
        (vec![], initial)
    );

    fixture
        .client
        .batch_execute("ALTER TABLE session_variables DROP CONSTRAINT reject_fixture_level")
        .await?;
    registry
        .record_delivery_completion(session, &completed)
        .await?;
    registry
        .record_delivery_completion(session, &completed)
        .await?;
    assert_eq!(
        completion_state(&fixture.client, session).await?,
        (
            vec!["stage-zeta".to_owned(), "stage-alpha".to_owned()],
            json!({
                "loaded_skills": ["previous", "stage-zeta", "stage-alpha"],
                "loaded_skill_references": ["stage-zeta:references/guide.md", "stage-alpha:references/start.md"],
                "stage_zeta_level": "full",
                "other": "preserved",
            }),
        ),
    );
    Ok(())
}

async fn completion_state(client: &Client, session: Uuid) -> Result<(Vec<String>, Value)> {
    let used = client
        .query(
            "SELECT skill_name FROM session_skills WHERE session_id = $1 ORDER BY id",
            &[&session],
        )
        .await?
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    let variables = client
        .query_one(
            "SELECT variables FROM session_variables WHERE session_id = $1",
            &[&session],
        )
        .await?
        .get(0);
    Ok((used, variables))
}
