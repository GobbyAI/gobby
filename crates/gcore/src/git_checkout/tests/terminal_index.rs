use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

use uuid::Uuid;

use super::{BTreeSet, File, Fixture, fs, git};
use crate::git_checkout::{
    CheckpointCommit, CheckpointView, HeldCheckoutGit, ImportedCheckpointObjects,
    TerminalBranchUpdate, TerminalIndexError, TerminalIndexOriginal, TerminalRecoveryPlan,
    TerminalRecoveryPreparation,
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

#[tokio::test]
async fn terminal_index_custody_rejects_a_different_head_at_the_same_tip() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let staged = stage_terminal_index(&fixture).await?;
    let published = staged.imported.checkpoint().as_str();
    git(
        &fixture.worktree,
        &["update-ref", "refs/heads/another", published],
    )?;
    git(
        &fixture.worktree,
        &["symbolic-ref", "HEAD", "refs/heads/another"],
    )?;
    assert_index_install_refused(&fixture, staged, TerminalIndexError::Conflict).await
}

#[tokio::test]
async fn terminal_index_custody_rejects_a_moved_published_branch() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let staged = stage_terminal_index(&fixture).await?;
    git(
        &fixture.worktree,
        &["update-ref", "refs/heads/feature", "HEAD^"],
    )?;
    assert_index_install_refused(&fixture, staged, TerminalIndexError::Conflict).await
}

#[tokio::test]
async fn terminal_index_custody_refuses_when_head_is_locked() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let staged = stage_terminal_index(&fixture).await?;
    let lock = fixture.worktree_metadata().join("HEAD.lock");
    fs::write(&lock, b"git checkout in progress\n")?;
    assert_index_install_refused(&fixture, staged, TerminalIndexError::Unavailable).await?;
    assert_eq!(fs::read(lock)?, b"git checkout in progress\n");
    Ok(())
}

#[tokio::test]
async fn terminal_index_custody_preserves_existing_index_permissions() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let path = fixture.worktree_metadata().join("index");
    let mode = 0o640;
    fs::set_permissions(&path, fs::Permissions::from_mode(mode))?;
    let mut staged = stage_terminal_index(&fixture).await?;
    let protected = |path: &std::path::Path| fixture.protected_metadata_fixture(path);

    let receipt = staged
        .view
        .install_terminal_index(&staged.held, staged.original, &staged.imported, &protected)
        .await?;
    let installed_mode = fs::metadata(&path)?.mode() & 0o777;
    staged
        .view
        .restore_terminal_index(&staged.held, &receipt, &protected)?;

    assert_eq!(installed_mode, mode, "installed index mode");
    assert_eq!(
        fs::metadata(&path)?.mode() & 0o777,
        mode,
        "restored index mode"
    );
    Ok(())
}

async fn assert_index_install_refused(
    fixture: &Fixture,
    mut staged: StagedIndex,
    expected: TerminalIndexError,
) -> anyhow::Result<()> {
    let path = fixture.worktree_metadata().join("index");
    let original = fs::read(&path)?;
    let inode = fs::metadata(&path)?.ino();
    let result = staged
        .view
        .install_terminal_index(&staged.held, staged.original, &staged.imported, &|path| {
            fixture.protected_metadata_fixture(path)
        })
        .await;
    let Err(error) = result else {
        anyhow::bail!("installed an index instead of refusing with {expected:?}");
    };
    assert_eq!(
        std::mem::discriminant(&error),
        std::mem::discriminant(&expected)
    );
    assert_eq!(fs::read(&path)?, original);
    assert_eq!(fs::metadata(&path)?.ino(), inode);
    Ok(())
}

#[tokio::test]
async fn terminal_recovery_prepare_reopens_without_mutating_git() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let own = fixture.worktree_metadata();
    let original_bytes = fs::read(own.join("index"))?;
    let head = fs::read(own.join("HEAD"))?;
    let staged = prepare_staged_index(&fixture).await?;
    let original = staged.original_tip.clone();
    let checkpoint = staged.imported.checkpoint().clone();
    let plan = recovery_plan(&original, &checkpoint);
    let protected = |path: &std::path::Path| fixture.protected_metadata_fixture(path);
    prepare_recovery(&fixture, &staged, &plan).await?;
    let candidate_bytes = staged.bytes.clone();
    drop(staged);

    let held = HeldCheckoutGit::open(&fixture.worktree, File::open(&fixture.worktree)?)?;
    held.reopen_terminal_recovery(&plan, &protected)?;
    let journal = own.join(".gobby-terminal-publication");
    assert_eq!(fs::metadata(&journal)?.mode() & 0o777, 0o700);
    assert_eq!(fs::read(journal.join("original-index"))?, original_bytes);
    assert_eq!(fs::read(journal.join("staged-index"))?, candidate_bytes);
    assert_eq!(fs::read(own.join("index"))?, original_bytes);
    assert_eq!(fs::read(own.join("HEAD"))?, head);
    let published = git(&fixture.worktree, &["rev-parse", "refs/heads/feature"])?;
    assert_eq!(published.trim_ascii_end(), original.as_str().as_bytes());
    Ok(())
}

