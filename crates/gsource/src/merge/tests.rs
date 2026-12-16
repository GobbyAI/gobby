#![cfg(unix)]

use std::cell::Cell;
use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt;

use anyhow::{Result, ensure};
use gobby_core::git_child::{GitExit, run_git};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::PoolSettings;
use gobby_core::schema::SchemaRunner;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use tempfile::TempDir;
use uuid::Uuid;

use super::*;

const TIMEOUT: Duration = Duration::from_secs(10);

fn git(root: &Path, args: &[&str], expected: i32) -> Result<()> {
    let args: Vec<OsString> = args.iter().map(OsString::from).collect();
    let output = run_git(root, &args, None, TIMEOUT)?;
    ensure!(
        output.status == GitExit::Code(expected),
        "Git {args:?} returned {:?}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    Ok(())
}

fn repository() -> Result<TempDir> {
    let repo = TempDir::new()?;
    let root = repo.path();
    git(root, &["init", "-b", "main"], 0)?;
    git(root, &["config", "user.email", "merge@example.test"], 0)?;
    git(root, &["config", "user.name", "Merge fixture"], 0)?;
    git(root, &["config", "commit.gpgsign", "false"], 0)?;
    Ok(repo)
}

fn conflict_checkout() -> Result<TempDir> {
    let repo = repository()?;
    let root = repo.path();
    let path = root.join("conflict.txt");
    fs::write(&path, "base\n")?;
    git(root, &["add", "conflict.txt"], 0)?;
    git(root, &["commit", "-m", "base"], 0)?;
    git(root, &["switch", "-c", "topic"], 0)?;
    fs::write(&path, "theirs\n")?;
    git(root, &["commit", "-am", "topic"], 0)?;
    git(root, &["switch", "main"], 0)?;
    fs::write(&path, "ours\n")?;
    git(root, &["commit", "-am", "main"], 0)?;
    git(root, &["merge", "topic"], 1)?;
    Ok(repo)
}

struct Fixture {
    pool: Pool,
    database: RunDatabase,
    repo: TempDir,
    id: Uuid,
}

impl Fixture {
    async fn conflicting() -> Result<Self> {
        tokio::task::spawn_blocking(|| {
            let repo = conflict_checkout()?;
            let root = repo.path().canonicalize()?;
            let url = database_url_for_tests()?;
            let guard = check_test_hub(Some(&url), &|name| std::env::var(name).ok(), None)?;
            let database = start_run_database(&guard)?;
            let mut admin = connect_readwrite_without_grant(database.url())?;
            SchemaRunner::new(&mut admin, "public")?
                .with_catalog_lock_wait(
                    SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                    SchemaRunner::TEST_CATALOG_LOCK_DEADLINE,
                )
                .apply()?;
            let user = Uuid::new_v4();
            let machine = Uuid::new_v4();
            let project = Uuid::new_v4();
            let worktree = Uuid::new_v4();
            let id = Uuid::new_v4();
            admin.execute(
                "INSERT INTO users (id,email,name,password_hash) VALUES ($1,'merge@example.test','Fixture','fixture')",
                &[&user],
            )?;
            admin.execute("INSERT INTO machines (id,owner_user_id) VALUES ($1,$2)", &[&machine, &user])?;
            admin.execute("INSERT INTO projects (id,name) VALUES ($1,'merge-fixture')", &[&project])?;
            admin.execute(
                "INSERT INTO worktrees (id,project_id,machine_id,worktree_path,branch_name) VALUES ($1,$2,$3,$4,'main')",
                &[&worktree, &project, &machine, &root.to_str().expect("UTF-8 fixture root")],
            )?;
            admin.execute(
                "INSERT INTO merge_resolutions (id,worktree_id,source_branch,target_branch,status) VALUES ($1,$2,'topic','main','resolved')",
                &[&id, &worktree],
            )?;
            let pool = Pool::build(database.url(), PoolSettings {
                max_size: 2,
                application_name: format!("gobby-gdaemon-merge-{}", id.simple()),
                acquire_timeout: Duration::from_secs(5),
            })?;
            Ok(Self { pool, database, repo, id })
        }).await?
    }

    async fn ddl(&self, sql: &'static str) -> Result<()> {
        let url = self.database.url().to_owned();
        tokio::task::spawn_blocking(move || {
            connect_readwrite_without_grant(&url)?.batch_execute(sql)?;
            Ok(())
        })
        .await?
    }
}

#[tokio::test]
async fn merge_status_hydrates_and_redacts_conflict_rows() -> Result<()> {
    let fixture = Fixture::conflicting().await?;
    let id = fixture.id.to_string();
    let status = merge_status(&fixture.pool, fixture.repo.path(), &id, false).await;
    assert_eq!(status["success"], true, "{status}");
    assert_eq!(status["resolution"]["status"], "pending");
    assert_eq!(status["pending_count"], 1);
    assert_eq!(status["resolved_count"], 0);
    let conflict = &status["conflicts"][0];
    assert_eq!(conflict["file_path"], "conflict.txt");
    assert_eq!(conflict["status"], "pending");
    assert!(conflict.get("ours_content").is_none());
    assert!(conflict.get("theirs_content").is_none());

    let client = fixture.pool.get().await?;
    let rows = client
        .query(
            "SELECT file_path, status FROM merge_conflicts WHERE resolution_id=$1",
            &[&fixture.id],
        )
        .await?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get::<_, &str>("file_path"), "conflict.txt");
    assert_eq!(rows[0].get::<_, &str>("status"), "pending");
    let details = merge_status(&fixture.pool, fixture.repo.path(), &id, true).await;
    assert_eq!(details["conflicts"][0]["id"], conflict["id"]);
    assert_eq!(
        details["conflicts"][0]["ours_content"]
            .as_str()
            .map(str::trim_end),
        Some("ours")
    );
    assert_eq!(
        details["conflicts"][0]["theirs_content"]
            .as_str()
            .map(str::trim_end),
        Some("theirs")
    );
    Ok(())
}

