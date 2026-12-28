#![cfg(unix)]

use std::fs::{self, DirBuilder};
use std::os::unix::fs::DirBuilderExt;

use anyhow::{Result, ensure};
use gobby_core::git_child::{GitExit, run_git};
use gobby_core::postgres::connect_readwrite_without_grant;
use gobby_core::postgres_pool::{Pool, PoolSettings};
use gobby_core::schema::SchemaRunner;
use gobby_test_support::database::{RunDatabase, start_run_database};
use gobby_test_support::hub_guard::{check_test_hub, database_url_for_tests};
use serde_json::json;
use tempfile::TempDir;
use uuid::Uuid;

use super::*;

#[path = "tests/guard.rs"]
mod guard;
#[path = "tests/operations.rs"]
mod operations;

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

pub(super) fn divergent_checkout() -> Result<TempDir> {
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
    Ok(repo)
}

fn conflict_checkout() -> Result<TempDir> {
    let repo = divergent_checkout()?;
    git(repo.path(), &["merge", "topic"], 1)?;
    Ok(repo)
}

struct Fixture {
    pool: Pool,
    _database: RunDatabase,
    repo: TempDir,
    id: Uuid,
    project: Uuid,
    worktree: Uuid,
}

impl Fixture {
    async fn conflicting() -> Result<Self> {
        Self::open(conflict_checkout).await
    }

    async fn open(checkout: impl FnOnce() -> Result<TempDir> + Send + 'static) -> Result<Self> {
        tokio::task::spawn_blocking(move || {
            let repo = checkout()?;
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
            Ok(Self { pool, _database: database, repo, id, project, worktree })
        }).await?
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
async fn merge_abort_refuses_pending_merge_without_changing_git_or_storage() -> Result<()> {
    let fixture = Fixture::conflicting().await?;
    let root = fixture.repo.path();
    let id = fixture.id.to_string();
    let marker = root.join(".git/MERGE_HEAD");
    let merge_head = fs::read(&marker)?;
    let conflicted_file = root.join("conflict.txt");
    let contents = fs::read(&conflicted_file)?;
    let client = fixture.pool.get().await?;
    assert_eq!(
        client
            .execute(
                "UPDATE merge_resolutions SET status='pending' WHERE id=$1",
                &[&fixture.id],
            )
            .await?,
        1
    );

    let refused = merge_abort(&fixture.pool, root, &id).await;

    assert_eq!(
        refused,
        json!({"success": false, "error": "Merge abort unavailable", "error_code": "git_execution_unavailable"})
    );
    assert_eq!(fs::read(marker)?, merge_head);
    assert_eq!(fs::read(conflicted_file)?, contents);
    let row = client
        .query_one(
            "SELECT status FROM merge_resolutions WHERE id=$1",
            &[&fixture.id],
        )
        .await?;
    assert_eq!(row.get::<_, &str>("status"), "pending");
    Ok(())
}

#[test]
fn git_status_verification_refuses_pending_metadata_then_reads_the_checkout() -> Result<()> {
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
    assert_eq!(
        verify_git(root, &args, TIMEOUT),
        Err(GitVerificationError::Metadata(
            MetadataRefusal::PendingRecovery
        ))
    );
    fs::remove_file(journal)?;
    fs::write(root.join("untracked.txt"), "verification fixture")?;
    let output = verify_git(root, &args, TIMEOUT).expect("recovery complete");
    assert_eq!(output.status, GitExit::Code(0));
    assert_eq!(output.stdout, b"?? .gobby/\n?? untracked.txt\n");
    assert!(output.stderr.is_empty());
    assert_eq!(
        verify_git(root, &[OsString::from("reset")], TIMEOUT),
        Err(GitVerificationError::RefusedCommand)
    );
    Ok(())
}