#[tokio::test]
async fn terminal_recovery_prepare_keeps_original_absence() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let own = fixture.worktree_metadata();
    fs::remove_file(own.join("index"))?;
    let staged = prepare_staged_index(&fixture).await?;
    let plan = recovery_plan(&staged.original_tip, staged.imported.checkpoint());
    let protected = |path: &std::path::Path| fixture.protected_metadata_fixture(path);
    prepare_recovery(&fixture, &staged, &plan).await?;
    let held = HeldCheckoutGit::open(&fixture.worktree, File::open(&fixture.worktree)?)?;
    held.reopen_terminal_recovery(&plan, &protected)?;
    assert!(!own.join("index").try_exists()?);
    assert!(
        !own.join(".gobby-terminal-publication/original-index")
            .try_exists()?
    );
    Ok(())
}

#[tokio::test]
async fn terminal_recovery_prepare_protects_the_existing_record() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let staged = prepare_staged_index(&fixture).await?;
    let plan = recovery_plan(&staged.original_tip, staged.imported.checkpoint());
    let protected = |path: &std::path::Path| fixture.protected_metadata_fixture(path);
    prepare_recovery(&fixture, &staged, &plan).await?;
    let pending = fixture
        .worktree_metadata()
        .join(".gobby-terminal-publication/pending.json");
    let before = fs::read(&pending)?;
    let journal_inode = fs::metadata(&pending)?.ino();
    let other = TerminalRecoveryPlan {
        run_id: Uuid::from_u128(3),
        ..plan
    };

    let duplicate = prepare_recovery(&fixture, &staged, &other).await;
    assert!(matches!(duplicate, Err(TerminalIndexError::Conflict)));
    assert!(matches!(
        staged.held.reopen_terminal_recovery(&other, &protected),
        Err(TerminalIndexError::Conflict)
    ));
    staged.held.reopen_terminal_recovery(&plan, &protected)?;
    assert_eq!(fs::read(&pending)?, before);
    assert_eq!(fs::metadata(pending)?.ino(), journal_inode);
    Ok(())
}

#[tokio::test]
async fn terminal_recovery_prepare_refuses_an_identical_new_staged_inode() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let staged = prepare_staged_index(&fixture).await?;
    let plan = recovery_plan(&staged.original_tip, staged.imported.checkpoint());
    let protected = |path: &std::path::Path| fixture.protected_metadata_fixture(path);
    prepare_recovery(&fixture, &staged, &plan).await?;
    let journal = fixture
        .worktree_metadata()
        .join(".gobby-terminal-publication");
    let path = journal.join("staged-index");
    let original = File::open(&path)?;
    let replacement = tempfile::NamedTempFile::new_in(&journal)?;
    fs::write(replacement.path(), &staged.bytes)?;
    let replacement = replacement.persist(&path)?;

    assert_ne!(original.metadata()?.ino(), replacement.metadata()?.ino());
    let result = staged.held.reopen_terminal_recovery(&plan, &protected);
    assert!(matches!(result, Err(TerminalIndexError::Unavailable)));
    assert_eq!(fs::read(path)?, staged.bytes);
    assert!(journal.join("pending.json").try_exists()?);
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn terminal_recovery_acl_refuses_inherited_journal_access() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let staged = prepare_staged_index(&fixture).await?;
    let plan = recovery_plan(&staged.original_tip, staged.imported.checkpoint());
    let directory = fixture.worktree_metadata();
    add_recovery_acl(
        &directory,
        "everyone allow list,search,directory_inherit,file_inherit",
    )?;

    let result = prepare_recovery(&fixture, &staged, &plan).await;
    assert!(matches!(result, Err(TerminalIndexError::Unavailable)));
    assert!(
        !directory
            .join(".gobby-terminal-publication/pending.json")
            .try_exists()?
    );
    Ok(())
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn terminal_recovery_acl_refuses_manifest_access() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let staged = prepare_staged_index(&fixture).await?;
    let plan = recovery_plan(&staged.original_tip, staged.imported.checkpoint());
    let protected = |path: &std::path::Path| fixture.protected_metadata_fixture(path);
    prepare_recovery(&fixture, &staged, &plan).await?;
    let manifest = fixture
        .worktree_metadata()
        .join(".gobby-terminal-publication/pending.json");
    let bytes = fs::read(&manifest)?;
    add_recovery_acl(&manifest, "everyone allow read")?;

    let result = staged.held.reopen_terminal_recovery(&plan, &protected);
    assert!(matches!(result, Err(TerminalIndexError::Unavailable)));
    assert_eq!(fs::read(manifest)?, bytes);
    Ok(())
}

