use std::fmt::Write;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::SchemaRunner;
use gobby_skills::files::FileQuery;
use gobby_skills::model::SkillUpdate;
use gobby_skills::registry::Registry;
use gobby_skills::search::{Embedder, EmbeddingIntent, SearchMode, SearchQuery};
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{DbUrlError, check_test_hub, database_url_for_tests};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio_postgres::{Client, NoTls};
use uuid::Uuid;

struct Fixture {
    client: Client,
    registry: Registry,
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
        let (client, io) = tokio_postgres::connect(run.url(), NoTls).await?;
        tokio::spawn(async move { io.await.expect("isolated skill projection connection") });
        let pool = Pool::build(
            run.url(),
            PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-skills-content-tests".to_owned(),
                acquire_timeout: Duration::from_secs(5),
            },
        )?;
        Ok(Some(Self {
            client,
            registry: Registry::new(pool, |_| {}),
            _run: run,
        }))
    }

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

    async fn skill(&self, project: Option<Uuid>, name: &str, description: &str) -> Result<Uuid> {
        let id = Uuid::new_v4();
        let source = if project.is_some() {
            "project"
        } else {
            "installed"
        };
        self.client
            .execute(
                "INSERT INTO skills (id, project_id, name, description, content, source)
                 VALUES ($1, $2, $3, $4, 'revision-one', $5)",
                &[&id, &project, &name, &description, &source],
            )
            .await?;
        Ok(id)
    }

    async fn file(&self, skill: Uuid, path: &str, kind: &str, content: &str) -> Result<Uuid> {
        let id = Uuid::new_v4();
        let size = i32::try_from(content.len())?;
        let hash = content_hash(content)?;
        self.client
            .execute(
                "INSERT INTO skill_files (id, skill_id, path, file_type, content, content_hash, size_bytes)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
                &[&id, &skill, &path, &kind, &content, &hash, &size],
            )
            .await?;
        Ok(id)
    }
}

fn content_hash(content: &str) -> Result<String> {
    let digest = Sha256::digest(content.as_bytes());
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        write!(&mut hex, "{byte:02x}")?;
    }
    Ok(hex)
}

fn long_path(index: u32, bytes: usize) -> String {
    let prefix = format!("references/a_%/{index:03}-");
    let remaining = bytes - prefix.len();
    format!(
        "{prefix}{}{}",
        "é\"".repeat(remaining / 3),
        "x".repeat(remaining % 3)
    )
}

