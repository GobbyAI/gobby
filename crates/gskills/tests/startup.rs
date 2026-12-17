use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::SchemaRunner;
use gobby_skills::model::BundledSyncReport;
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
            SchemaRunner::new(&mut connection, "public")?
                .with_catalog_lock_wait(
                    SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                    SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                )
                .apply()?;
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

    async fn snapshot(&self) -> Result<String> {
        let row = self
            .client
            .query_one(
                "SELECT jsonb_build_array(
                     (SELECT jsonb_agg(to_jsonb(s) ORDER BY s.id) FROM skills s),
                     (SELECT jsonb_agg(to_jsonb(f) ORDER BY f.id) FROM skill_files f))::text",
                &[],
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
            "INSERT INTO skills (id, name, description, content, source, source_type, source_path, metadata, deleted_at, enabled)
         VALUES ($1, 'synthetic-restore', 'Old', 'Old', 'installed', 'filesystem', 'gobby/install/shared/skills/synthetic-restore/SKILL.md', '{\"gobby\":{}}', now(), false),
                ($2, 'synthetic-override', 'User override', 'Keep me', 'installed', 'local', NULL, '{}', NULL, true)",
            &[&restored, &override_id],
        )
        .await?;
    let mut late_nul = vec![b'a'; 8192];
    late_nul.push(0);
    let assets: [(&str, &[u8]); 6] = [
        ("skills/synthetic-restore/SKILL.md", b"---\nname: synthetic-restore\ndescription: Restored asset\nmetadata:\n  gobby: {}\n---\n\nBundled body.\n"),
        ("skills/synthetic-new/SKILL.md", b"---\nname: synthetic-new\ndescription: New asset\nmetadata:\n  gobby: {}\n---\n\nNew bundled body.\n"),
        ("skills/synthetic-override/SKILL.md", b"---\nname: synthetic-override\ndescription: Bundle copy\nmetadata:\n  gobby: {}\n---\n\nBundle copy.\n"),
        ("skills/synthetic-restore/early.txt", b"a\0b"),
        ("skills/synthetic-restore/late.txt", &late_nul),
        ("skills/synthetic-restore/notes.txt", b"Companion text"),
    ];

    fixture
        .registry
        .reconcile_bundled_skills(assets, None)
        .await
        .context("expected embedded Skills reconciliation to succeed")?;
    let restored_row = fixture.client.query_one(
        "SELECT description, content, source_path, deleted_at IS NULL, enabled FROM skills WHERE id = $1",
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
    assert!(
        restored_row.try_get::<_, bool>(4)?,
        "a restored bundled row is enabled"
    );
    let files = fixture.client.query(
        "SELECT path, content FROM skill_files WHERE skill_id = $1 AND deleted_at IS NULL ORDER BY path",
        &[&restored],
    ).await?;
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].try_get::<_, String>(0)?, "notes.txt");
    assert_eq!(files[0].try_get::<_, String>(1)?, "Companion text");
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

type Asset<'a> = (&'a str, &'a [u8]);

const KEPT: &[u8] =
    b"---\nname: synthetic-kept\ndescription: Kept asset\nmetadata:\n  gobby: {}\n---\n\nNew body.\n";
const FREED: &[u8] =
    b"---\nname: synthetic-freed\ndescription: Bundled\nmetadata:\n  gobby: {}\n---\n\nBundled.\n";