#[cfg(target_os = "macos")]
fn add_recovery_acl(path: &std::path::Path, rule: &str) -> anyhow::Result<()> {
    let output = std::process::Command::new("/bin/chmod")
        .args(["+a", rule])
        .arg(path)
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "chmod failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

async fn prepare_recovery_anchor(fixture: &Fixture) -> anyhow::Result<StagedIndex> {
    let staged = prepare_staged_index(fixture).await?;
    let plan = recovery_plan(&staged.original_tip, staged.imported.checkpoint());
    prepare_recovery(fixture, &staged, &plan).await?;
    staged.view.advance_terminal_branch(
        &staged.held,
        &staged.imported,
        &TerminalBranchUpdate::new(plan.reference, plan.original),
        &|path| fixture.protected_metadata_fixture(path),
    )?;
    Ok(staged)
}

#[tokio::test]
async fn terminal_recovery_anchor_reopens_private_link() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let own = fixture.worktree_metadata();
    let original_index = fs::read(own.join("index"))?;
    let staged = prepare_recovery_anchor(&fixture).await?;
    let journal = own.join(".gobby-terminal-publication");
    let alias = journal.join("publish-index");
    fs::hard_link(journal.join("staged-index"), &alias)?;

    let held = HeldCheckoutGit::open(&fixture.worktree, File::open(&fixture.worktree)?)?;
    let plan = recovery_plan(&staged.original_tip, staged.imported.checkpoint());
    held.reopen_terminal_recovery(&plan, &|path| fixture.protected_metadata_fixture(path))?;

    assert_eq!(fs::read(&alias)?, staged.bytes);
    assert_eq!(fs::read(own.join("index"))?, original_index);
    Ok(())
}

#[tokio::test]
async fn terminal_recovery_anchor_reopens_live_index() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let own = fixture.worktree_metadata();
    let staged = prepare_recovery_anchor(&fixture).await?;
    let journal = own.join(".gobby-terminal-publication");
    let anchor = journal.join("staged-index");
    let alias = journal.join("publish-index");
    let index = own.join("index");
    fs::hard_link(&anchor, &alias)?;
    fs::rename(&alias, &index)?;

    let held = HeldCheckoutGit::open(&fixture.worktree, File::open(&fixture.worktree)?)?;
    let plan = recovery_plan(&staged.original_tip, staged.imported.checkpoint());
    held.reopen_terminal_recovery(&plan, &|path| fixture.protected_metadata_fixture(path))?;

    assert_eq!(fs::read(&index)?, staged.bytes);
    assert_eq!(fs::metadata(&anchor)?.ino(), fs::metadata(&index)?.ino());
    assert!(!alias.exists());
    Ok(())
}

#[tokio::test]
async fn terminal_recovery_anchor_refuses_unexplained_link() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let own = fixture.worktree_metadata();
    let original_index = fs::read(own.join("index"))?;
    let staged = prepare_recovery_anchor(&fixture).await?;
    let journal = own.join(".gobby-terminal-publication");
    let unknown = journal.join("unexpected-link");
    fs::hard_link(journal.join("staged-index"), &unknown)?;
    let pending = fs::read(journal.join("pending.json"))?;

    let held = HeldCheckoutGit::open(&fixture.worktree, File::open(&fixture.worktree)?)?;
    let plan = recovery_plan(&staged.original_tip, staged.imported.checkpoint());
    let result =
        held.reopen_terminal_recovery(&plan, &|path| fixture.protected_metadata_fixture(path));

    assert!(matches!(result, Err(TerminalIndexError::Unavailable)));
    assert_eq!(fs::read(&unknown)?, staged.bytes);
    assert_eq!(fs::read(journal.join("pending.json"))?, pending);
    assert_eq!(fs::read(own.join("index"))?, original_index);
    Ok(())
}

async fn prepare_recovery(
    fixture: &Fixture,
    staged: &StagedIndex,
    plan: &TerminalRecoveryPlan<'_>,
) -> Result<TerminalRecoveryPreparation, TerminalIndexError> {
    staged
        .view
        .prepare_terminal_recovery(
            &staged.held,
            &staged.original,
            &staged.imported,
            plan,
            &|path| fixture.protected_metadata_fixture(path),
        )
        .await
}

fn recovery_plan<'a>(
    original: &'a CheckpointCommit,
    checkpoint: &'a CheckpointCommit,
) -> TerminalRecoveryPlan<'a> {
    TerminalRecoveryPlan {
        run_id: Uuid::from_u128(1),
        worktree_id: Uuid::from_u128(2),
        reference: "refs/heads/feature",
        original,
        checkpoint,
    }
}

struct StagedIndex {
    held: HeldCheckoutGit,
    view: CheckpointView,
    original_tip: CheckpointCommit,
    original: TerminalIndexOriginal,
    imported: ImportedCheckpointObjects,
    bytes: Vec<u8>,
}

async fn stage_terminal_index(fixture: &Fixture) -> anyhow::Result<StagedIndex> {
    let staged = prepare_staged_index(fixture).await?;
    staged.view.advance_terminal_branch(
        &staged.held,
        &staged.imported,
        &TerminalBranchUpdate::new("refs/heads/feature", &staged.original_tip),
        &|path| fixture.protected_metadata_fixture(path),
    )?;
    Ok(staged)
}

async fn prepare_staged_index(fixture: &Fixture) -> anyhow::Result<StagedIndex> {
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
    Ok(StagedIndex {
        held,
        view,
        original_tip: expected,
        original,
        imported,
        bytes,
    })
}