#[tokio::test]
async fn merge_abort_refuses_resolved_and_retries_deletion_after_git() -> Result<()> {
    let fixture = Fixture::conflicting().await?;
    let root = fixture.repo.path();
    let id = fixture.id.to_string();
    let marker = root.join(".git/MERGE_HEAD");
    let refused = merge_abort(&fixture.pool, root, &id).await;
    assert_eq!(
        refused,
        json!({"success": false, "error": "Cannot abort: merge is already resolved"})
    );
    assert!(marker.is_file());

    let client = fixture.pool.get().await?;
    assert_eq!(
        client
            .execute(
                "UPDATE merge_resolutions SET status='pending' WHERE id=$1",
                &[&fixture.id]
            )
            .await?,
        1
    );
    fixture.ddl("CREATE FUNCTION refuse_resolution_delete() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NULL; END;';
                 CREATE TRIGGER refuse_resolution_delete BEFORE DELETE ON merge_resolutions FOR EACH ROW EXECUTE FUNCTION refuse_resolution_delete();").await?;
    let failed_delete = merge_abort(&fixture.pool, root, &id).await;
    assert!(
        !marker.exists(),
        "Git abort must precede the database deletion"
    );
    assert_eq!(
        failed_delete,
        json!({"success": false, "error": "Failed to abort merge"})
    );
    assert!(
        client
            .query_opt(
                "SELECT id FROM merge_resolutions WHERE id=$1",
                &[&fixture.id]
            )
            .await?
            .is_some()
    );

    fixture
        .ddl("DROP TRIGGER refuse_resolution_delete ON merge_resolutions;")
        .await?;
    let retried = merge_abort(&fixture.pool, root, &id).await;
    assert_eq!(
        retried,
        json!({"success": true, "message": "Merge aborted successfully", "resolution_id": id})
    );
    assert!(
        client
            .query_opt(
                "SELECT id FROM merge_resolutions WHERE id=$1",
                &[&fixture.id]
            )
            .await?
            .is_none()
    );
    assert_eq!(fs::read_to_string(root.join("conflict.txt"))?, "ours\n");
    Ok(())
}

#[test]
fn allowed_git_status_refuses_pending_project_journal_without_spawning() -> Result<()> {
    let repo = repository()?;
    let root = repo.path();
    let metadata_dir = root.join(".gobby");
    fs::create_dir(&metadata_dir)?;
    fs::write(metadata_dir.join("project.json"), "{}")?;
    let recovery = metadata_dir.join(".project-update-recovery");
    DirBuilder::new().mode(0o700).create(&recovery)?;
    let journal = recovery.join("pending");
    fs::write(&journal, "pending")?;
    let args = [OsString::from("status"), OsString::from("--porcelain")];
    let launches = Cell::new(0);
    let run = |path: &Path, args: &[OsString], stdin: Option<&[u8]>, timeout| {
        launches.set(launches.get() + 1);
        run_git(path, args, stdin, timeout)
    };
    let refused = verify_git_with(root, &args, TIMEOUT, run);
    assert_eq!(
        launches.get(),
        0,
        "metadata refusal must precede Git launch"
    );
    assert_eq!(
        refused,
        Err(GitVerificationError::Metadata(
            MetadataRefusal::PendingRecovery
        ))
    );

    fs::remove_file(journal)?;
    let allowed = verify_git_with(root, &args, TIMEOUT, run);
    assert_eq!(launches.get(), 1);
    assert!(matches!(allowed, Ok(output) if output.status == GitExit::Code(0)));
    Ok(())
}