#[tokio::test]
async fn bundled_sync_reports_counts_and_retires_only_missing_bundled_rows() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let [project, kept, gone, user, scoped, freed] = std::array::from_fn(|_| Uuid::new_v4());
    fixture
        .client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'synthetic-skills-project')",
            &[&project],
        )
        .await?;
    fixture
        .client
        .execute(
            "INSERT INTO skills (id, name, description, content, source, source_type, source_path, project_id, metadata, deleted_at, enabled)
             VALUES ($1, 'synthetic-kept', 'Old', 'Old', 'installed', 'filesystem', 'gobby/install/shared/skills/synthetic-kept/SKILL.md', NULL, '{\"gobby\":{}}', NULL, false),
                    ($2, 'synthetic-gone', 'Old', 'Old', 'installed', 'filesystem', 'gobby/install/shared/skills/synthetic-gone/SKILL.md', NULL, '{\"gobby\":{}}', NULL, true),
                    ($3, 'synthetic-user', 'Mine', 'Mine', 'installed', 'local', NULL, NULL, '{}', NULL, true),
                    ($4, 'synthetic-scoped', 'Mine', 'Mine', 'project', 'filesystem', 'gobby/install/shared/skills/synthetic-scoped/SKILL.md', $6, '{\"gobby\":{}}', NULL, true),
                    ($5, 'synthetic-freed', 'Mine', 'Mine', 'installed', 'local', NULL, NULL, '{}', now(), true)",
            &[&kept, &gone, &user, &scoped, &freed, &project],
        )
        .await?;
    let assets: [Asset; 2] = [
        ("skills/synthetic-kept/SKILL.md", KEPT),
        ("skills/synthetic-freed/SKILL.md", FREED),
    ];

    let first = fixture
        .registry
        .reconcile_bundled_skills(assets, None)
        .await?;
    assert_eq!(
        first,
        BundledSyncReport {
            synced: 1,
            updated: 1,
            orphaned: 1,
            ..BundledSyncReport::default()
        }
    );
    for (label, id, retired) in [
        ("kept", kept, false),
        ("gone", gone, true),
        ("user", user, false),
        ("scoped", scoped, false),
        ("freed", freed, true),
    ] {
        assert_eq!(fixture.retired(id).await?, retired, "{label}");
    }
    let live = fixture
        .client
        .query_one(
            "SELECT content LIKE '%New body.%', enabled FROM skills WHERE id = $1",
            &[&kept],
        )
        .await?;
    assert!(live.try_get::<_, bool>(0)?);
    assert!(
        !live.try_get::<_, bool>(1)?,
        "a live row keeps its own toggle"
    );

    let before = fixture.snapshot().await?;
    let second = fixture
        .registry
        .reconcile_bundled_skills(assets, None)
        .await?;
    assert_eq!(
        second,
        BundledSyncReport {
            skipped: 2,
            ..BundledSyncReport::default()
        }
    );
    assert_eq!(fixture.snapshot().await?, before);
    Ok(())
}

