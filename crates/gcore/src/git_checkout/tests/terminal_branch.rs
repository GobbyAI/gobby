use super::{Fixture, fs, git, prepare_checkpoint_objects};
use crate::git_checkout::{TerminalBranchError, TerminalBranchUpdate};

const TARGET: &str = "refs/heads/feature";

#[tokio::test]
async fn terminal_branch_cas_advances_the_matching_loose_tip() -> anyhow::Result<()> {
    let (tip, checkpoint) = advance_matching_branch(false).await?;
    assert_eq!(tip, checkpoint);
    Ok(())
}

#[tokio::test]
async fn terminal_branch_cas_advances_the_matching_packed_tip() -> anyhow::Result<()> {
    let (tip, checkpoint) = advance_matching_branch(true).await?;
    assert_eq!(tip, checkpoint);
    Ok(())
}

async fn advance_matching_branch(packed: bool) -> anyhow::Result<(String, String)> {
    let fixture = Fixture::new()?;
    let common = fixture.source.join(".git");
    let loose = common.join(TARGET);
    if packed {
        git(&fixture.source, &["pack-refs", "--all", "--prune"])?;
        assert!(!loose.exists(), "packed fixture must have no loose branch");
    } else {
        assert!(loose.is_file(), "loose fixture must have a loose branch");
    }
    let old = branch_tip(&fixture)?;
    let original_head = git(&fixture.worktree, &["symbolic-ref", "HEAD"])?;
    let original_index = fs::read(fixture.worktree_metadata().join("index"))?;
    let (held, mut view, checkpoint, _) = prepare_checkpoint_objects(&fixture).await?;
    let expected = view.head().await?;
    let imported = view.import_loose_objects(&held, &checkpoint)?;
    assert_eq!(expected.as_str(), old);
    assert_ne!(old, checkpoint.as_str());

    view.advance_terminal_branch(
        &held,
        &imported,
        &TerminalBranchUpdate::new(TARGET, &expected),
        &|path| fixture.protected_metadata_fixture(path),
    )?;

    assert_eq!(fs::read_to_string(loose)?.trim_end(), checkpoint.as_str());
    assert_eq!(
        git(&fixture.worktree, &["symbolic-ref", "HEAD"])?,
        original_head
    );
    assert_eq!(
        fs::read(fixture.worktree_metadata().join("index"))?,
        original_index
    );
    if packed {
        let packed_refs = fs::read_to_string(common.join("packed-refs"))?;
        let packed_tip = format!("{old} {TARGET}");
        assert!(packed_refs.lines().any(|line| line == packed_tip));
    }
    Ok((branch_tip(&fixture)?, checkpoint.as_str().to_owned()))
}

#[tokio::test]
async fn terminal_branch_cas_refuses_a_stale_tip_despite_expected_packed_fallback()
-> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    git(&fixture.source, &["pack-refs", "--all", "--prune"])?;
    let (held, mut view, checkpoint, _) = prepare_checkpoint_objects(&fixture).await?;
    let expected = view.head().await?;
    let imported = view.import_loose_objects(&held, &checkpoint)?;
    let competing = git(
        &fixture.worktree,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.test",
            "commit-tree",
            "HEAD^{tree}",
            "-p",
            "HEAD",
            "-m",
            "competing terminal fixture",
        ],
    )?;
    let competing = std::str::from_utf8(competing.trim_ascii_end())?;
    assert_ne!(competing, checkpoint.as_str());
    assert_ne!(competing, expected.as_str());
    git(&fixture.worktree, &["update-ref", TARGET, competing])?;
    assert_eq!(branch_tip(&fixture)?, competing);

    let result = view.advance_terminal_branch(
        &held,
        &imported,
        &TerminalBranchUpdate::new(TARGET, &expected),
        &|path| fixture.protected_metadata_fixture(path),
    );

    assert_eq!(result, Err(TerminalBranchError::Conflict));
    assert_eq!(branch_tip(&fixture)?, competing);
    Ok(())
}

#[tokio::test]
async fn terminal_branch_cas_refuses_changed_head_at_the_same_oid() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let (held, mut view, checkpoint, _) = prepare_checkpoint_objects(&fixture).await?;
    let expected = view.head().await?;
    let imported = view.import_loose_objects(&held, &checkpoint)?;
    git(
        &fixture.worktree,
        &["symbolic-ref", "HEAD", "refs/heads/main"],
    )?;
    let current_head = git(&fixture.worktree, &["rev-parse", "HEAD"])?;
    assert_eq!(current_head.trim_ascii_end(), expected.as_str().as_bytes());

    let result = view.advance_terminal_branch(
        &held,
        &imported,
        &TerminalBranchUpdate::new(TARGET, &expected),
        &|path| fixture.protected_metadata_fixture(path),
    );

    assert_eq!(result, Err(TerminalBranchError::Conflict));
    assert_eq!(branch_tip(&fixture)?, expected.as_str());
    Ok(())
}

#[tokio::test]
async fn terminal_branch_cas_refuses_symbolic_loose_tip_without_packed_fallback()
-> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    git(&fixture.source, &["pack-refs", "--all", "--prune"])?;
    let (held, mut view, checkpoint, _) = prepare_checkpoint_objects(&fixture).await?;
    let expected = view.head().await?;
    let imported = view.import_loose_objects(&held, &checkpoint)?;
    git(
        &fixture.worktree,
        &["symbolic-ref", TARGET, "refs/heads/main"],
    )?;
    let destination = fixture.source.join(".git").join(TARGET);
    let symbolic = fs::read(&destination)?;
    assert_eq!(symbolic, b"ref: refs/heads/main\n");

    let result = view.advance_terminal_branch(
        &held,
        &imported,
        &TerminalBranchUpdate::new(TARGET, &expected),
        &|path| fixture.protected_metadata_fixture(path),
    );

    assert_eq!(result, Err(TerminalBranchError::Unavailable));
    assert_eq!(fs::read(destination)?, symbolic);
    Ok(())
}

fn branch_tip(fixture: &Fixture) -> anyhow::Result<String> {
    let output = git(&fixture.worktree, &["rev-parse", TARGET])?;
    Ok(std::str::from_utf8(output.trim_ascii_end())?.to_owned())
}
