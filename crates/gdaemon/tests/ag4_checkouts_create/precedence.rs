//! Python's refusal order (`worktrees/creation.py:92-300`): the supplied path, base
//! selection with its fetch, self-base, the `create_branch=false` branch check, the branch
//! conflict, Git, then the task.

use anyhow::{Context, Result};
use serde_json::{Value, json};
use uuid::Uuid;

use super::world::{CALLER_TIP, Fixture, MACHINE, PROJECT, WORKTREE, refusal};

/// Assert the reply first, then that nothing moved: Git, rows and effects.
async fn assert_refused(fixture: &Fixture, arguments: Value, expected: Value) -> Result<()> {
    let before = fixture.snapshot().await?;
    let answer = fixture.create(&arguments).await;
    assert_eq!(answer, expected, "{arguments}");
    assert_eq!(
        fixture.snapshot().await?,
        before,
        "{arguments}: state moved"
    );
    assert_eq!(fixture.calls(), Vec::new(), "{arguments}: effects ran");
    Ok(())
}

/// A supplied path outside the managed root is refused before base selection, so an
/// origin base is never fetched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn path_outside_root_is_refused_before_the_origin_fetch() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    tokio::task::block_in_place(|| fixture.seed_remote_only_branch())?;
    let outside = fixture.root.join("elsewhere/seat");
    let root = fixture.managed_root();
    assert_refused(
        &fixture,
        json!({
            "branch_name": "seat",
            "base_branch": "origin/remote-only",
            "worktree_path": outside.to_str().context("outside path")?,
        }),
        refusal(
            &format!("Worktree path must be under {}", root.display()),
            "worktree_path_outside_root",
        ),
    )
    .await?;
    assert!(
        !fixture.has_ref("refs/remotes/origin/remote-only")?,
        "no fetch ran"
    );
    assert!(!outside.exists());
    Ok(())
}

/// An origin base fetches exactly its remote-tracking ref and forks from it; the row
/// records the stripped branch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn origin_base_fetches_its_remote_tracking_ref() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    tokio::task::block_in_place(|| fixture.seed_remote_only_branch())?;
    let answer = fixture
        .create(&json!({"branch_name": "seat", "base_branch": "origin/remote-only"}))
        .await;
    let created = fixture.created_id().await?;
    let path = fixture.default_path("seat");
    assert_eq!(
        answer["result"]["worktree_path"],
        json!(path.to_str()),
        "{answer}"
    );
    assert_eq!(answer["result"]["event"]["base_branch"], "remote-only");
    assert!(created.is_some());
    assert!(fixture.has_ref("refs/remotes/origin/remote-only")?);
    assert_eq!(fixture.branch_tip("seat")?.as_deref(), Some(CALLER_TIP));
    Ok(())
}

/// Base selection's own refusals, each before any Git write.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn base_selection_refusals() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    for (base, error, code) in [
        (
            "missing-base",
            "Cannot resolve selected base refs/heads/missing-base",
            "base_ref_unavailable",
        ),
        (
            "edfec7f859",
            "base_branch must name a branch, not a commit sha",
            "base_branch_is_commit_sha",
        ),
        (
            "refs/tags/v1",
            "Unsupported base ref: refs/tags/v1",
            "invalid_base_ref",
        ),
        (
            "bad..ref",
            "Invalid base branch: bad..ref",
            "invalid_base_ref",
        ),
    ] {
        assert_refused(
            &fixture,
            json!({"branch_name": "seat", "base_branch": base}),
            refusal(error, code),
        )
        .await?;
    }
    Ok(())
}

/// A missing base is reported before self-base and before the branch conflict.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_base_wins_over_self_base_and_conflict() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    fixture
        .execute(
            "INSERT INTO worktrees(id, project_id, machine_id, branch_name, worktree_path, base_branch) VALUES ($1, $2, $3, 'absent', '/nonexistent/absent', 'main')",
            &[&Uuid::new_v4(), &PROJECT, &MACHINE],
        )
        .await?;
    assert_refused(
        &fixture,
        json!({"branch_name": "absent", "base_branch": "absent"}),
        refusal(
            "Cannot resolve selected base refs/heads/absent",
            "base_ref_unavailable",
        ),
    )
    .await
}