#[tokio::test]
async fn bundled_sync_owns_only_filesystem_rows_at_the_exact_path() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let [
        exact,
        shadowed,
        stray,
        legacy,
        legacy_gone,
        installed,
        installed_stray,
    ] = std::array::from_fn(|_| Uuid::new_v4());
    // Only bundled sync writes source_type 'filesystem' at the exact relative path. The
    // marker is user-editable metadata and grants nothing: a marked row at an absolute
    // path, as Python wrote bundled rows, is kept as it is.
    fixture
        .client
        .execute(
            "INSERT INTO skills (id, name, description, content, source, source_type, source_path, metadata)
             VALUES ($1, 'synthetic-kept', 'Old', 'Old', 'installed', 'filesystem',
                     'gobby/install/shared/skills/synthetic-kept/SKILL.md', '{}'),
                    ($2, 'synthetic-shadowed', 'Mine', 'Mine', 'installed', 'filesystem',
                     '/srv/elsewhere/gobby/install/shared/skills/synthetic-shadowed/SKILL.md', '{}'),
                    ($3, 'synthetic-stray', 'Mine', 'Mine', 'installed', 'filesystem',
                     '/srv/elsewhere/gobby/install/shared/skills/synthetic-stray/SKILL.md', '{}'),
                    ($4, 'synthetic-legacy', 'Mine', 'Mine', 'installed', 'filesystem',
                     '/srv/python/gobby/install/shared/skills/synthetic-legacy/SKILL.md', '{\"gobby\":{}}'),
                    ($5, 'synthetic-legacy-gone', 'Mine', 'Mine', 'installed', 'filesystem',
                     '/srv/python/gobby/install/shared/skills/synthetic-legacy-gone/SKILL.md', '{\"gobby\":{}}'),
                    ($6, 'synthetic-installed', 'Mine', 'Mine', 'installed', 'local',
                     NULL, '{\"gobby\":{}}'),
                    ($7, 'synthetic-installed-stray', 'Mine', 'Mine', 'installed', 'local',
                     'gobby/install/shared/skills/synthetic-installed-stray/SKILL.md', '{\"gobby\":{}}')",
            &[
                &exact,
                &shadowed,
                &stray,
                &legacy,
                &legacy_gone,
                &installed,
                &installed_stray,
            ],
        )
        .await?;
    let assets: [Asset; 4] = [
        ("skills/synthetic-kept/SKILL.md", KEPT),
        (
            "skills/synthetic-shadowed/SKILL.md",
            b"---\nname: synthetic-shadowed\ndescription: Bundled\n---\n\nBundled.\n",
        ),
        (
            "skills/synthetic-legacy/SKILL.md",
            b"---\nname: synthetic-legacy\ndescription: Bundled\nmetadata:\n  gobby: {}\n---\n\nBundled.\n",
        ),
        (
            "skills/synthetic-installed/SKILL.md",
            b"---\nname: synthetic-installed\ndescription: Bundled\nmetadata:\n  gobby: {}\n---\n\nBundled.\n",
        ),
    ];

    let report = fixture
        .registry
        .reconcile_bundled_skills(assets, None)
        .await?;
    assert_eq!(
        report,
        BundledSyncReport {
            updated: 1,
            skipped: 3,
            ..BundledSyncReport::default()
        }
    );
    for (label, id, content) in [
        ("exact", exact, "New body."),
        ("shadowed", shadowed, "Mine"),
        ("stray", stray, "Mine"),
        ("legacy", legacy, "Mine"),
        ("legacy gone", legacy_gone, "Mine"),
        ("installed", installed, "Mine"),
        ("installed stray", installed_stray, "Mine"),
    ] {
        let row = fixture
            .client
            .query_one(
                "SELECT position($2 IN content) > 0, deleted_at IS NULL FROM skills WHERE id = $1",
                &[&id, &content],
            )
            .await?;
        assert!(row.try_get::<_, bool>(0)?, "{label} content");
        assert!(row.try_get::<_, bool>(1)?, "{label} stays live");
    }
    Ok(())
}

