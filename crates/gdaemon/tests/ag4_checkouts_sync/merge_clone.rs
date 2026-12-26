use super::{Base, CLONE, Fixture, api_key, clone_status, git};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_postgres::NoTls;

use crate::ag4_checkouts_fence::{arm, rebind, rotate};

const UNKNOWN: &str =
    include_str!("../../../../tests/contracts/v3/worktrees_clone_merge_unknown.json");

async fn call(fixture: &Fixture, arguments: &Value) -> Value {
    fixture
        .mcp(&api_key(), "gobby-clones", "merge_clone", arguments)
        .await["result"]
        .clone()
}

async fn merge(fixture: &Fixture) -> Value {
    call(fixture, &json!({ "clone_id": CLONE })).await
}

fn commit_file(repo: &Path, path: &str, contents: &str) -> Result<String> {
    std::fs::write(repo.join(path), contents)?;
    git(repo, &["add", "--", path])?;
    git(repo, &["commit", "-m", "Synthetic clone merge change"])?;
    git(repo, &["rev-parse", "HEAD"])
}

fn assert_no_temporary_refs(target: &Path) -> Result<()> {
    assert_eq!(
        git(target, &["for-each-ref", "refs/heads/clone-merge/"])?,
        ""
    );
    Ok(())
}

#[tokio::test]
async fn recorded_unknown_clone_changes_neither_git_nor_rows() -> Result<()> {
    let fixture = Fixture::open(Base::Unchanged).await?;
    let recording: Value = serde_json::from_str(UNKNOWN)?;
    let before = fixture.git_state()?;
    let rows = fixture.rows().await?;
    let reply = call(&fixture, &recording["invocation"]["arguments"]).await;
    assert_eq!(reply, recording["response"], "{reply}");
    assert_eq!(fixture.git_state()?, before);
    assert_eq!(fixture.rows().await?, rows);
    Ok(())
}

#[tokio::test]
async fn lands_the_local_clone_tip_and_restores_gobby_stash_by_oid() -> Result<()> {
    let fixture = Fixture::open(Base::Unchanged).await?;
    let target = fixture.root.join("checkout");
    let source_head = commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    std::fs::create_dir(target.join(".gobby"))?;
    let target_head = commit_file(&target, ".gobby/synthetic-sync.txt", "clean sync\n")?;
    let metadata = target.join(".gobby/synthetic-sync.txt");
    std::fs::write(&metadata, "earlier stash\n")?;
    git(&target, &["stash", "push", "-m", "earlier fixture stash"])?;
    let earlier = git(&target, &["rev-parse", "refs/stash"])?;
    std::fs::write(&metadata, "dirty sync\n")?;

    let reply = merge(&fixture).await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(reply["landing"], "merge", "{reply}");
    assert_eq!(reply["merge_sha"], git(&target, &["rev-parse", "HEAD"])?);
    assert_eq!(git(&target, &["rev-parse", "HEAD^1"])?, target_head);
    assert_eq!(git(&target, &["rev-parse", "HEAD^2"])?, source_head);
    assert_eq!(std::fs::read_to_string(metadata)?, "dirty sync\n");
    let stash = reply["stash_sha"].as_str().context("retained stash OID")?;
    assert_ne!(stash, earlier);
    assert_eq!(
        git(&target, &["stash", "list", "--format=%H"])?,
        format!("{stash}\n{earlier}")
    );
    assert_no_temporary_refs(&target)?;
    assert_eq!(clone_status(&fixture).await?, "merged");
    let cleanup = reply["cleanup_after"]
        .as_str()
        .context("cleanup timestamp")?;
    let recorded: bool = fixture.pool.get().await?.query_one(
        "SELECT cleanup_after = $2::text::timestamptz AND last_sync_at IS NOT NULL \
         AND cleanup_after BETWEEN now() + interval '6 days 23 hours' AND now() + interval '7 days 1 hour' \
         FROM clones WHERE id = $1",
        &[&CLONE, &cleanup],
    ).await?.get(0);
    assert!(recorded, "{reply}");
    Ok(())
}