/// A base equal to the branch is refused once the base resolves, ahead of the conflict
/// the seeded row would raise; a `refs/heads/` branch prefix compares stripped.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn self_base_is_refused_before_the_branch_conflict() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    for branch in ["existing-worktree", "refs/heads/existing-worktree"] {
        assert_refused(
            &fixture,
            json!({"branch_name": branch, "base_branch": "existing-worktree"}),
            refusal(
                "Choose a merge base different from the worktree branch",
                "merge_target_is_source_branch",
            ),
        )
        .await?;
    }
    Ok(())
}

/// `create_branch=false` needs the branch to exist.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_branch_without_create_branch() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    assert_refused(
        &fixture,
        json!({"branch_name": "nope", "base_branch": "main", "create_branch": false}),
        refusal("Branch 'nope' does not exist", "branch_not_found"),
    )
    .await
}

/// The branch conflict comes after base selection, and names the existing row.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn branch_conflict_follows_base_selection() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    assert_refused(
        &fixture,
        json!({"branch_name": "existing-worktree", "base_branch": "no-such-base"}),
        refusal(
            "Cannot resolve selected base refs/heads/no-such-base",
            "base_ref_unavailable",
        ),
    )
    .await?;
    let existing = fixture
        .existing_worktree
        .to_str()
        .context("existing path")?;
    assert_refused(
        &fixture,
        json!({"branch_name": "existing-worktree", "base_branch": "main"}),
        json!({"result": {
            "success": false,
            "error": "Worktree already exists for branch 'existing-worktree'",
            "error_code": "branch_conflict",
            "existing_worktree_id": WORKTREE.to_string(),
            "existing_path": existing,
        }}),
    )
    .await
}

/// An unknown task is found only after Git created the checkout, which is then rolled
/// back; every earlier refusal wins over it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_task_is_found_after_git_and_rolled_back() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    let task = Uuid::new_v4();
    assert_refused(
        &fixture,
        json!({"branch_name": "seat", "task_id": task.to_string()}),
        refusal(
            &format!("Invalid task reference: Task {task} not found"),
            "invalid_task_reference",
        ),
    )
    .await?;
    assert_eq!(fixture.branch_tip("seat")?, None);
    assert!(!fixture.default_path("seat").exists());
    assert_refused(
        &fixture,
        json!({"branch_name": "existing-worktree", "base_branch": "main", "task_id": task.to_string()}),
        json!({"result": {
            "success": false,
            "error": "Worktree already exists for branch 'existing-worktree'",
            "error_code": "branch_conflict",
            "existing_worktree_id": WORKTREE.to_string(),
            "existing_path": fixture.existing_worktree.to_str().context("existing path")?,
        }}),
    )
    .await?;
    assert_refused(
        &fixture,
        json!({"branch_name": "seat", "base_branch": "missing-base", "task_id": task.to_string()}),
        refusal(
            "Cannot resolve selected base refs/heads/missing-base",
            "base_ref_unavailable",
        ),
    )
    .await
}

/// A failed origin fetch reports Git's stderr with any URL userinfo redacted to `***`.
/// The origin URL is a file path whose text carries an https URL with userinfo, which
/// Git echoes in its error, so no network is touched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fetch_failure_redacts_url_userinfo() -> Result<()> {
    let fixture = Fixture::open_default().await?;
    tokio::task::block_in_place(|| {
        super::world::git(
            &fixture.repo,
            &[
                "remote",
                "set-url",
                "origin",
                "file:///nonexistent/https://fixture-user:fixture-secret@127.0.0.1/none.git",
            ],
        )
    })?;
    let before = fixture.snapshot().await?;
    let answer = fixture
        .create(&json!({"branch_name": "seat", "base_branch": "origin/main"}))
        .await;
    let result = &answer["result"];
    assert_eq!(result["success"], false, "{answer}");
    assert_eq!(result["error_code"], "base_ref_unavailable", "{answer}");
    let error = result["error"].as_str().context("fetch error text")?;
    assert!(
        error.starts_with("Failed to fetch origin/main: "),
        "{error}"
    );
    assert!(error.contains("https://***@127.0.0.1/none.git"), "{error}");
    assert!(
        !error.contains("fixture-secret") && !error.contains("fixture-user"),
        "{error}"
    );
    assert_eq!(fixture.snapshot().await?, before);
    assert_eq!(fixture.calls(), Vec::new());
    Ok(())
}