#[tokio::test]
async fn file_projection_uses_one_revision_and_exact_budgets() -> Result<()> {
    let Some(mut fix) = Fixture::open().await? else {
        return Ok(());
    };
    let caller = fix.project("synthetic-project").await?;
    let skill = fix
        .skill(Some(caller), "synthetic-inventory", "inventory")
        .await?;
    let prefix = "references/a_%/";
    let mut expected_paths = Vec::new();
    for index in 0..18 {
        let path = long_path(index, 1024);
        assert_eq!(path.len(), 1024);
        fix.file(skill, &path, "reference", "x").await?;
        expected_paths.push(path);
    }
    let legacy = long_path(30, 1025);
    fix.file(skill, &legacy, "reference", "discard").await?;
    fix.file(skill, "references/aXY/other.md", "reference", "other")
        .await?;
    fix.file(skill, "LICENSE", "license", "license").await?;
    let retired = fix
        .file(skill, "references/retired.md", "reference", "retired")
        .await?;
    fix.client
        .execute(
            "UPDATE skill_files SET deleted_at = now() WHERE id = $1",
            &[&retired],
        )
        .await?;
    for index in 0..25 {
        fix.file(
            skill,
            &format!("scripts/group-{index:02}/entry.txt"),
            "script",
            "task",
        )
        .await?;
    }

    let page = fix
        .registry
        .file_page(
            Some(caller),
            skill,
            FileQuery {
                path_prefix: Some(prefix),
                ..FileQuery::default()
            },
        )
        .await?;
    assert!(
        page.is_some(),
        "existing skill must return its scoped file page"
    );
    let page = page.context("scoped file page")?;
    let entries = page["files"].as_array().context("file entries")?;
    let paths = entries
        .iter()
        .map(|row| row["path"].as_str().context("path"))
        .collect::<Result<Vec<_>>>()?;
    assert!(!paths.is_empty() && paths.len() < expected_paths.len());
    assert_eq!(paths, expected_paths[..paths.len()]);
    assert_eq!(page["total_files"], 18);
    assert_eq!(page["remaining_file_count"], 18 - entries.len());
    assert_eq!(page["omitted_oversized_path_count"], 1);
    assert_eq!(
        page["warning"],
        "1 legacy file path(s) exceeded 1024 UTF-8 bytes and were omitted"
    );
    assert_eq!(
        page["next_after_path"],
        entries.last().context("last entry")?["path"]
    );
    assert!(serde_json::to_vec(&page)?.len() <= 15_000);
    let mut over = page.clone();
    over["files"]
        .as_array_mut()
        .context("file entries")?
        .push(json!({
            "path": expected_paths[entries.len()], "file_type": "reference", "size_bytes": 1
        }));
    over["next_after_path"] = json!(expected_paths[entries.len()]);
    over["remaining_file_count"] = json!(17 - entries.len());
    assert!(serde_json::to_vec(&over)?.len() > 15_000);
    let next = fix
        .registry
        .file_page(
            Some(caller),
            skill,
            FileQuery {
                path_prefix: Some(prefix),
                after_path: page["next_after_path"].as_str(),
                file_type: Some("reference"),
            },
        )
        .await?
        .context("continuation")?;
    assert_eq!(next["total_files"], 18 - entries.len());
    assert_eq!(next["omitted_oversized_path_count"], 1);
    assert_eq!(next["files"][0]["path"], expected_paths[entries.len()]);

    let before = fix
        .registry
        .file_snapshot(Some(caller), skill)
        .await?
        .context("manifest snapshot")?;
    assert_eq!(before.content, "revision-one");
    assert_eq!(before.manifest["total_files"], 19);
    assert_eq!(before.manifest["omitted_oversized_path_count"], 1);
    assert_eq!(before.manifest["scripts"]["total_files"], 25);
    assert_eq!(before.manifest["scripts"]["total_bytes"], 100);
    assert_eq!(before.manifest["scripts"]["remaining_directory_count"], 5);
    assert_eq!(before.manifest["scripts"]["remaining_file_count"], 5);
    assert!(serde_json::to_vec(&before.manifest)?.len() <= 6_000);
    let manifest_entries = before.manifest["entries"]
        .as_array()
        .context("manifest entries")?;
    assert_eq!(
        before.manifest["remaining_file_count"],
        19 - manifest_entries.len()
    );
    assert!(
        manifest_entries
            .iter()
            .all(|row| row["file_type"] == "reference")
    );
    assert!(serde_json::to_vec(&json!({"entries": before.references["entries"]}))?.len() <= 4_000);
    let refs = before.references["entries"]
        .as_array()
        .context("reference entries")?;
    assert_eq!(before.references["remaining_count"], 19 - refs.len());

    let tx = fix.client.transaction().await?;
    tx.execute(
        "UPDATE skills SET content = 'revision-two' WHERE id = $1",
        &[&skill],
    )
    .await?;
    tx.execute(
        "UPDATE skill_files SET size_bytes = 2 WHERE skill_id = $1 AND file_type = 'reference'",
        &[&skill],
    )
    .await?;
    let uncommitted = fix
        .registry
        .file_snapshot(Some(caller), skill)
        .await?
        .context("concurrent snapshot")?;
    assert_eq!(uncommitted, before);
    tx.commit().await?;
    let after = fix
        .registry
        .file_snapshot(Some(caller), skill)
        .await?
        .context("new snapshot")?;
    assert_eq!(after.content, "revision-two");
    assert_eq!(after.manifest["entries"][0]["size_bytes"], 2);
    assert_eq!(after.references["entries"][0]["size_bytes"], 2);
    Ok(())
}

#[tokio::test]
async fn file_write_and_snapshot_select_companion_by_skill_id() -> Result<()> {
    let Some(fix) = Fixture::open().await? else {
        return Ok(());
    };
    let caller = fix.project("synthetic-owner").await?;
    let other = fix.project("synthetic-other").await?;
    let own = fix.skill(Some(caller), "synthetic-own", "own").await?;
    let foreign = fix.skill(Some(other), "synthetic-foreign", "other").await?;
    let path = "references/guide.md";
    let own_file = fix.file(own, path, "reference", "original").await?;
    let foreign_file = fix.file(foreign, path, "reference", "other text").await?;
    let revised = "Revised é";
    let updated = fix
        .registry
        .write_file(Some(caller), own, path, revised)
        .await?;
    assert!(
        updated.is_some(),
        "valid own companion write must return the saved file"
    );
    let updated = updated.context("saved file")?;
    assert_eq!(updated["content"], revised);
    assert_eq!(updated["size_bytes"], revised.len());
    assert_eq!(updated["content_hash"], content_hash(revised)?);
    let own_row = fix
        .client
        .query_one(
            "SELECT content, size_bytes FROM skill_files WHERE id = $1",
            &[&own_file],
        )
        .await?;
    assert_eq!(own_row.get::<_, String>(0), revised);
    assert_eq!(own_row.get::<_, i32>(1), i32::try_from(revised.len())?);
    // Python selects a companion by skill id alone; a cross-project restriction is a
    // Gobby rule over the tool call, never a native clause.
    let crossed = "Crossed by id";
    let foreign_write = fix
        .registry
        .write_file(Some(caller), foreign, path, crossed)
        .await?;
    assert!(
        foreign_write.is_some(),
        "another project's companion must be written by skill id"
    );
    assert!(
        fix.registry
            .write_file(Some(caller), own, "", revised)
            .await
            .is_err()
    );
    assert!(
        fix.registry
            .file_snapshot(Some(caller), foreign)
            .await?
            .is_some(),
        "another project's skill must be snapshotted by skill id"
    );
    let other_row = fix
        .client
        .query_one(
            "SELECT content FROM skill_files WHERE id = $1",
            &[&foreign_file],
        )
        .await?;
    assert_eq!(other_row.get::<_, String>(0), crossed);
    Ok(())
}