#[tokio::test]
async fn bundled_sync_never_owns_a_moved_project_skill() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    let checkout = Checkout::new()?;
    let project_id = Uuid::new_v4();
    fs::create_dir_all(checkout.0.join(".gobby/skills"))?;
    fs::write(
        checkout.0.join(".gobby/project.json"),
        json!({"id": project_id}).to_string(),
    )?;
    fixture
        .client
        .execute(
            "INSERT INTO projects (id, name) VALUES ($1, 'Moved skill fixture')",
            &[&project_id],
        )
        .await?;
    for name in ["synthetic-moved", "synthetic-refreshed"] {
        let folder = checkout.0.join(".gobby/skills").join(name);
        fs::create_dir_all(&folder)?;
        fs::write(
            folder.join("SKILL.md"),
            format!(
                "---\nname: {name}\ndescription: Project skill\nmetadata:\n  gobby: {{}}\n---\n\nProject body.\n"
            ),
        )?;
    }
    fixture
        .registry
        .reconcile_project_skills(project_id, &checkout.0)
        .await
        .context("expected project Skills reconciliation to succeed")?;
    // The move route's write (registry/http.rs http_move): scope and source only.
    fixture
        .client
        .execute(
            "UPDATE skills SET project_id = NULL, source = 'installed', updated_at = now()
             WHERE project_id = $1",
            &[&project_id],
        )
        .await?;
    // A refresh replaces metadata with the file's front matter, which drops project_sync.
    fixture
        .client
        .execute(
            "UPDATE skills SET metadata = '{\"gobby\":{}}' WHERE name = 'synthetic-refreshed'",
            &[],
        )
        .await?;
    let bundled = |name: &str| {
        format!(
            "---\nname: {name}\ndescription: Bundled\nmetadata:\n  gobby: {{}}\n---\n\nBundled.\n"
        )
    };
    let (moved, refreshed, other) = (
        bundled("synthetic-moved"),
        bundled("synthetic-refreshed"),
        bundled("synthetic-other"),
    );
    let with_names: [Asset; 2] = [
        ("skills/synthetic-moved/SKILL.md", moved.as_bytes()),
        ("skills/synthetic-refreshed/SKILL.md", refreshed.as_bytes()),
    ];
    let without_names: [Asset; 1] = [("skills/synthetic-other/SKILL.md", other.as_bytes())];

    let mut reports = Vec::new();
    for (case, assets) in [
        ("with asset", &with_names[..]),
        ("without asset", &without_names[..]),
    ] {
        reports.push(
            fixture
                .registry
                .reconcile_bundled_skills(assets.iter().copied(), None)
                .await?,
        );
        for name in ["synthetic-moved", "synthetic-refreshed"] {
            let row = fixture
                .client
                .query_one(
                    "SELECT content LIKE '%Project body.%', deleted_at IS NULL FROM skills
                     WHERE name = $1 AND project_id IS NULL",
                    &[&name],
                )
                .await?;
            assert!(row.try_get::<_, bool>(0)?, "{name} {case}: content kept");
            assert!(row.try_get::<_, bool>(1)?, "{name} {case}: stays live");
        }
    }
    assert_eq!(
        reports,
        [
            BundledSyncReport {
                skipped: 2,
                ..BundledSyncReport::default()
            },
            BundledSyncReport {
                synced: 1,
                ..BundledSyncReport::default()
            },
        ]
    );
    Ok(())
}

#[tokio::test]
async fn bundled_sync_refuses_unusable_assets_without_writes() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    fixture
        .client
        .execute(
            "INSERT INTO skills (id, name, description, content, source, metadata)
             VALUES ($1, 'synthetic-present', 'Old', 'Old', 'installed', '{\"gobby\":{}}')",
            &[&Uuid::new_v4()],
        )
        .await?;
    let before = fixture.snapshot().await?;
    let unusable: [(&str, &[Asset]); 3] = [
        (
            "one malformed document",
            &[
                ("skills/synthetic-kept/SKILL.md", KEPT),
                ("skills/synthetic-torn/SKILL.md", b"---\nname: [\n---\n"),
            ],
        ),
        ("no assets", &[]),
        (
            "no entry document",
            &[("skills/synthetic-kept/notes.txt", b"Companion text")],
        ),
    ];
    for (label, assets) in unusable {
        let outcome = fixture
            .registry
            .reconcile_bundled_skills(assets.iter().copied(), None)
            .await;
        assert!(outcome.is_err(), "{label}: {outcome:?}");
        assert_eq!(fixture.snapshot().await?, before, "{label}");
    }
    Ok(())
}