#[tokio::test]
async fn staged_target_keeps_index_entries_when_clone_lands() -> Result<()> {
    let fixture = Fixture::open(Base::Unchanged).await?;
    let target = fixture.root.join("checkout");
    let source_head = commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    commit_file(&target, "target-only.txt", "target tip\n")?;
    std::fs::create_dir(target.join(".gobby"))?;
    std::fs::write(target.join(".gobby/staged.txt"), "staged\n")?;
    git(&target, &["add", "--", ".gobby/staged.txt"])?;
    let staged = git(&target, &["ls-files", "--stage", "--", ".gobby/staged.txt"])?;

    let reply = merge(&fixture).await;
    assert_eq!(reply["success"], true, "{reply}");
    assert_eq!(reply["landing"], "fast-forward", "{reply}");
    assert_eq!(git(&target, &["rev-parse", "HEAD^1"])?, source_head);
    assert_eq!(
        git(&target, &["ls-files", "--stage", "--", ".gobby/staged.txt"])?,
        staged
    );
    assert_eq!(
        std::fs::read_to_string(target.join("target-only.txt"))?,
        "target tip\n"
    );
    assert_no_temporary_refs(&target)?;
    assert_eq!(clone_status(&fixture).await?, "merged");
    Ok(())
}

#[tokio::test]
async fn conflicting_clone_landing_aborts_and_removes_its_temporary_ref() -> Result<()> {
    let fixture = Fixture::open(Base::Unchanged).await?;
    let target = fixture.root.join("checkout");
    commit_file(&fixture.clone, "tracked.txt", "clone edit\n")?;
    let target_head = commit_file(&target, "tracked.txt", "target edit\n")?;
    let index = git(&target, &["ls-files", "--stage"])?;

    let reply = merge(&fixture).await;
    assert_eq!(reply["success"], false, "{reply}");
    assert_eq!(reply["has_conflicts"], true, "{reply}");
    assert_eq!(reply["conflicted_files"], json!(["tracked.txt"]));
    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, target_head);
    assert_eq!(git(&target, &["ls-files", "--stage"])?, index);
    assert_eq!(
        std::fs::read_to_string(target.join("tracked.txt"))?,
        "target edit\n"
    );
    assert!(!target.join(".git/MERGE_HEAD").exists());
    assert_no_temporary_refs(&target)?;
    assert_eq!(clone_status(&fixture).await?, "active");
    Ok(())
}

#[tokio::test]
async fn clone_repository_filter_configuration_is_refused_before_landing() -> Result<()> {
    let fixture = Fixture::open(Base::Unchanged).await?;
    let target = fixture.root.join("checkout");
    commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    git(
        &fixture.clone,
        &["config", "filter.synthetic.required", "true"],
    )?;
    let before = fixture.git_state()?;
    let rows = fixture.rows().await?;

    let reply = merge(&fixture).await;
    assert_eq!(reply["success"], false, "{reply}");
    assert!(
        reply["error"]
            .as_str()
            .is_some_and(|error| error.contains("config")),
        "{reply}"
    );
    assert_eq!(fixture.git_state()?, before);
    assert_eq!(fixture.rows().await?, rows);
    assert_no_temporary_refs(&target)?;
    Ok(())
}

fn start_admitted(fixture: &Arc<Fixture>) -> JoinHandle<Value> {
    let capture = fixture.pool.capture_fence();
    let fixture = Arc::clone(fixture);
    tokio::spawn(capture.scope(async move { merge(&fixture).await }))
}