#[tokio::test]
async fn local_keyword_refresh_ranks_after_commit() -> Result<()> {
    let Some(fix) = Fixture::open().await? else {
        return Ok(());
    };
    let caller = fix.project("search-owner").await?;
    let other = fix.project("search-other").await?;
    let first = fix
        .skill(Some(caller), "anchor-tool", "anchor description")
        .await?;
    let alpha = fix.skill(None, "alpha-tool", "anchor description").await?;
    let beta = fix.skill(None, "beta-tool", "anchor description").await?;
    fix.skill(Some(other), "anchor-foreign", "anchor description")
        .await?;
    let disabled = fix
        .skill(None, "anchor-disabled", "anchor description")
        .await?;
    fix.client
        .execute(
            "UPDATE skills SET enabled = false WHERE id = $1",
            &[&disabled],
        )
        .await?;
    let retired = fix
        .skill(None, "anchor-retired", "anchor description")
        .await?;
    fix.client
        .execute(
            "UPDATE skills SET deleted_at = now() WHERE id = $1",
            &[&retired],
        )
        .await?;
    let internal = fix
        .skill(None, "anchor-internal", "anchor description")
        .await?;
    fix.client
        .execute(
            "UPDATE skills SET metadata = '{\"internal\":true}'::jsonb WHERE id = $1",
            &[&internal],
        )
        .await?;
    let query = |query, top_k| SearchQuery {
        query,
        top_k,
        mode: SearchMode::Keyword,
        include_internal: false,
        category: None,
        tags_any: None,
        tags_all: None,
        allowed_names: None,
    };
    let hits = fix
        .registry
        .search(Some(caller), query("anchor", 3))
        .await?;
    assert_eq!(
        hits.iter().map(|hit| hit.skill_id).collect::<Vec<_>>(),
        [first, alpha, beta]
    );
    assert!((hits[0].score - 1.0).abs() < 1e-9);
    assert!((hits[1].score - 0.85).abs() < 1e-9);
    assert_eq!(
        fix.registry
            .search(Some(caller), query("anchor", 1))
            .await?
            .len(),
        1
    );
    let request: SkillUpdate = serde_json::from_value(json!({"description": "fresh term"}))?;
    fix.registry.update(alpha, request).await?;
    let fresh = fix.registry.search(Some(caller), query("fresh", 3)).await?;
    assert_eq!(
        fresh.iter().map(|hit| hit.skill_id).collect::<Vec<_>>(),
        [alpha]
    );
    let remaining = fix
        .registry
        .search(Some(caller), query("anchor", 3))
        .await?;
    assert_eq!(
        remaining.iter().map(|hit| hit.skill_id).collect::<Vec<_>>(),
        [first, beta]
    );
    Ok(())
}