#[tokio::test]
async fn bundled_sync_warns_about_texts_over_the_supplied_limit() -> Result<()> {
    let Some(fixture) = Fixture::open().await? else {
        return Ok(());
    };
    // Two-byte characters put the document over the limit in bytes only.
    let document = format!(
        "---\nname: synthetic-wide\ndescription: Wide\n---\n\n{}\n",
        "\u{e9}".repeat(40)
    );
    let limit = document.chars().count();
    let long = "x".repeat(limit + 1);
    // Line endings count after translation to a single newline, so a file written
    // with CRLF or lone CR endings measures like its LF form.
    let lines = |length: usize| "y\n".repeat(length / 2) + &"y".repeat(length % 2);
    let at_limit = lines(limit).replace('\n', "\r\n");
    let over_limit = lines(limit + 1)
        .replacen('\n', "\r", 1)
        .replace('\n', "\r\n");
    let assets: [Asset; 6] = [
        ("skills/synthetic-wide/SKILL.md", document.as_bytes()),
        ("skills/synthetic-wide/notes.txt", long.as_bytes()),
        (
            "skills/synthetic-wide/references/crlf-at.md",
            at_limit.as_bytes(),
        ),
        (
            "skills/synthetic-wide/references/crlf-over.md",
            over_limit.as_bytes(),
        ),
        (
            "skills/synthetic-wide/references/deep/long.md",
            long.as_bytes(),
        ),
        ("skills/synthetic-wide/references/short.md", b"Short"),
    ];

    let silent = fixture
        .registry
        .reconcile_bundled_skills(assets, None)
        .await?;
    assert!(silent.warnings.is_empty(), "{:?}", silent.warnings);
    let report = fixture
        .registry
        .reconcile_bundled_skills(assets, Some(limit))
        .await?;
    let expected = [
        format!(
            "gobby/install/shared/skills/synthetic-wide/SKILL.md: {limit} characters, {} UTF-8 bytes; configured limit {limit}. Decompose",
            document.len()
        ),
        format!(
            "gobby/install/shared/skills/synthetic-wide/references/crlf-over.md: {0} characters, {0} UTF-8 bytes; configured limit {limit}. Decompose",
            limit + 1
        ),
        format!(
            "gobby/install/shared/skills/synthetic-wide/references/deep/long.md: {0} characters, {0} UTF-8 bytes; configured limit {limit}. Decompose",
            limit + 1
        ),
    ];
    assert_eq!(
        report.warnings.len(),
        expected.len(),
        "{:?}",
        report.warnings
    );
    for (warning, prefix) in report.warnings.iter().zip(&expected) {
        assert!(warning.starts_with(prefix.as_str()), "{warning}");
    }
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
    let restored = Uuid::new_v4();
    let disabled = Uuid::new_v4();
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

    for name in ["synthetic-restored", "synthetic-disabled"] {
        let folder = checkout.0.join(".gobby/skills").join(name);
        fs::create_dir_all(&folder)?;
        fs::write(
            folder.join("SKILL.md"),
            format!(
                "---\nname: {name}\ndescription: Updated project skill\n---\n\nProject body.\n"
            ),
        )?;
    }
    let folder = checkout.0.join(".gobby/skills/synthetic-restored");
    fs::File::create(folder.join("binary.txt"))?.set_len(1024 * 1024 + 1)?;
    fs::write(folder.join("notes.txt"), "Project companion")?;
    fixture.client.execute(
        "INSERT INTO skills (id, name, description, content, source, project_id, metadata, enabled, deleted_at)
         VALUES ($1, 'synthetic-restored', 'Old', 'Old', 'project', $3, '{\"project_sync\":{\"owner\":\"gobby\"}}', false, now()),
                ($2, 'synthetic-disabled', 'Old', 'Old', 'project', $3, '{\"project_sync\":{\"owner\":\"gobby\"}}', false, NULL)",
        &[&restored, &disabled, &project_id],
    ).await?;
    fixture
        .registry
        .reconcile_project_skills(project_id, &checkout.0)
        .await
        .context("expected complete project Skills reconciliation to succeed")?;
    assert!(fixture.retired(owned).await?);
    assert!(!fixture.retired(manual).await?);
    for (id, enabled) in [(restored, true), (disabled, false)] {
        let row = fixture
            .client
            .query_one(
                "SELECT description, enabled FROM skills WHERE id = $1 AND deleted_at IS NULL",
                &[&id],
            )
            .await?;
        assert_eq!(row.try_get::<_, String>(0)?, "Updated project skill");
        assert_eq!(row.try_get::<_, bool>(1)?, enabled);
    }
    let file = fixture
        .client
        .query_one(
            "SELECT path, content FROM skill_files WHERE skill_id = $1 AND deleted_at IS NULL",
            &[&restored],
        )
        .await?;
    assert_eq!(file.try_get::<_, String>(0)?, "notes.txt");
    assert_eq!(file.try_get::<_, String>(1)?, "Project companion");
    Ok(())
}