async fn wait_for_boundary<T>(
    operation: &JoinHandle<Value>,
    mut probe: impl AsyncFnMut() -> Result<Option<T>>,
) -> Result<T> {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if let Some(value) = probe().await? {
                return Ok(value);
            }
            anyhow::ensure!(!operation.is_finished(), "merge ended before the boundary");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("waiting for clone merge boundary")?
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn superseded_capture_refuses_before_fetch_writes() -> Result<()> {
    let fixture = Arc::new(Fixture::open(Base::Unchanged).await?);
    let target = fixture.root.join("checkout");
    commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    let before = fixture.git_state()?;
    let rows = fixture.rows().await?;
    let index = std::fs::read(target.join(".git/index"))?;
    let owner = arm(&fixture._database, &fixture.pool).await?;
    let (observer, connection) = tokio_postgres::connect(fixture._database.url(), NoTls).await?;
    tokio::spawn(connection);
    owner
        .batch_execute("BEGIN; LOCK TABLE deployment_runtime IN ACCESS EXCLUSIVE MODE")
        .await?;
    let operation = start_admitted(&fixture);
    let reached = wait_for_boundary(&operation, async || {
        let waiting: bool = observer
            .query_one(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE datname = current_database() \
                 AND application_name = 'gobby-gdaemon-ag4-sync-fixture' \
                 AND wait_event_type = 'Lock' AND query LIKE '%deployment_runtime%')",
                &[],
            )
            .await?
            .get(0);
        Ok(waiting.then_some(()))
    })
    .await;
    if reached.is_ok() {
        rotate(&owner).await?;
        fixture.pool.revoke_fence();
    }
    owner.batch_execute("COMMIT").await?;
    let reply = operation.await?;
    reached.with_context(|| format!("merge response: {reply}"))?;
    assert_eq!(reply["isError"], true, "{reply}");
    assert_eq!(fixture.git_state()?, before);
    assert_eq!(std::fs::read(target.join(".git/index"))?, index);
    assert_eq!(fixture.rows().await?, rows);
    assert_no_temporary_refs(&target)?;
    Ok(())
}

async fn change_while_settlement_waits(replace_row: bool) -> Result<()> {
    let fixture = Arc::new(Fixture::open(Base::Unchanged).await?);
    let target = fixture.root.join("checkout");
    commit_file(&fixture.clone, "from-clone.txt", "local clone tip\n")?;
    let target_ref = target.join(".git/refs/heads/main");
    let before = std::fs::read_to_string(&target_ref)?;
    let owner = arm(&fixture._database, &fixture.pool).await?;
    owner.batch_execute("BEGIN").await?;
    owner
        .query_one("SELECT id FROM clones WHERE id = $1 FOR UPDATE", &[&CLONE])
        .await?;
    let operation = start_admitted(&fixture);
    let moved = wait_for_boundary(&operation, async || {
        let current = std::fs::read_to_string(&target_ref)?;
        Ok((current != before).then_some(current))
    })
    .await;
    if replace_row && moved.is_ok() {
        owner
            .execute(
                "UPDATE clones SET updated_at = now() WHERE id = $1",
                &[&CLONE],
            )
            .await?;
    } else {
        fixture.pool.revoke_fence();
    }
    owner.batch_execute("COMMIT").await?;
    let reply = operation.await?;
    let landed = moved.with_context(|| format!("merge response: {reply}"))?;
    let landed = landed.trim();
    assert_eq!(reply["merge_sha"], landed, "{reply}");
    if replace_row {
        assert_eq!(reply["error_code"], "merge_unsettled", "{reply}");
        assert_eq!(clone_status(&fixture).await?, "active");
        rebind(&owner, &fixture.pool).await?;
        let retry = merge(&fixture).await;
        assert_eq!(retry["success"], true, "{retry}");
        assert_eq!(retry["merge_sha"], landed, "{retry}");
    } else {
        assert_eq!(reply["success"], true, "{reply}");
    }
    assert_eq!(git(&target, &["rev-parse", "HEAD"])?, landed);
    assert_eq!(clone_status(&fixture).await?, "merged");
    assert_no_temporary_refs(&target)?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn revoked_binding_preserves_admitted_epoch_through_settlement() -> Result<()> {
    change_while_settlement_waits(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replaced_row_reports_landed_oid_and_retry_does_not_commit_again() -> Result<()> {
    change_while_settlement_waits(true).await
}