#[tokio::test]
async fn auto_uses_bm25_when_available() -> Result<()> {
    let Some(fix) = Fixture::open().await? else {
        return Ok(());
    };
    let caller = fix.project("bm25-owner").await?;
    let other = fix.project("bm25-other").await?;
    let visible = fix
        .skill(Some(caller), "field-guide", "Observations")
        .await?;
    let foreign = fix
        .skill(Some(other), "other-guide", "Observations")
        .await?;
    let shadowed = fix.skill(None, "work-log", "Observations").await?;
    fix.skill(Some(caller), "work-log", "Observations").await?;
    fix.client
        .execute(
            "UPDATE skills SET content = 'Marmot observations' WHERE id = ANY($1)",
            &[&vec![visible, foreign, shadowed]],
        )
        .await?;
    fix.client
        .execute(
            "UPDATE skills SET metadata = '{\"category\":\"specimenlabel\"}' WHERE id = $1",
            &[&visible],
        )
        .await?;

    let query = |query, mode| SearchQuery {
        query,
        mode,
        top_k: 5,
        include_internal: false,
        category: None,
        tags_any: None,
        tags_all: None,
        allowed_names: None,
    };
    let hits = fix
        .registry
        .search(
            Some(caller),
            query("marmot", SearchMode::EmbeddingPreferred),
        )
        .await?;
    assert_eq!(
        hits.iter().map(|hit| hit.skill_id).collect::<Vec<_>>(),
        [visible]
    );
    assert!(hits[0].score.is_finite() && hits[0].score > 0.0);

    let keyword = fix
        .registry
        .search(Some(caller), query("marmot", SearchMode::Keyword))
        .await?;
    assert!(keyword.is_empty());
    let fallback = fix
        .registry
        .search(
            Some(caller),
            query("specimenlabel", SearchMode::EmbeddingPreferred),
        )
        .await?;
    assert_eq!(
        fallback.iter().map(|hit| hit.skill_id).collect::<Vec<_>>(),
        [visible]
    );
    assert!((fallback[0].score - 0.85).abs() < 1e-9);
    Ok(())
}

struct SearchVectors {
    available: bool,
}

impl Embedder for SearchVectors {
    async fn embed(
        &self,
        texts: &[&str],
        intent: EmbeddingIntent,
    ) -> Result<Vec<Vec<f32>>, DomainError> {
        if !self.available {
            return Err(DomainError::new(
                DomainErrorClass::Unavailable,
                "Fixture embeddings unavailable",
            ));
        }
        match intent {
            EmbeddingIntent::Document => {
                assert_eq!(
                    texts,
                    [
                        "bird-note Wader habitat",
                        "marsh-note Marsh watch",
                        "wing-note Flock season"
                    ]
                );
                Ok(vec![vec![1.0, 0.0], vec![0.0, 1.0], vec![3.0, 4.0]])
            }
            EmbeddingIntent::Query => {
                assert_eq!(texts, ["marsh"]);
                Ok(vec![vec![1.0, 0.0]])
            }
        }
    }
}

#[tokio::test]
async fn dormant_embedding_ranks_scoped_vectors_and_fuses_keyword_hits() -> Result<()> {
    let Some(fix) = Fixture::open().await? else {
        return Ok(());
    };
    let caller = fix.project("embedding-owner").await?;
    let other = fix.project("embedding-other").await?;
    let first = fix
        .skill(Some(caller), "bird-note", "Wader habitat")
        .await?;
    let second = fix.skill(None, "wing-note", "Flock season").await?;
    let keyword = fix.skill(None, "marsh-note", "Marsh watch").await?;
    fix.skill(None, "bird-note", "Shadowed record").await?;
    fix.skill(Some(other), "another-note", "Other project")
        .await?;

    let query = |mode| SearchQuery {
        query: "marsh",
        mode,
        top_k: 3,
        include_internal: false,
        category: None,
        tags_any: None,
        tags_all: None,
        allowed_names: None,
    };
    let available = SearchVectors { available: true };
    let auto = fix
        .registry
        .search_with_embedder(
            Some(caller),
            query(SearchMode::EmbeddingPreferred),
            &available,
        )
        .await?;
    assert_eq!(
        auto.iter().map(|hit| hit.skill_id).collect::<Vec<_>>(),
        [first, second]
    );
    assert!((auto[0].score - 1.0).abs() < 1e-9);
    assert!((auto[1].score - 0.6).abs() < 1e-9);

    let hybrid = fix
        .registry
        .search_with_embedder(
            Some(caller),
            query(SearchMode::Hybrid {
                keyword_weight: 0.25,
                embedding_weight: 0.75,
            }),
            &available,
        )
        .await?;
    assert_eq!(
        hybrid.iter().map(|hit| hit.skill_id).collect::<Vec<_>>(),
        [first, second, keyword]
    );
    for (hit, expected) in hybrid.iter().zip([0.75, 0.75 * 61.0 / 62.0, 0.25]) {
        assert!((hit.score - expected).abs() < 1e-9);
    }

    let unavailable = SearchVectors { available: false };
    let fallback = fix
        .registry
        .search_with_embedder(
            Some(caller),
            query(SearchMode::EmbeddingPreferred),
            &unavailable,
        )
        .await?;
    assert_eq!(
        fallback.iter().map(|hit| hit.skill_id).collect::<Vec<_>>(),
        [keyword]
    );
    let strict = fix
        .registry
        .search_with_embedder(Some(caller), query(SearchMode::Embedding), &unavailable)
        .await;
    assert_eq!(
        strict
            .expect_err("strict embedding requires a service")
            .class(),
        DomainErrorClass::Unavailable
    );
    Ok(())
}
