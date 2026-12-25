//! The managed root (`worktrees/creation.py:75-81`): a supplied path is canonicalized,
//! following symlinks, and must lie strictly below `<home>/worktrees`. A default path is
//! `<root>/<repo dir>/<branch dir>`, and Python refuses an existing path before Git runs.

use anyhow::{Context, Result};
use serde_json::{Value, json};

use super::world::{CALLER_TIP, Fixture, refusal};

/// Supplied paths below the root create there, stored canonically.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_paths_below_the_root_are_accepted() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    let root = fixture.managed_root();
    for (branch, supplied, stored) in [
        (
            "seat-one",
            root.join("checkout/seat-one"),
            root.join("checkout/seat-one"),
        ),
        (
            "seat-two",
            root.join("checkout/../checkout/seat-two"),
            root.join("checkout/seat-two"),
        ),
    ] {
        let answer = fixture
            .create(&json!({
                "branch_name": branch,
                "worktree_path": supplied.to_str().context("supplied path")?,
            }))
            .await;
        let stored_text = stored.to_str().context("stored path")?;
        assert_eq!(answer["result"]["worktree_path"], stored_text, "{answer}");
        assert_eq!(answer["result"]["event"]["worktree_path"], stored_text);
        let head =
            tokio::task::block_in_place(|| super::world::git(&stored, &["rev-parse", "HEAD"]))?;
        assert_eq!(head.trim(), CALLER_TIP);
        let rows = fixture.rows().await?;
        assert!(
            rows["worktrees"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|row| row["branch_name"] == branch && row["worktree_path"] == stored_text),
            "{branch}: {rows}"
        );
    }
    Ok(())
}

/// The root itself, `..` escapes and a symlink inside the root that leads out are refused
/// before anything is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paths_outside_the_root_are_refused() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    let root = fixture.managed_root();
    let outside = fixture.root.join("outside");
    std::fs::create_dir(&outside)?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, root.join("escape"))?;
    let before = fixture.snapshot().await?;
    let expected = refusal(
        &format!("Worktree path must be under {}", root.display()),
        "worktree_path_outside_root",
    );
    for supplied in [
        root.clone(),
        root.join("."),
        root.join("../scratchpad/clean"),
        root.join("checkout/../../outside/seat"),
        fixture.root.join("elsewhere/seat"),
        #[cfg(unix)]
        root.join("escape/seat"),
    ] {
        let answer = fixture
            .create(&json!({
                "branch_name": "seat",
                "worktree_path": supplied.to_str().context("supplied path")?,
            }))
            .await;
        assert_eq!(answer, expected, "{}", supplied.display());
    }
    assert_eq!(fixture.snapshot().await?, before);
    assert_eq!(fixture.calls(), Vec::new());
    assert_eq!(
        std::fs::read_dir(&outside)?.count(),
        0,
        "nothing written outside"
    );
    assert!(!fixture.home.join("scratchpad").exists());
    assert_eq!(fixture.branch_tip("seat")?, None);
    Ok(())
}

/// Every file below `directory`, relative, with its bytes.
fn listing(directory: &std::path::Path) -> Result<Vec<(String, Vec<u8>)>> {
    let mut files = Vec::new();
    let mut pending = vec![directory.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                let relative = path
                    .strip_prefix(directory)?
                    .to_str()
                    .context("listed path")?
                    .to_owned();
                files.push((relative, std::fs::read(&path)?));
            }
        }
    }
    files.sort();
    Ok(files)
}

/// A default path that already exists fails as Python's Git layer does, before Git runs,
/// and the existing directory is left as it was: `..` lands on the root itself, `.` on
/// the repository directory, and `a b` collapses onto an existing `a-b`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn existing_default_paths_fail_before_git_and_stay_untouched() -> Result<()> {
    for (branch, existing) in [("..", None), (".", Some("")), ("a b", Some("a-b"))] {
        let fixture = Fixture::open_default().await?;
        let repo_dir = fixture.managed_root().join("checkout");
        if let Some(existing) = existing {
            let directory = repo_dir.join(existing);
            std::fs::create_dir_all(&directory)?;
            std::fs::write(directory.join("keep.txt"), b"pre-existing\n")?;
        }
        let root = fixture.managed_root();
        let files_before = listing(&root)?;
        let before = fixture.snapshot().await?;
        let answer = fixture.create(&json!({"branch_name": branch})).await;
        assert_eq!(
            answer,
            refusal("Failed to create git worktree", "git_create_failed"),
            "{branch}"
        );
        assert_eq!(fixture.snapshot().await?, before, "{branch}");
        assert_eq!(listing(&root)?, files_before, "{branch}");
        assert_eq!(fixture.calls(), Vec::new(), "{branch}");
        let refs: Value =
            tokio::task::block_in_place(|| fixture.git_state())?["source"]["refs"].clone();
        assert!(
            refs.get(format!("refs/heads/{branch}")).is_none(),
            "{branch}: no branch was made"
        );
    }
    Ok(())
}

/// A supplied path that already exists below the root, the existing worktree's checkout
/// or a non-empty directory, fails as Python's Git layer does ("Path already exists",
/// answered as "Failed to create git worktree") before `git worktree add`, and is left
/// byte-identical, the existing worktree still registered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn supplied_existing_paths_fail_before_git_and_stay_untouched() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    let occupied = fixture.managed_root().join("checkout/occupied");
    std::fs::create_dir_all(occupied.join("nested"))?;
    std::fs::write(occupied.join("keep.txt"), b"pre-existing\n")?;
    std::fs::write(occupied.join("nested/inner.txt"), b"inner\n")?;
    for (branch, supplied) in [
        ("seat-one", fixture.existing_worktree.clone()),
        ("seat-two", occupied.clone()),
    ] {
        let files_before = listing(&supplied)?;
        let before = fixture.snapshot().await?;
        let answer = fixture
            .create(&json!({
                "branch_name": branch,
                "worktree_path": supplied.to_str().context("supplied path")?,
            }))
            .await;
        let label = supplied.display().to_string();
        assert_eq!(
            answer,
            refusal("Failed to create git worktree", "git_create_failed"),
            "{label}"
        );
        assert_eq!(listing(&supplied)?, files_before, "{label}");
        assert_eq!(fixture.snapshot().await?, before, "{label}");
        assert_eq!(fixture.branch_tip(branch)?, None, "{label}");
        assert_eq!(fixture.calls(), Vec::new(), "{label}");
    }
    let state = tokio::task::block_in_place(|| fixture.git_state())?;
    assert_eq!(
        state["source"]["worktrees"],
        json!([{
            "path": "gobby/worktrees/synthetic-launch-project/existing-worktree",
            "branch": "refs/heads/existing-worktree",
        }]),
        "the existing worktree stays registered"
    );
    Ok(())
}
