use std::os::unix::fs::MetadataExt as _;

use super::{BTreeSet, File, Fixture, fs, git};
use crate::git_checkout::{
    CheckpointCommit, CheckpointView, HeldCheckoutGit, ImportedCheckpointObjects,
    TerminalBranchUpdate, TerminalIndexError, TerminalIndexOriginal,
};

#[tokio::test]
async fn terminal_index_reconcile_restores_the_exact_original() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let path = fixture.worktree_metadata().join("index");
    let original = fs::read(&path)?;
    let observed = install_and_restore(&fixture).await?;
    assert_eq!(observed.as_deref(), Some(original.as_slice()));
    Ok(())
}

#[tokio::test]
async fn terminal_index_reconcile_restores_original_absence() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    fs::remove_file(fixture.worktree_metadata().join("index"))?;
    let observed = install_and_restore(&fixture).await?;
    assert!(observed.is_none());
    Ok(())
}

async fn install_and_restore(fixture: &Fixture) -> anyhow::Result<Option<Vec<u8>>> {
    let mut staged = stage_terminal_index(fixture).await?;
    let protected = |path: &std::path::Path| fixture.protected_metadata_fixture(path);
    let path = fixture.worktree_metadata().join("index");
    let receipt = staged
        .view
        .install_terminal_index(&staged.held, staged.original, &staged.imported, &protected)
        .await?;
    assert_eq!(fs::read(&path)?, staged.bytes);
    assert!(
        git(
            &fixture.worktree,
            &["--no-optional-locks", "status", "--porcelain"]
        )?
        .is_empty()
    );

    staged
        .view
        .restore_terminal_index(&staged.held, &receipt, &protected)?;

    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[tokio::test]
async fn terminal_index_reconcile_refuses_a_byte_identical_replacement() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let mut staged = stage_terminal_index(&fixture).await?;
    let directory = fixture.worktree_metadata();
    let path = directory.join("index");
    let replacement = tempfile::NamedTempFile::new_in(&directory)?;
    let original = fs::read(&path)?;
    fs::write(replacement.path(), &original)?;
    let replaced_file = replacement.persist(&path)?;
    let replacement_inode = replaced_file.metadata()?.ino();

    let result = staged
        .view
        .install_terminal_index(&staged.held, staged.original, &staged.imported, &|path| {
            fixture.protected_metadata_fixture(path)
        })
        .await;

    assert!(
        matches!(result, Err(TerminalIndexError::Conflict)),
        "{result:?}"
    );
    assert_eq!(fs::read(&path)?, original);
    assert_eq!(fs::metadata(path)?.ino(), replacement_inode);
    Ok(())
}

#[tokio::test]
async fn terminal_index_reconcile_preserves_an_intervening_update_on_restore() -> anyhow::Result<()>
{
    let fixture = Fixture::new()?;
    let mut staged = stage_terminal_index(&fixture).await?;
    let protected = |path: &std::path::Path| fixture.protected_metadata_fixture(path);
    let path = fixture.worktree_metadata().join("index");
    let receipt = staged
        .view
        .install_terminal_index(&staged.held, staged.original, &staged.imported, &protected)
        .await?;
    fs::write(
        fixture.worktree.join("intervening.txt"),
        "intervening change\n",
    )?;
    git(&fixture.worktree, &["add", "--", "intervening.txt"])?;
    let intervening = fs::read(&path)?;
    assert_ne!(intervening, staged.bytes);

    let result = staged
        .view
        .restore_terminal_index(&staged.held, &receipt, &protected);

    assert!(
        matches!(result, Err(TerminalIndexError::Conflict)),
        "{result:?}"
    );
    assert_eq!(fs::read(path)?, intervening);
    Ok(())
}

struct StagedIndex {
    held: HeldCheckoutGit,
    view: CheckpointView,
    original: TerminalIndexOriginal,
    imported: ImportedCheckpointObjects,
    bytes: Vec<u8>,
}

async fn stage_terminal_index(fixture: &Fixture) -> anyhow::Result<StagedIndex> {
    let root = &fixture.worktree;
    let held = HeldCheckoutGit::open(root, File::open(root)?)?;
    let mut view = CheckpointView::open(&held).await?;
    let expected: CheckpointCommit = view.head().await?;
    let protected = |path: &std::path::Path| fixture.protected_metadata_fixture(path);
    let original = view.capture_terminal_index(&held, &expected, &protected)?;
    fs::write(root.join("tracked.txt"), "reconciled checkpoint content\n")?;
    view.stage_admitted(&expected, &BTreeSet::from(["tracked.txt".to_owned()]))
        .await?;
    let tree = view.write_tree().await?;
    let checkpoint = view
        .commit_terminal_tree(&tree, &expected, "index fixture")
        .await?;
    let imported = view.import_loose_objects(&held, &checkpoint)?;
    let bytes = fs::read(view.private_git_dir().join("index"))?;
    view.advance_terminal_branch(
        &held,
        &imported,
        &TerminalBranchUpdate::new("refs/heads/feature", &expected),
        &protected,
    )?;
    Ok(StagedIndex {
        held,
        view,
        original,
        imported,
        bytes,
    })
}
