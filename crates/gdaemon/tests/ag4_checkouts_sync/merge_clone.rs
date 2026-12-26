use super::{Base, CLONE, Fixture, api_key, clone_status, git};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::path::Path;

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
