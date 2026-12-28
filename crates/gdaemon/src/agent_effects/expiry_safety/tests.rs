use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_core::git_child::GitExit;

use super::{BranchProof, Instant, LocalRemoveOutcome, Path};

const SOURCE: &str = "refs/heads/member";
const LANDING: &str = "refs/heads/train";

fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let output = super::super::removal_git(repo, args, None, deadline()).context("run Git")?;
    ensure!(
        output.status == GitExit::Code(0),
        "Git failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
}

fn fixture() -> Result<(tempfile::TempDir, BranchProof)> {
    let tmp = tempfile::tempdir()?;
    let repo = tmp.path();
    git(repo, &["init", "-b", "main"])?;
    git(repo, &["config", "user.name", "Expiry test"])?;
    git(repo, &["config", "user.email", "expiry@example.invalid"])?;
    git(repo, &["commit", "--allow-empty", "-m", "base"])?;
    git(repo, &["branch", "member"])?;
    git(repo, &["branch", "train"])?;
    let oid = git(repo, &["rev-parse", "HEAD"])?;
    let proof = BranchProof {
        source_ref: SOURCE.into(),
        source_oid: oid.clone(),
        target_ref: LANDING.into(),
        target_oid: oid,
    };
    let worktree = repo.join("removed-worktree");
    let path = worktree.to_str().context("worktree path")?;
    git(repo, &["worktree", "add", path, "member"])?;
    git(repo, &["worktree", "remove", path])?;
    assert!(!worktree.exists());
    Ok((tmp, proof))
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(10)
}

fn assert_incomplete(outcome: Result<(), LocalRemoveOutcome>, text: &str) {
    assert!(matches!(outcome, Err(LocalRemoveOutcome::Incomplete {
        error, error_code, git_deleted: true,
    }) if error.contains(text) && error_code == "worktree_removal_incomplete"));
}

#[test]
fn compare_delete_preserves_a_moved_source() -> Result<()> {
    let (tmp, proof) = fixture()?;
    let repo = tmp.path();
    git(repo, &["commit", "--allow-empty", "-m", "new source work"])?;
    let new_tip = git(repo, &["rev-parse", "HEAD"])?;
    git(repo, &["update-ref", SOURCE, &new_tip])?;
    assert_incomplete(proof.remove(repo, deadline()), "a branch changed");
    assert_eq!(git(repo, &["rev-parse", SOURCE])?, new_tip);
    assert_eq!(git(repo, &["rev-parse", LANDING])?, proof.target_oid);
    Ok(())
}

#[test]
fn compare_delete_keeps_source_when_landing_moves() -> Result<()> {
    let (tmp, proof) = fixture()?;
    let repo = tmp.path();
    git(repo, &["commit", "--allow-empty", "-m", "new landing"])?;
    let new_tip = git(repo, &["rev-parse", "HEAD"])?;
    git(repo, &["update-ref", LANDING, &new_tip])?;
    assert_incomplete(proof.remove(repo, deadline()), "a branch changed");
    assert_eq!(git(repo, &["rev-parse", SOURCE])?, proof.source_oid);
    assert_eq!(git(repo, &["rev-parse", LANDING])?, new_tip);
    Ok(())
}

#[test]
fn compare_delete_keeps_source_when_landing_is_deleted() -> Result<()> {
    let (tmp, proof) = fixture()?;
    let repo = tmp.path();
    git(repo, &["update-ref", "-d", LANDING])?;
    assert_incomplete(proof.remove(repo, deadline()), "a branch changed");
    assert_eq!(git(repo, &["rev-parse", SOURCE])?, proof.source_oid);
    assert_eq!(git(repo, &["for-each-ref", LANDING])?, "");
    Ok(())
}

#[test]
fn compare_delete_keeps_the_landed_commit_reachable_after_a_symbolic_ref_change() -> Result<()> {
    let (tmp, mut proof) = fixture()?;
    let repo = tmp.path();
    git(repo, &["switch", "member"])?;
    git(repo, &["commit", "--allow-empty", "-m", "landed work"])?;
    git(repo, &["switch", "main"])?;
    proof.source_oid = git(repo, &["rev-parse", SOURCE])?;
    git(repo, &["update-ref", LANDING, &proof.source_oid])?;
    proof.target_oid = git(repo, &["rev-parse", LANDING])?;
    assert_ne!(git(repo, &["rev-parse", "HEAD"])?, proof.target_oid);
    git(repo, &["symbolic-ref", LANDING, SOURCE])?;
    assert_eq!(
        git(repo, &["rev-parse", "--verify", LANDING])?,
        proof.target_oid
    );

    let removal = proof.remove(repo, deadline());

    let landing_after = git(repo, &["rev-parse", "--verify", LANDING]);
    assert!(
        landing_after.is_ok(),
        "landing ref became dangling: {landing_after:?}"
    );
    assert_eq!(landing_after?, proof.target_oid);
    assert!(removal.is_ok(), "{removal:?}");
    let symbolic = super::super::removal_git(
        repo,
        &["symbolic-ref", "--quiet", LANDING],
        None,
        deadline(),
    )
    .context("check landing ref type")?;
    assert_eq!(symbolic.status, GitExit::Code(1));
    assert_eq!(git(repo, &["for-each-ref", SOURCE])?, "");
    Ok(())
}

#[test]
fn compare_delete_preserves_a_branch_reattached_in_the_main_checkout() -> Result<()> {
    let (tmp, proof) = fixture()?;
    let repo = tmp.path();
    git(repo, &["switch", "member"])?;
    assert_incomplete(proof.remove(repo, deadline()), "branch occupancy");
    assert_eq!(git(repo, &["symbolic-ref", "HEAD"])?, SOURCE);
    assert_eq!(git(repo, &["rev-parse", SOURCE])?, proof.source_oid);
    Ok(())
}

#[test]
fn branch_occupancy_distinguishes_a_detached_checkout_from_rebase_or_bisect() -> Result<()> {
    let (tmp, proof) = fixture()?;
    let repo = tmp.path();
    let worktree = repo.join("attached-elsewhere");
    let path = worktree.to_str().context("worktree path")?;
    git(repo, &["worktree", "add", path, "member"])?;
    assert!(!proof.branch_available(repo, None, deadline()));
    git(&worktree, &["switch", "--detach"])?;
    assert!(proof.branch_available(repo, None, deadline()));
    let git_dir = git(&worktree, &["rev-parse", "--absolute-git-dir"])?;
    let git_dir = Path::new(&git_dir);
    for directory in ["rebase-merge", "rebase-apply"] {
        let state = git_dir.join(directory);
        std::fs::create_dir(&state)?;
        std::fs::write(state.join("head-name"), format!("{SOURCE}\n"))?;
        assert!(
            !proof.branch_available(repo, None, deadline()),
            "{directory}"
        );
        std::fs::remove_dir_all(state)?;
    }
    std::fs::write(git_dir.join("BISECT_START"), "member\n")?;
    assert!(!proof.branch_available(repo, None, deadline()));
    assert_eq!(git(repo, &["rev-parse", SOURCE])?, proof.source_oid);
    Ok(())
}
