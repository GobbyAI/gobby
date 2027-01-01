use super::{
    AheadBehind, Checkout, CheckpointCommit, CheckpointRef, CheckpointRefError, CheckpointView,
    HeldCheckoutGit, ObjectImportFailure, Unavailable,
};
use std::collections::BTreeSet;
use std::fs::{self, File, FileTimes};
use std::io::{ErrorKind, Read as _};
use std::num::NonZeroU64;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, SystemTime};
use uuid::Uuid;

#[path = "tests/terminal_branch.rs"]
mod terminal_branch;
#[path = "tests/terminal_index.rs"]
mod terminal_index;

#[tokio::test]
async fn checkpoint_refs_find_authoritative_maximum_and_create_only() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.worktree;
    let (held, mut view, checkpoint, _) = prepare_checkpoint_objects(&fixture).await?;
    let imported = view.import_loose_objects(&held, &checkpoint)?;
    let task = Uuid::new_v4();
    let other_task = Uuid::new_v4();
    let prefix = format!("refs/gobby/ckpt/{task}");
    let original_head = git(root, &["rev-parse", "HEAD"])?;
    let original_index = fs::read(fixture.worktree_metadata().join("index"))?;
    let protected = |path: &Path| fixture.protected_metadata_fixture(path);
    git(root, &["update-ref", &format!("{prefix}/9"), "HEAD"])?;
    git(root, &["pack-refs", "--all"])?;
    for name in [
        format!("{prefix}/2"),
        format!("{prefix}/not-a-number"),
        format!("{prefix}/700/nested"),
        format!("refs/gobby/ckpt/{other_task}/800"),
    ] {
        git(root, &["update-ref", &name, "HEAD"])?;
    }
    let sequence = NonZeroU64::new(10).expect("positive fixture sequence");
    let reference = CheckpointRef::new(task, sequence);
    assert_eq!(reference.as_str(), format!("{prefix}/10"));
    assert!(git(root, &["show-ref", "--verify", reference.as_str()]).is_err());

    let highest = view
        .highest_checkpoint_sequence(&held, task, &protected)
        .map_err(|_| anyhow::anyhow!("read the highest authoritative checkpoint suffix"))?;
    assert_eq!(highest, 9);
    view.create_checkpoint_ref(&held, &imported, &reference, &protected)?;
    assert_eq!(
        git(root, &["rev-parse", reference.as_str()])?.trim_ascii_end(),
        checkpoint.as_str().as_bytes()
    );
    assert_eq!(
        view.highest_checkpoint_sequence(&held, task, &protected)?,
        10
    );
    assert_eq!(git(root, &["rev-parse", "HEAD"])?, original_head);
    assert_eq!(
        fs::read(fixture.worktree_metadata().join("index"))?,
        original_index
    );
    Ok(())
}

#[tokio::test]
async fn checkpoint_refs_refuse_a_competing_packed_ref() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.worktree;
    let (held, mut view, checkpoint, _) = prepare_checkpoint_objects(&fixture).await?;
    let imported = view.import_loose_objects(&held, &checkpoint)?;
    let reference = CheckpointRef::new(Uuid::new_v4(), NonZeroU64::MIN);
    assert!(git(root, &["show-ref", "--verify", reference.as_str()]).is_err());
    git(root, &["update-ref", reference.as_str(), "HEAD"])?;
    git(root, &["pack-refs", "--all"])?;
    let packed = fixture.source.join(".git/packed-refs");
    let original = fs::read(&packed)?;
    let competing = git(root, &["rev-parse", reference.as_str()])?;
    let protected = |path: &Path| fixture.protected_metadata_fixture(path);

    assert_eq!(
        view.create_checkpoint_ref(&held, &imported, &reference, &protected),
        Err(CheckpointRefError::Conflict)
    );
    assert_eq!(git(root, &["rev-parse", reference.as_str()])?, competing);
    assert_eq!(fs::read(packed)?, original);
    assert!(
        !fixture
            .source
            .join(".git")
            .join(reference.as_str())
            .exists()
    );
    Ok(())
}

#[tokio::test]
async fn checkpoint_refs_refuse_an_existing_ref_to_the_same_object() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.worktree;
    let (held, mut view, checkpoint, _) = prepare_checkpoint_objects(&fixture).await?;
    let imported = view.import_loose_objects(&held, &checkpoint)?;
    let task = Uuid::new_v4();
    let reference = CheckpointRef::new(task, NonZeroU64::MIN);
    let protected = |path: &Path| fixture.protected_metadata_fixture(path);
    assert_eq!(
        view.highest_checkpoint_sequence(&held, task, &protected)?,
        0
    );
    git(
        root,
        &["update-ref", reference.as_str(), checkpoint.as_str()],
    )?;
    let actual = fixture.source.join(".git").join(reference.as_str());
    let identity = fs::metadata(&actual)?.ino();

    assert_eq!(
        view.create_checkpoint_ref(&held, &imported, &reference, &protected),
        Err(CheckpointRefError::Conflict)
    );
    assert_eq!(fs::metadata(actual)?.ino(), identity);
    assert_eq!(
        git(root, &["rev-parse", reference.as_str()])?.trim_ascii_end(),
        checkpoint.as_str().as_bytes()
    );
    Ok(())
}

#[tokio::test]
async fn checkpoint_refs_refuse_a_symbolic_destination_without_dereferencing() -> anyhow::Result<()>
{
    let fixture = Fixture::new()?;
    let root = &fixture.worktree;
    let (held, mut view, checkpoint, _) = prepare_checkpoint_objects(&fixture).await?;
    let imported = view.import_loose_objects(&held, &checkpoint)?;
    let reference = CheckpointRef::new(Uuid::new_v4(), NonZeroU64::MIN);
    let target = "refs/heads/unborn-checkpoint-fixture";
    git(root, &["symbolic-ref", reference.as_str(), target])?;
    let protected = |path: &Path| fixture.protected_metadata_fixture(path);

    assert_eq!(
        view.create_checkpoint_ref(&held, &imported, &reference, &protected),
        Err(CheckpointRefError::Conflict)
    );
    assert_eq!(
        git(root, &["symbolic-ref", reference.as_str()])?.trim_ascii_end(),
        target.as_bytes()
    );
    assert!(git(root, &["show-ref", "--verify", target]).is_err());
    Ok(())
}

#[tokio::test]
async fn checkpoint_refs_refuse_a_redirected_or_unprotected_namespace() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.worktree;
    let (held, mut view, checkpoint, _) = prepare_checkpoint_objects(&fixture).await?;
    let imported = view.import_loose_objects(&held, &checkpoint)?;
    let reference = CheckpointRef::new(Uuid::new_v4(), NonZeroU64::MIN);

    assert_eq!(
        view.create_checkpoint_ref(&held, &imported, &reference, &|_| false),
        Err(CheckpointRefError::Unavailable)
    );
    assert!(git(root, &["show-ref", "--verify", reference.as_str()]).is_err());
    let redirected = fixture.home.join("other-refs");
    fs::create_dir(&redirected)?;
    std::os::unix::fs::symlink(&redirected, fixture.source.join(".git/refs/gobby"))?;
    let protected = |path: &Path| fixture.protected_metadata_fixture(path);
    assert_eq!(
        view.create_checkpoint_ref(&held, &imported, &reference, &protected),
        Err(CheckpointRefError::Unavailable)
    );
    assert_eq!(fs::read_dir(redirected)?.count(), 0);
    Ok(())
}

#[tokio::test]
async fn checkpoint_refs_refuse_changed_imported_objects() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.worktree;
    let (held, mut view, checkpoint, paths) = prepare_checkpoint_objects(&fixture).await?;
    let mut imported = view.import_loose_objects(&held, &checkpoint)?;
    let reference = CheckpointRef::new(Uuid::new_v4(), NonZeroU64::MIN);
    let changed = fixture.source.join(".git/objects").join(&paths[0]);
    fs::set_permissions(&changed, fs::Permissions::from_mode(0o600))?;
    fs::write(changed, b"fixture bytes changed after import")?;
    assert!(imported.still_names_store(&held));
    let protected = |path: &Path| fixture.protected_metadata_fixture(path);

    assert_eq!(
        view.create_checkpoint_ref(&held, &imported, &reference, &protected),
        Err(CheckpointRefError::Unavailable)
    );
    assert!(git(root, &["show-ref", "--verify", reference.as_str()]).is_err());

    // Give the fixture current metadata so the next refusal depends on byte verification.
    imported.resample_fixture_witnesses()?;
    assert_eq!(
        view.create_checkpoint_ref(&held, &imported, &reference, &protected),
        Err(CheckpointRefError::Unavailable)
    );
    assert!(git(root, &["show-ref", "--verify", reference.as_str()]).is_err());
    Ok(())
}

#[tokio::test]
async fn checkpoint_object_import_inserts_private_objects_without_changing_refs_or_index()
-> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.worktree;
    let original_head = git(root, &["rev-parse", "HEAD"])?;
    let original_refs = git(root, &["for-each-ref"])?;
    let original_index = fs::read(fixture.worktree_metadata().join("index"))?;
    let (held, mut view, checkpoint, paths) = prepare_checkpoint_objects(&fixture).await?;
    assert!(git(root, &["cat-file", "-e", checkpoint.as_str()]).is_err());

    let imported = view
        .import_loose_objects(&held, &checkpoint)
        .map_err(|error| anyhow::anyhow!("import the prepared private objects: {error}"))?;
    assert_eq!(imported.checkpoint(), &checkpoint);
    assert_eq!(imported.inserted(), paths.len());
    assert_eq!(imported.verified_existing(), 0);
    assert!(imported.still_names_store(&held));
    assert_eq!(
        git(
            root,
            &["show", &format!("{}:tracked.txt", checkpoint.as_str())]
        )?,
        b"checkpoint import contents\n"
    );
    assert_eq!(git(root, &["rev-parse", "HEAD"])?, original_head);
    assert_eq!(git(root, &["for-each-ref"])?, original_refs);
    assert_eq!(
        fs::read(fixture.worktree_metadata().join("index"))?,
        original_index
    );
    assert!(!fixture.source.join(".git/objects/info/alternates").exists());
    Ok(())
}

#[tokio::test]
async fn checkpoint_object_import_keeps_a_matching_collision() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let (held, mut view, checkpoint, paths) = prepare_checkpoint_objects(&fixture).await?;
    let existing = fixture.source.join(".git/objects").join(&paths[0]);
    fs::create_dir_all(existing.parent().expect("loose object fanout"))?;
    let original = fs::read(view.private_git_dir().join("objects").join(&paths[0]))?;
    fs::write(&existing, &original)?;
    let inode = fs::metadata(&existing)?.ino();

    let imported = view
        .import_loose_objects(&held, &checkpoint)
        .map_err(|error| anyhow::anyhow!("accept an existing matching object: {error}"))?;
    assert_eq!(imported.inserted(), paths.len() - 1);
    assert_eq!(imported.verified_existing(), 1);
    assert_eq!(fs::metadata(&existing)?.ino(), inode);
    assert_eq!(fs::read(existing)?, original);
    Ok(())
}

#[tokio::test]
async fn checkpoint_object_import_reports_mismatch_and_retries_partial_insertion()
-> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let (held, mut view, checkpoint, paths) = prepare_checkpoint_objects(&fixture).await?;
    let authoritative = fixture.source.join(".git/objects");
    let private = view.private_git_dir().join("objects");
    let (last, earlier) = paths.split_last().expect("prepared loose objects");
    let collision = authoritative.join(last);
    fs::create_dir_all(collision.parent().expect("loose object fanout"))?;
    let other_object = fs::read(private.join(&earlier[0]))?;
    fs::write(&collision, &other_object)?;

    let error = view
        .import_loose_objects(&held, &checkpoint)
        .expect_err("an object at the wrong name must be refused");
    assert_eq!(error.failure, ObjectImportFailure::Collision);
    assert_eq!(error.inserted, earlier.len());
    assert_eq!(fs::read(&collision)?, other_object);
    for relative in earlier {
        assert_eq!(
            fs::read(authoritative.join(relative))?,
            fs::read(private.join(relative))?
        );
    }

    fs::remove_file(&collision)?;
    let imported = view.import_loose_objects(&held, &checkpoint)?;
    assert_eq!(imported.checkpoint(), &checkpoint);
    assert_eq!(imported.inserted(), 1);
    assert_eq!(imported.verified_existing(), earlier.len());
    git(&fixture.worktree, &["cat-file", "-e", checkpoint.as_str()])?;
    Ok(())
}

#[tokio::test]
async fn checkpoint_object_import_refuses_replaced_authoritative_store() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let (held, mut view, checkpoint, paths) = prepare_checkpoint_objects(&fixture).await?;
    let authoritative = fixture.source.join(".git/objects");
    let moved = fixture.source.join(".git/old-objects");
    fs::rename(&authoritative, &moved)?;
    fs::create_dir(&authoritative)?;

    let error = view
        .import_loose_objects(&held, &checkpoint)
        .expect_err("the object store must still be held");
    assert_eq!(error.failure, ObjectImportFailure::Unavailable);
    assert_eq!(error.inserted, 0);
    for path in paths {
        assert!(!authoritative.join(&path).exists());
        assert!(!moved.join(path).exists());
    }
    Ok(())
}

#[tokio::test]
async fn checkpoint_object_import_refuses_truncated_compression() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let (held, mut view, checkpoint, paths) = prepare_checkpoint_objects(&fixture).await?;
    let first = view.private_git_dir().join("objects").join(&paths[0]);
    let length = fs::metadata(&first)?.len();
    assert!(length > 1);
    fs::set_permissions(&first, fs::Permissions::from_mode(0o600))?;
    File::options()
        .write(true)
        .open(first)?
        .set_len(length - 1)?;

    let error = view
        .import_loose_objects(&held, &checkpoint)
        .expect_err("a truncated zlib stream must not be published");
    assert_eq!(error.failure, ObjectImportFailure::Unavailable);
    assert_eq!(error.inserted, 0);
    for path in paths {
        assert!(!fixture.source.join(".git/objects").join(path).exists());
    }
    Ok(())
}

#[tokio::test]
async fn checkpoint_object_import_preserves_sha256_object_format() -> anyhow::Result<()> {
    let fixture = Fixture::with_object_format("sha256")?;
    let (held, mut view, checkpoint, paths) = prepare_checkpoint_objects(&fixture).await?;
    assert_eq!(checkpoint.as_str().len(), 64);
    let receipt = view.import_loose_objects(&held, &checkpoint)?;
    assert_eq!(receipt.inserted(), paths.len());
    assert_eq!(
        git(&fixture.worktree, &["cat-file", "-t", checkpoint.as_str()])?,
        b"commit\n"
    );
    Ok(())
}

async fn prepare_checkpoint_objects(
    fixture: &Fixture,
) -> anyhow::Result<(
    HeldCheckoutGit,
    CheckpointView,
    CheckpointCommit,
    Vec<PathBuf>,
)> {
    let root = &fixture.worktree;
    let held = HeldCheckoutGit::open(root, File::open(root)?)?;
    fs::write(root.join("tracked.txt"), "checkpoint import contents\n")?;
    let mut view = CheckpointView::open(&held).await?;
    view.stage_tracked().await?;
    let tree = view.write_tree().await?;
    let parent = view.head().await?;
    let checkpoint = view
        .commit_tree(&tree, &parent, "object import fixture")
        .await?;
    let blob = git(
        view.private_git_dir(),
        &["rev-parse", &format!("{}:tracked.txt", tree.as_str())],
    )?;
    let blob = std::str::from_utf8(blob.trim_ascii_end())?;
    let mut paths = Vec::new();
    for oid in [checkpoint.as_str(), tree.as_str(), blob] {
        let (fanout, name) = oid.split_at(2);
        let path = Path::new(fanout).join(name);
        assert!(view.private_git_dir().join("objects").join(&path).is_file());
        paths.push(path);
    }
    paths.sort();
    Ok((held, view, checkpoint, paths))
}

#[tokio::test]
async fn checkpoint_view_keeps_the_index_and_new_objects_private() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.worktree;
    let held = HeldCheckoutGit::open(root, File::open(root)?)?;
    let original_index = git(root, &["ls-files", "--stage", "-z"])?;
    let original_head = git(root, &["rev-parse", "HEAD"])?;
    fs::write(root.join("tracked.txt"), "checkpoint contents\n")?;
    fs::write(root.join("untracked.txt"), "leave untracked\n")?;
    let before = git(root, &["status", "--porcelain=v1", "-z"])?;

    let mut view = CheckpointView::open(&held)
        .await
        .map_err(|_| anyhow::anyhow!("open the private checkpoint view"))?;
    assert_eq!(view.status().await?, before);
    let parent = view.head().await?;
    assert_eq!(parent.as_str().as_bytes(), original_head.trim_ascii_end());
    let old_tree = view.write_tree().await?;
    view.stage_tracked().await?;
    assert_eq!(view.status().await?, b"M  tracked.txt\0?? untracked.txt\0");
    let new_tree = view.write_tree().await?;
    assert_ne!(new_tree, old_tree);
    let checkpoint = view
        .commit_tree(&new_tree, &parent, "local checkpoint")
        .await?;
    assert_ne!(checkpoint, parent);

    assert_eq!(git(root, &["ls-files", "--stage", "-z"])?, original_index);
    assert_eq!(git(root, &["rev-parse", "HEAD"])?, original_head);
    assert_eq!(git(root, &["status", "--porcelain=v1", "-z"])?, before);
    assert!(git(root, &["cat-file", "-e", new_tree.as_str()]).is_err());
    assert!(git(root, &["cat-file", "-e", checkpoint.as_str()]).is_err());
    Ok(())
}

#[tokio::test]
async fn checkpoint_view_carries_autocrlf_for_staging() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.worktree;
    git(root, &["config", "core.autocrlf", "input"])?;
    fs::write(fixture.source.join("tracked.txt"), "changed\r\n")?;
    git(&fixture.source, &["add", "--", "tracked.txt"])?;
    assert_eq!(
        git(&fixture.source, &["show", ":tracked.txt"])?,
        b"changed\n"
    );
    let expected = git(&fixture.source, &["write-tree"])?;
    fs::write(root.join("tracked.txt"), "changed\r\n")?;

    let held = HeldCheckoutGit::open(root, File::open(root)?)?;
    let mut view = CheckpointView::open(&held).await?;
    view.stage_tracked().await?;
    assert_eq!(
        view.write_tree().await?.as_str().as_bytes(),
        expected.trim_ascii_end(),
        "honor CRLF normalization when creating the staged tree"
    );
    Ok(())
}

#[tokio::test]
async fn checkpoint_view_carries_trustctime_with_the_preserved_index_mtime() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.worktree;
    git(root, &["config", "core.trustctime", "false"])?;
    let query = &["config", "--type=bool", "--get", "core.trustctime"];
    assert_eq!(git(root, query)?, b"false\n");
    let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
    let original_index = fixture.worktree_metadata().join("index");
    File::open(&original_index)?.set_times(FileTimes::new().set_modified(modified))?;

    let held = HeldCheckoutGit::open(root, File::open(root)?)?;
    let view = CheckpointView::open(&held).await?;
    let git_dir = view.private_git_dir();
    assert_eq!(fs::metadata(git_dir.join("index"))?.modified()?, modified);
    assert_eq!(
        git(git_dir, query)
            .map_err(|_| anyhow::anyhow!("carry core.trustctime into private Git config"))?,
        b"false\n"
    );
    Ok(())
}

#[tokio::test]
async fn checkpoint_view_carries_untracked_status_policy() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.worktree;
    fs::create_dir(root.join("nested"))?;
    fs::write(root.join("nested/new.txt"), "new\n")?;
    for (policy, expected) in [
        ("all", b"?? nested/new.txt\0".as_slice()),
        ("no", b"".as_slice()),
    ] {
        git(root, &["config", "status.showUntrackedFiles", policy])?;
        assert_eq!(git(root, &["status", "--porcelain=v1", "-z"])?, expected);

        let held = HeldCheckoutGit::open(root, File::open(root)?)?;
        let view = CheckpointView::open(&held).await?;
        assert_eq!(
            view.status().await?,
            expected,
            "honor {policy} untracked policy"
        );
    }
    Ok(())
}

#[tokio::test]
async fn checkpoint_view_terminal_status_includes_untracked_leaves_and_rename() -> anyhow::Result<()>
{
    let fixture = Fixture::new()?;
    let root = &fixture.worktree;
    git(root, &["config", "status.showUntrackedFiles", "no"])?;
    git(root, &["mv", "--", "tracked.txt", "moved.txt"])?;
    fs::create_dir(root.join("nested"))?;
    fs::write(root.join("nested/new.txt"), "new\n")?;
    let expected = b"R  moved.txt\0tracked.txt\0?? nested/new.txt\0";
    assert_eq!(
        git(
            root,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"]
        )?,
        expected
    );

    let held = HeldCheckoutGit::open(root, File::open(root)?)?;
    let view = CheckpointView::open(&held).await?;
    assert_eq!(
        view.status_all()
            .await
            .map_err(|_| anyhow::anyhow!("read terminal status"))?,
        expected
    );
    Ok(())
}

#[tokio::test]
async fn checkpoint_view_monitor_commit_uses_configured_identity() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.worktree;
    git(root, &["config", "user.name", "Checkpoint Fixture"])?;
    git(root, &["config", "user.email", "fixture@example.invalid"])?;
    git(
        root,
        &["config", "committer.email", "committer@example.invalid"],
    )?;
    let held = HeldCheckoutGit::open(root, File::open(root)?)?;
    let mut view = CheckpointView::open(&held).await?;
    let parent = view.head().await?;
    let tree = view.write_tree().await?;
    let commit = view
        .commit_tree(&tree, &parent, "monitor checkpoint")
        .await?;
    let raw = git(
        view.private_git_dir(),
        &["cat-file", "commit", commit.as_str()],
    )?;
    let raw = std::str::from_utf8(&raw)?;
    assert!(
        raw.lines()
            .any(|line| line.starts_with("author Checkpoint Fixture <fixture@example.invalid> "))
    );
    assert!(
        raw.lines()
            .any(|line| line
                .starts_with("committer Checkpoint Fixture <committer@example.invalid> "))
    );
    let terminal = view
        .commit_terminal_tree(&tree, &parent, "terminal checkpoint")
        .await?;
    let raw = git(
        view.private_git_dir(),
        &["cat-file", "commit", terminal.as_str()],
    )?;
    let raw = std::str::from_utf8(&raw)?;
    for role in ["author", "committer"] {
        let expected = format!("{role} Gobby Coordinator <gobby-coordinator@localhost> ");
        assert!(raw.lines().any(|line| line.starts_with(&expected)));
    }
    Ok(())
}

#[tokio::test]
async fn checkpoint_view_stages_admitted_literals_from_head() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.worktree;
    fs::write(root.join("tracked.txt"), "staged only\n")?;
    git(root, &["add", "--", "tracked.txt"])?;
    fs::write(root.join("tracked.txt"), "one\n")?;
    fs::write(root.join("new[1].txt"), "admitted\n")?;
    fs::write(root.join("new1.txt"), "outside the admitted set\n")?;
    let original_index = git(root, &["ls-files", "--stage", "-z"])?;

    let held = HeldCheckoutGit::open(root, File::open(root)?)?;
    let mut view = CheckpointView::open(&held).await?;
    let parent = view.head().await?;
    let admitted = BTreeSet::from(["new[1].txt".to_owned()]);
    view.stage_admitted(&parent, &admitted)
        .await
        .map_err(|_| anyhow::anyhow!("stage admitted literal paths from HEAD"))?;
    assert_eq!(view.status().await?, b"A  new[1].txt\0?? new1.txt\0");
    assert_eq!(git(root, &["ls-files", "--stage", "-z"])?, original_index);
    Ok(())
}

#[tokio::test]
async fn checkpoint_view_refuses_a_replaced_checkout_marker() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let root = &fixture.worktree;
    let held = HeldCheckoutGit::open(root, File::open(root)?)?;
    let view = CheckpointView::open(&held)
        .await
        .map_err(|_| anyhow::anyhow!("open the private view before replacing the marker"))?;
    let marker = root.join(".git");
    let bytes = fs::read(&marker)?;
    fs::rename(&marker, root.join("old-marker"))?;
    fs::write(marker, bytes)?;

    assert!(view.status().await.is_err());
    Ok(())
}

/// A source checkout on `main` with one commit and `origin/main`, and a linked worktree on
/// `feature` made from it.
struct Fixture {
    _temp: tempfile::TempDir,
    home: PathBuf,
    source: PathBuf,
    worktree: PathBuf,
}

impl Fixture {
    fn new() -> anyhow::Result<Self> {
        Self::with_object_format("sha1")
    }

    fn with_object_format(format: &str) -> anyhow::Result<Self> {
        let temp = tempfile::tempdir()?;
        let home = temp.path().canonicalize()?;
        let source = home.join("source");
        let worktree = home.join("worktree");
        fs::create_dir(&source)?;
        git(
            &source,
            &[
                "init",
                "--quiet",
                "--initial-branch=main",
                &format!("--object-format={format}"),
            ],
        )?;
        fs::write(source.join("tracked.txt"), "one\n")?;
        git(&source, &["add", "tracked.txt"])?;
        commit(&source, "first")?;
        git(&source, &["update-ref", "refs/remotes/origin/main", "HEAD"])?;
        let path = worktree.to_str().expect("utf-8 fixture path");
        git(
            &source,
            &["worktree", "add", "--quiet", "-b", "feature", path],
        )?;
        Ok(Self {
            _temp: temp,
            home,
            source,
            worktree,
        })
    }

    /// The linked worktree's metadata directory in the source's common directory.
    fn worktree_metadata(&self) -> PathBuf {
        self.source.join(".git/worktrees/worktree")
    }

    fn protected_metadata_fixture(&self, path: &Path) -> bool {
        self.home.starts_with(path) || path.starts_with(&self.home)
    }
}

fn git(root: &Path, args: &[&str]) -> anyhow::Result<Vec<u8>> {
    git_with_home(root, args, None)
}

fn git_with_home(root: &Path, args: &[&str], home: Option<&Path>) -> anyhow::Result<Vec<u8>> {
    let mut git = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.as_encoded_bytes().starts_with(b"GIT_") {
            git.env_remove(name);
        }
    }
    if let Some(home) = home {
        git.env("HOME", home);
    }
    let output = git
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()?;
    anyhow::ensure!(
        output.status.success(),
        "fixture git {args:?} exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    Ok(output.stdout)
}

fn commit(root: &Path, message: &str) -> anyhow::Result<()> {
    git(
        root,
        &[
            "-c",
            "user.name=Checkout fixture",
            "-c",
            "user.email=checkout@example.invalid",
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            message,
        ],
    )?;
    Ok(())
}

fn append(path: &Path, text: &str) -> anyhow::Result<()> {
    let mut current = fs::read_to_string(path).unwrap_or_default();
    current.push_str(text);
    fs::write(path, current)?;
    Ok(())
}

async fn open(root: &Path) -> Checkout {
    Checkout::open(root)
        .await
        .unwrap_or_else(|_| panic!("{} should open as a verified checkout", root.display()))
}

#[test]
fn held_git_reads_the_standalone_index() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let expected = fs::read(fixture.source.join(".git/index"))?;
    assert_held_git_index(&fixture.source, &expected)
}

#[test]
fn held_git_reads_the_linked_worktrees_own_index() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    fs::write(fixture.worktree.join("linked-only.txt"), "linked\n")?;
    git(&fixture.worktree, &["add", "linked-only.txt"])?;
    let source_index = fs::read(fixture.source.join(".git/index"))?;
    let linked_index = fs::read(fixture.worktree_metadata().join("index"))?;
    assert_ne!(source_index, linked_index);
    assert_held_git_index(&fixture.worktree, &linked_index)
}

fn assert_held_git_index(root: &Path, expected: &[u8]) -> anyhow::Result<()> {
    let checkout = HeldCheckoutGit::open(root, File::open(root)?)?;
    let mut index = checkout.open_index()?.expect("existing checkout index");
    let mut actual = Vec::new();
    index.read_to_end(&mut actual)?;
    assert_eq!(actual, expected);
    Ok(())
}

#[test]
fn held_git_reports_a_missing_index() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    fs::remove_file(fixture.worktree_metadata().join("index"))?;
    let checkout = HeldCheckoutGit::open(&fixture.worktree, File::open(&fixture.worktree)?)?;
    assert!(checkout.open_index()?.is_none());
    Ok(())
}

#[test]
fn held_git_refuses_replaced_metadata_before_opening_index() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let checkout = HeldCheckoutGit::open(&fixture.source, File::open(&fixture.source)?)?;
    fs::rename(
        fixture.source.join(".git"),
        fixture.home.join("previous-git"),
    )?;
    git(&fixture.source, &["init", "--quiet"])?;

    assert!(checkout.open_index().is_err());
    Ok(())
}

#[test]
fn held_git_copy_preserves_linked_index_bytes_and_timestamp() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let private = private_index_dir(&fixture.home)?;
    let destination = private.path().join("index");
    let source_index = fixture.worktree_metadata().join("index");
    let modified = std::time::UNIX_EPOCH + std::time::Duration::new(1_700_000_000, 123_456_789);
    let source = fs::OpenOptions::new().write(true).open(&source_index)?;
    source.set_times(fs::FileTimes::new().set_modified(modified))?;
    let checkout = HeldCheckoutGit::open(&fixture.worktree, File::open(&fixture.worktree)?)?;

    assert!(checkout.copy_index(&destination)?);
    assert_eq!(fs::read(&destination)?, fs::read(&source_index)?);
    let metadata = fs::metadata(&destination)?;
    assert_eq!(metadata.modified()?, source.metadata()?.modified()?);
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    Ok(())
}

#[test]
fn held_git_copy_leaves_a_missing_index_absent() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let private = private_index_dir(&fixture.home)?;
    let destination = private.path().join("index");
    fs::remove_file(fixture.source.join(".git/index"))?;
    let checkout = HeldCheckoutGit::open(&fixture.source, File::open(&fixture.source)?)?;

    assert!(!checkout.copy_index(&destination)?);
    assert_eq!(fs::read_dir(private.path())?.count(), 0);
    Ok(())
}

#[test]
fn held_git_copy_does_not_replace_an_existing_destination() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let private = private_index_dir(&fixture.home)?;
    let destination = private.path().join("index");
    fs::write(&destination, b"existing contents")?;
    let checkout = HeldCheckoutGit::open(&fixture.source, File::open(&fixture.source)?)?;

    assert_eq!(
        checkout.copy_index(&destination).unwrap_err().kind(),
        ErrorKind::AlreadyExists
    );
    assert_eq!(fs::read(&destination)?, b"existing contents");
    assert_eq!(fs::read_dir(private.path())?.count(), 1);
    Ok(())
}

#[test]
fn held_git_copy_refuses_over_limit_without_publishing() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let private = private_index_dir(&fixture.home)?;
    let destination = private.path().join("index");
    fs::OpenOptions::new()
        .write(true)
        .open(fixture.source.join(".git/index"))?
        .set_len(256 * 1024 * 1024 + 1)?;
    let checkout = HeldCheckoutGit::open(&fixture.source, File::open(&fixture.source)?)?;

    assert_eq!(
        checkout.copy_index(&destination).unwrap_err().kind(),
        ErrorKind::InvalidData
    );
    assert_eq!(fs::read_dir(private.path())?.count(), 0);
    Ok(())
}

fn private_index_dir(home: &Path) -> std::io::Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(home)
}

#[test]
fn held_git_view_reads_an_index_from_a_separate_git_directory() -> anyhow::Result<()> {
    let private = tempfile::tempdir()?;
    let root = private.path().join("checkout");
    let git_directory = private.path().join("metadata");
    fs::create_dir(&root)?;
    git(
        &root,
        &["init", "--quiet", "--separate-git-dir=../metadata"],
    )?;
    fs::write(root.join("tracked.txt"), b"tracked")?;
    git(&root, &["add", "--", "tracked.txt"])?;
    assert_eq!(git(&root, &["ls-files"])?, b"tracked.txt\n");

    assert_held_git_index(&root, &fs::read(git_directory.join("index"))?)
}

#[test]
fn held_git_view_reads_a_relative_linked_git_directory() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let metadata = fixture.worktree_metadata();
    fs::write(
        fixture.worktree.join(".git"),
        b"gitdir: ../source/.git/worktrees/worktree\n",
    )?;
    assert_eq!(git(&fixture.worktree, &["ls-files"])?, b"tracked.txt\n");

    assert_held_git_index(&fixture.worktree, &fs::read(metadata.join("index"))?)
}

#[tokio::test]
async fn held_git_view_preserves_an_active_worktree_config_override() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let private = private_index_dir(&fixture.home)?;
    append(
        &fixture.source.join(".git/config"),
        "\n[extensions]\n\tworktreeConfig = \"true\"\n",
    )?;
    git(
        &fixture.source,
        &["config", "--local", "core.filemode", "false"],
    )?;
    git(
        &fixture.worktree,
        &["config", "--worktree", "core.filemode", "true"],
    )?;
    let effective = git(&fixture.worktree, &["config", "--get", "core.filemode"])?;
    assert_eq!(effective, b"true\n");

    let checkout = HeldCheckoutGit::open(&fixture.worktree, File::open(&fixture.worktree)?)?;
    assert_private_filemode(&checkout, private.path(), &effective).await
}

#[tokio::test]
async fn held_git_view_uses_common_config_without_the_worktree_extension() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let private = private_index_dir(&fixture.home)?;
    git(
        &fixture.source,
        &["config", "--local", "core.filemode", "false"],
    )?;
    fs::write(
        fixture.worktree_metadata().join("config.worktree"),
        b"[core]\n\tfilemode = true\n",
    )?;
    let effective = git(&fixture.worktree, &["config", "--get", "core.filemode"])?;
    assert_eq!(effective, b"false\n");

    let checkout = HeldCheckoutGit::open(&fixture.worktree, File::open(&fixture.worktree)?)?;
    assert_private_filemode(&checkout, private.path(), &effective).await
}

#[tokio::test]
async fn held_git_view_accepts_git_boolean_spellings_in_worktree_config() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    git(
        &fixture.source,
        &["config", "extensions.worktreeConfig", "true"],
    )?;
    git(
        &fixture.source,
        &["config", "--local", "core.filemode", "false"],
    )?;

    for (setting, value) in [
        ("filemode = \"true\"", "true\n"),
        ("filemode = 2", "true\n"),
        ("filemode = -1", "true\n"),
        ("filemode = 0x10", "true\n"),
        ("filemode = 0k", "false\n"),
        ("filemode = 1g", "true\n"),
        ("filemode = yes", "true\n"),
        ("filemode = on", "true\n"),
        ("filemode", "true\n"),
    ] {
        fs::write(
            fixture.worktree_metadata().join("config.worktree"),
            format!("[core]\n\t{setting}\n"),
        )?;
        let effective = git(
            &fixture.worktree,
            &["config", "--type=bool", "--get", "core.filemode"],
        )?;
        assert_eq!(effective, value.as_bytes(), "{setting}");

        let private = private_index_dir(&fixture.home)?;
        let checkout = HeldCheckoutGit::open(&fixture.worktree, File::open(&fixture.worktree)?)?;
        anyhow::Context::with_context(
            assert_private_filemode(&checkout, private.path(), &effective).await,
            || format!("snapshot config for {setting}"),
        )?;
    }
    Ok(())
}

async fn assert_private_filemode(
    checkout: &HeldCheckoutGit,
    directory: &Path,
    expected: &[u8],
) -> anyhow::Result<()> {
    assert_eq!(private_filemode(checkout, directory, None).await?, expected);
    Ok(())
}

#[tokio::test]
async fn held_git_view_reads_relative_config_include() -> anyhow::Result<()> {
    assert_eq!(
        filemode_with_include("include", "carried.conf").await?,
        b"true\n"
    );
    Ok(())
}

#[tokio::test]
async fn held_git_view_reads_gitdir_config_include() -> anyhow::Result<()> {
    assert_eq!(
        filemode_with_include(
            r#"includeIf "gitdir:**/worktrees/worktree""#,
            "carried.conf"
        )
        .await?,
        b"true\n",
    );
    Ok(())
}

#[tokio::test]
async fn held_git_view_reads_branch_config_include() -> anyhow::Result<()> {
    assert_eq!(
        filemode_with_include(r#"includeIf "onbranch:feature""#, "carried.conf").await?,
        b"true\n",
    );
    Ok(())
}

#[tokio::test]
async fn held_git_view_reads_home_relative_config_include() -> anyhow::Result<()> {
    assert_eq!(
        filemode_with_include("include", "~/carried.conf").await?,
        b"true\n"
    );
    Ok(())
}

async fn filemode_with_include(section: &str, include_path: &str) -> anyhow::Result<Vec<u8>> {
    let fixture = Fixture::new()?;
    git(
        &fixture.source,
        &["config", "extensions.worktreeConfig", "true"],
    )?;
    git(
        &fixture.source,
        &["config", "--local", "core.filemode", "false"],
    )?;
    let own = fixture.worktree_metadata();
    let include_file = if let Some(relative) = include_path.strip_prefix("~/") {
        fixture.home.join(relative)
    } else {
        own.join(include_path)
    };
    fs::write(include_file, b"[core]\n\tfilemode = true\n")?;
    fs::write(
        own.join("config.worktree"),
        format!("[{section}]\n\tpath = {include_path}\n"),
    )?;
    let effective = git_with_home(
        &fixture.worktree,
        &[
            "config",
            "--includes",
            "--type=bool",
            "--get",
            "core.filemode",
        ],
        Some(&fixture.home),
    )?;
    assert_eq!(effective, b"true\n");

    let private = private_index_dir(&fixture.home)?;
    let checkout = HeldCheckoutGit::open(&fixture.worktree, File::open(&fixture.worktree)?)?;
    private_filemode(&checkout, private.path(), Some(&fixture.home)).await
}

async fn private_filemode(
    checkout: &HeldCheckoutGit,
    directory: &Path,
    home: Option<&Path>,
) -> anyhow::Result<Vec<u8>> {
    let config = directory.join("effective-config");
    if let Some(home) = home {
        checkout
            .write_effective_config_after_layout(&config, Some(home), None, || Ok(()))
            .await?;
    } else {
        checkout.write_effective_config(&config, None).await?;
    }
    git(
        directory,
        &[
            "config",
            "--file",
            "effective-config",
            "--get",
            "core.filemode",
        ],
    )
}

#[tokio::test]
async fn held_git_layout_accepts_a_quoted_repository_format_version() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    append(
        &fixture.source.join(".git/config"),
        "\n[core]\n\trepositoryformatversion = \"0\"\n",
    )?;
    assert_eq!(
        git(
            &fixture.worktree,
            &[
                "config",
                "--type=int",
                "--get",
                "core.repositoryformatversion"
            ],
        )?,
        b"0\n",
    );
    let checkout = HeldCheckoutGit::open(&fixture.worktree, File::open(&fixture.worktree)?)?;
    let private = private_index_dir(&fixture.home)?;
    let destination = private.path().join("effective-config");
    checkout.write_effective_config(&destination, None).await?;
    assert_eq!(
        git(
            private.path(),
            &[
                "config",
                "--file",
                "effective-config",
                "--get",
                "core.repositoryformatversion"
            ],
        )?,
        b"0\n",
    );
    Ok(())
}

#[tokio::test]
async fn held_git_layout_accepts_a_bracket_in_a_quoted_subsection() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    git(
        &fixture.source,
        &["config", "--local", "core.filemode", "true"],
    )?;
    append(
        &fixture.source.join(".git/config"),
        "\n[url \"https://[::1]/\"]\n\tinsteadOf = fixture://\n",
    )?;
    assert_eq!(
        git(
            &fixture.worktree,
            &["config", "--get", "url.https://[::1]/.insteadof"]
        )?,
        b"fixture://\n",
    );
    let checkout = HeldCheckoutGit::open(&fixture.worktree, File::open(&fixture.worktree)?)?;
    let private = private_index_dir(&fixture.home)?;
    assert_eq!(
        private_filemode(&checkout, private.path(), None).await?,
        b"true\n"
    );
    Ok(())
}

#[tokio::test]
async fn held_git_layout_refuses_when_common_config_changes_between_reads() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let checkout = HeldCheckoutGit::open(&fixture.worktree, File::open(&fixture.worktree)?)?;
    let private = private_index_dir(&fixture.home)?;
    let destination = private.path().join("effective-config");
    let common_config = fixture.source.join(".git/config");
    let result = checkout
        .write_effective_config_after_layout(&destination, None, None, || {
            let mut replacement = fs::read(&common_config)?;
            replacement.extend_from_slice(b"\n[core]\n\tfilemode = false\n");
            let temporary = common_config.with_extension("replacement");
            fs::write(&temporary, replacement)?;
            fs::rename(&temporary, &common_config)
        })
        .await;
    assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
    assert!(!destination.exists());
    Ok(())
}

#[tokio::test]
async fn held_git_layout_accepts_relative_worktree_extensions() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let worktree = fixture.home.join("relative-worktree");
    git(
        &fixture.source,
        &[
            "worktree",
            "add",
            "--quiet",
            "--detach",
            "--relative-paths",
            worktree.to_str().expect("utf-8 fixture path"),
        ],
    )?;
    append(
        &fixture.source.join(".git/config"),
        "\n[extensions]\n\tnoop = true\n\tnoop-v1 = true\n\tpreciousObjects = true\n",
    )?;
    assert_eq!(
        git(
            &worktree,
            &[
                "config",
                "--type=bool",
                "--get",
                "extensions.relativeWorktrees"
            ],
        )?,
        b"true\n",
    );
    let effective = git(
        &worktree,
        &["config", "--type=bool", "--get", "core.filemode"],
    )?;
    let checkout = anyhow::Context::context(
        HeldCheckoutGit::open(&worktree, File::open(&worktree)?),
        "hold native relative worktree",
    )?;
    let private = private_index_dir(&fixture.home)?;
    anyhow::Context::context(
        assert_private_filemode(&checkout, private.path(), &effective).await,
        "carry effective config from native relative worktree",
    )
}

fn blobless_clone(fixture: &Fixture) -> anyhow::Result<PathBuf> {
    let clone = fixture.home.join("blobless");
    let origin = format!("file://{}", fixture.source.display());
    git(
        &fixture.source,
        &["config", "uploadpack.allowFilter", "true"],
    )?;
    git(
        &fixture.source,
        &[
            "clone",
            "--quiet",
            "--no-checkout",
            "--filter=blob:none",
            &origin,
            clone.to_str().expect("utf-8 fixture path"),
        ],
    )?;
    let oid = String::from_utf8(git(&fixture.source, &["rev-parse", "HEAD:tracked.txt"])?)?;
    let objects = git(
        &clone,
        &["rev-list", "--objects", "--missing=print", "HEAD"],
    )?;
    let missing = format!("?{}", oid.trim());
    assert!(
        String::from_utf8(objects)?
            .lines()
            .any(|line| line == missing)
    );
    Ok(clone)
}

async fn write_fixture_fetch_config(
    fixture: &Fixture,
    clone: &Path,
    config: &Path,
    sibling_write_root: Option<&Path>,
) -> anyhow::Result<()> {
    let common_config = clone.join(".git/config");
    let is_protected = |origin: &Path| {
        (origin == common_config || !origin.starts_with(clone))
            && !sibling_write_root.is_some_and(|root| origin.starts_with(root))
    };
    let checkout = HeldCheckoutGit::open(clone, File::open(clone)?)?;
    checkout
        .write_effective_config_after_layout(
            config,
            Some(&fixture.home),
            Some(&is_protected),
            || Ok(()),
        )
        .await?;
    Ok(())
}

#[tokio::test]
async fn registered_partial_clone_preserves_promisor_config() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let clone = blobless_clone(&fixture)?;
    git(&clone, &["config", "filter.fixture.clean", "false"])?;
    let private = private_index_dir(&fixture.home)?;
    let config = private.path().join("effective-config");
    write_fixture_fetch_config(&fixture, &clone, &config, None).await?;
    let config_name = config.to_str().expect("utf-8 fixture path");
    for key in [
        "remote.origin.url",
        "remote.origin.promisor",
        "remote.origin.partialclonefilter",
    ] {
        let expected = git(&clone, &["config", "--get", key])?;
        let actual = anyhow::Context::with_context(
            git(
                private.path(),
                &["config", "--file", config_name, "--get", key],
            ),
            || format!("carry {key} from the registered partial clone"),
        )?;
        assert_eq!(actual, expected, "{key}");
    }
    let settings = git(private.path(), &["config", "--file", config_name, "--list"])?;
    assert!(!String::from_utf8(settings)?.contains("filter.fixture.clean"));
    Ok(())
}

#[tokio::test]
async fn registered_partial_clone_preserves_protected_fetch_settings() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let clone = blobless_clone(&fixture)?;
    let include = fixture.home.join("protected-fetch.cfg");
    fs::write(
        &include,
        "[fetch]\n\tfsckObjects = true\n[transfer]\n\tfsckObjects = true\n\
         [http]\n\textraHeader = first\n\textraHeader =\n\textraHeader = last\n",
    )?;
    git(
        &clone,
        &[
            "config",
            "include.path",
            include.to_str().expect("fixture path"),
        ],
    )?;

    let private = private_index_dir(&fixture.home)?;
    let config = private.path().join("effective-config");
    write_fixture_fetch_config(&fixture, &clone, &config, None).await?;
    let config_name = config.to_str().expect("fixture path");
    for key in [
        "fetch.fsckObjects",
        "transfer.fsckObjects",
        "http.extraHeader",
    ] {
        let expected = git(
            &clone,
            &["config", "--includes", "--null", "--get-all", key],
        )?;
        let actual = anyhow::Context::with_context(
            git(
                private.path(),
                &["config", "--file", config_name, "--null", "--get-all", key],
            ),
            || format!("carry {key} from protected effective fetch config"),
        )?;
        assert_eq!(actual, expected, "{key}");
    }
    Ok(())
}

#[tokio::test]
async fn registered_partial_clone_requires_trust_for_checkout_include() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let clone = blobless_clone(&fixture)?;
    let nested = clone.join("fetch.cfg");
    fs::write(&nested, "[core]\n\tsshCommand = false\n")?;
    let outside = fixture.home.join("transitive.cfg");
    git(
        &clone,
        &[
            "config",
            "--file",
            outside.to_str().expect("fixture path"),
            "include.path",
            nested.to_str().expect("fixture path"),
        ],
    )?;
    git(
        &clone,
        &[
            "config",
            "include.path",
            outside.to_str().expect("fixture path"),
        ],
    )?;
    assert_eq!(
        git(
            &clone,
            &["config", "--includes", "--get", "core.sshCommand"]
        )?,
        b"false\n"
    );

    let private = private_index_dir(&fixture.home)?;
    let config = private.path().join("effective-config");
    write_fixture_fetch_config(&fixture, &clone, &config, None).await?;
    assert_fetch_projection_local_only(private.path(), &config)
}

#[tokio::test]
async fn partial_clone_requires_trust_for_writable_sibling_include() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let clone = blobless_clone(&fixture)?;
    let sibling = fixture.home.join("writable-seat");
    fs::create_dir(&sibling)?;
    let include = sibling.join("fetch.cfg");
    fs::write(&include, "[transfer]\n\tfsckObjects = true\n")?;
    let link = fixture.home.join("linked-fetch.cfg");
    std::os::unix::fs::symlink(&include, &link)?;
    git(
        &clone,
        &[
            "config",
            "include.path",
            link.to_str().expect("fixture path"),
        ],
    )?;

    let private = private_index_dir(&fixture.home)?;
    let config = private.path().join("effective-config");
    write_fixture_fetch_config(&fixture, &clone, &config, Some(&sibling)).await?;
    assert_fetch_projection_local_only(private.path(), &config)
}

#[tokio::test]
async fn partial_clone_requires_trust_for_writable_intermediate_link() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let clone = blobless_clone(&fixture)?;
    let sibling = fixture.home.join("writable-seat");
    fs::create_dir(&sibling)?;
    let protected = fixture.home.join("protected-fetch.cfg");
    fs::write(&protected, "[transfer]\n\tfsckObjects = true\n")?;
    let intermediate = sibling.join("fetch.cfg");
    std::os::unix::fs::symlink(&protected, &intermediate)?;
    let reported = fixture.home.join("linked-fetch.cfg");
    std::os::unix::fs::symlink(&intermediate, &reported)?;
    git(
        &clone,
        &[
            "config",
            "include.path",
            reported.to_str().expect("fixture path"),
        ],
    )?;
    assert_eq!(
        git(
            &clone,
            &["config", "--includes", "--get", "transfer.fsckObjects"]
        )?,
        b"true\n"
    );

    let private = private_index_dir(&fixture.home)?;
    let config = private.path().join("effective-config");
    write_fixture_fetch_config(&fixture, &clone, &config, Some(&sibling)).await?;
    assert_fetch_projection_local_only(private.path(), &config)
}

#[tokio::test]
async fn partial_clone_preserves_protected_global_fetch_setting() -> anyhow::Result<()> {
    const CHILD_CHECKOUT: &str = "GOBBY_TEST_CHECKOUT_FETCH_GLOBAL_CHILD";
    if let Some(checkout) = std::env::var_os(CHILD_CHECKOUT) {
        let root = PathBuf::from(checkout);
        let directory = root.parent().expect("fixture directory");
        let config = directory.join("effective-config");
        let held = HeldCheckoutGit::open(&root, File::open(&root)?)?;
        let common_config = root.join(".git/config");
        let protected = |origin: &Path| origin == common_config || !origin.starts_with(&root);
        held.write_effective_config(&config, Some(&protected))
            .await?;
        assert_eq!(
            git(
                directory,
                &[
                    "config",
                    "--file",
                    "effective-config",
                    "--get",
                    "fetch.fsckObjects"
                ]
            )?,
            b"true\n"
        );
        return Ok(());
    }

    let fixture = Fixture::new()?;
    let clone = blobless_clone(&fixture)?;
    fs::write(
        fixture.home.join(".gitconfig"),
        "[fetch]\n\tfsckObjects = true\n",
    )?;
    let output = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "git_checkout::tests::partial_clone_preserves_protected_global_fetch_setting",
        ])
        .env(CHILD_CHECKOUT, &clone)
        .env("HOME", &fixture.home)
        .env("XDG_CONFIG_HOME", fixture.home.join("xdg"))
        .output()?;
    anyhow::ensure!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "global Git config fixture failed: {} {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    Ok(())
}

fn assert_fetch_projection_local_only(directory: &Path, config: &Path) -> anyhow::Result<()> {
    let settings = git(
        directory,
        &[
            "config",
            "--file",
            config.to_str().expect("fixture path"),
            "--name-only",
            "--list",
        ],
    )?;
    let settings = String::from_utf8(settings)?;
    assert!(settings.lines().any(|line| line == "core.filemode"));
    assert!(
        !settings
            .lines()
            .any(|line| line.starts_with("remote.") || line == "core.sshcommand"),
        "an unchecked fetch setting origin must leave the view local-only"
    );
    Ok(())
}

#[tokio::test]
async fn held_git_layout_refuses_an_unknown_version_one_extension() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    append(
        &fixture.source.join(".git/config"),
        "\n[core]\n\trepositoryformatversion = 1\n[extensions]\n\tunsupportedfixture = true\n",
    )?;
    let checkout = HeldCheckoutGit::open(&fixture.worktree, File::open(&fixture.worktree)?)?;
    let private = private_index_dir(&fixture.home)?;
    let destination = private.path().join("effective-config");
    let result = checkout.write_effective_config(&destination, None).await;
    assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
    assert!(!destination.exists());
    Ok(())
}

#[tokio::test]
async fn a_clean_linked_worktree_reads_as_python_reports_it() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let worktree = open(&fixture.worktree).await;
    assert_eq!(worktree.current_branch(), "feature");
    assert_eq!(worktree.has_uncommitted().await, Ok(false));
    assert_eq!(
        worktree.ahead_behind("main").await,
        Ok(AheadBehind {
            ahead: 0,
            behind: 0
        })
    );
    assert_eq!(
        worktree
            .is_ancestor("refs/heads/feature", "refs/heads/main")
            .await,
        Ok(true)
    );

    let source = open(&fixture.source).await;
    assert_eq!(source.current_branch(), "main");
    let mut names = source.short_ref_names().await.expect("ref names");
    names.sort();
    assert_eq!(names, ["feature", "main", "origin/main"]);
    Ok(())
}

#[tokio::test]
async fn only_a_changed_tracked_file_counts_as_uncommitted() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    fs::write(fixture.worktree.join("untracked.txt"), "new\n")?;
    assert_eq!(
        open(&fixture.worktree).await.has_uncommitted().await,
        Ok(false)
    );

    // A rewrite with the same bytes changes only stat data, which `git status` refreshes away.
    fs::write(fixture.worktree.join("tracked.txt"), "one\n")?;
    assert_eq!(
        open(&fixture.worktree).await.has_uncommitted().await,
        Ok(false)
    );

    append(&fixture.worktree.join("tracked.txt"), "two\n")?;
    assert_eq!(
        open(&fixture.worktree).await.has_uncommitted().await,
        Ok(true)
    );
    Ok(())
}

#[tokio::test]
async fn ahead_and_behind_count_each_side() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    commit(&fixture.worktree, "feature one")?;
    commit(&fixture.worktree, "feature two")?;
    commit(&fixture.source, "main one")?;
    let worktree = open(&fixture.worktree).await;
    assert_eq!(
        worktree.ahead_behind("main").await,
        Ok(AheadBehind {
            ahead: 2,
            behind: 1
        })
    );
    assert_eq!(
        worktree
            .is_ancestor("refs/heads/feature", "refs/heads/main")
            .await,
        Ok(false)
    );
    Ok(())
}

#[tokio::test]
async fn a_detached_head_has_an_empty_branch() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    git(&fixture.worktree, &["checkout", "--quiet", "--detach"])?;
    assert_eq!(open(&fixture.worktree).await.current_branch(), "");
    Ok(())
}

#[tokio::test]
async fn git_never_reads_the_checkouts_config_or_its_includes() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    assert_eq!(
        open(&fixture.worktree).await.has_uncommitted().await,
        Ok(false)
    );

    // Git dies on a malformed config file, so any read of the include would fail the command.
    let broken = fixture.home.join("broken.cfg");
    fs::write(&broken, "[[[ not config\n")?;
    let config = fixture.source.join(".git/config");
    append(
        &config,
        &format!("[include]\n\tpath = {}\n", broken.display()),
    )?;
    // A configured clean filter is an external helper Git would run while comparing content.
    let marker = fixture.home.join("filter-ran");
    let filter = fixture.home.join("filter.sh");
    fs::write(
        &filter,
        format!("#!/bin/sh\ntouch '{}'\ncat\n", marker.display()),
    )?;
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&filter, fs::Permissions::from_mode(0o755))?;
    }
    append(
        &config,
        &format!("[filter \"probe\"]\n\tclean = {}\n", filter.display()),
    )?;
    fs::write(fixture.worktree.join(".gitattributes"), "* filter=probe\n")?;
    // Same size as the committed "one\n", so Git must read the content, through the filter.
    fs::write(fixture.worktree.join("tracked.txt"), "two\n")?;

    let worktree = open(&fixture.worktree).await;
    assert_eq!(worktree.has_uncommitted().await, Ok(true));
    assert_eq!(
        worktree.ahead_behind("main").await,
        Ok(AheadBehind {
            ahead: 0,
            behind: 0
        })
    );
    assert!(!marker.exists(), "the checkout's filter helper ran");
    Ok(())
}

#[tokio::test]
async fn alternates_added_after_open_are_never_followed() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let other = fixture.home.join("other");
    fs::create_dir(&other)?;
    git(&other, &["init", "--quiet", "--initial-branch=main"])?;
    commit(&other, "elsewhere")?;
    let elsewhere = String::from_utf8(git(&other, &["rev-parse", "HEAD"])?)?;
    let elsewhere = elsewhere.trim();

    let source = open(&fixture.source).await;
    // Git reading this file would find the other store's commit and answer `false`.
    let info = fixture.source.join(".git/objects/info");
    fs::create_dir_all(&info)?;
    fs::write(
        info.join("alternates"),
        format!("{}\n", other.join(".git/objects").display()),
    )?;
    assert_eq!(
        source.is_ancestor(elsewhere, "refs/heads/main").await,
        Err(Unavailable)
    );
    Ok(())
}

#[tokio::test]
async fn metadata_rewritten_after_open_does_not_reach_the_read() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let worktree = open(&fixture.worktree).await;
    commit(&fixture.source, "main after open")?;
    fs::write(fixture.source.join(".git/config"), "[[[ not config\n")?;
    assert_eq!(
        worktree.ahead_behind("main").await,
        Ok(AheadBehind {
            ahead: 0,
            behind: 0
        })
    );
    assert_eq!(
        worktree
            .is_ancestor("refs/heads/feature", "refs/heads/main")
            .await,
        Ok(true)
    );
    Ok(())
}

#[tokio::test]
async fn a_replaced_git_marker_after_open_is_unavailable() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    let worktree = open(&fixture.worktree).await;
    assert_eq!(worktree.has_uncommitted().await, Ok(false));
    let marker = fixture.worktree.join(".git");
    let contents = fs::read(&marker)?;
    fs::remove_file(&marker)?;
    fs::write(&marker, contents)?;
    assert_eq!(worktree.has_uncommitted().await, Err(Unavailable));
    Ok(())
}

#[tokio::test]
async fn a_gitdir_without_its_backlink_is_unavailable() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    open(&fixture.worktree).await;
    let impostor = fixture.home.join("impostor");
    fs::create_dir(&impostor)?;
    fs::write(
        impostor.join(".git"),
        format!("gitdir: {}\n", fixture.worktree_metadata().display()),
    )?;
    assert_eq!(Checkout::open(&impostor).await.err(), Some(Unavailable));
    Ok(())
}

#[tokio::test]
async fn a_gitlink_in_the_index_makes_only_the_status_unavailable() -> anyhow::Result<()> {
    let fixture = Fixture::new()?;
    assert_eq!(
        open(&fixture.worktree).await.has_uncommitted().await,
        Ok(false)
    );
    let head = String::from_utf8(git(&fixture.worktree, &["rev-parse", "HEAD"])?)?;
    let gitlink = format!("160000,{},vendored", head.trim());
    git(
        &fixture.worktree,
        &["update-index", "--add", "--cacheinfo", &gitlink],
    )?;
    let worktree = open(&fixture.worktree).await;
    assert_eq!(worktree.has_uncommitted().await, Err(Unavailable));
    assert_eq!(
        worktree.ahead_behind("main").await,
        Ok(AheadBehind {
            ahead: 0,
            behind: 0
        })
    );
    Ok(())
}

/// Damages a fixture's metadata.
type Damage = fn(&Fixture) -> anyhow::Result<()>;

/// Each of these is metadata the snapshot cannot carry faithfully, so the open refuses.
#[tokio::test]
async fn unsupported_metadata_is_unavailable() -> anyhow::Result<()> {
    let cases: [(&str, Damage); 5] = [
        ("object alternates", |fixture| {
            let info = fixture.source.join(".git/objects/info");
            fs::create_dir_all(&info)?;
            fs::write(info.join("alternates"), "/elsewhere/objects\n")?;
            Ok(())
        }),
        ("a carried key with a bad value", |fixture| {
            append(
                &fixture.source.join(".git/config"),
                "[core]\n\tfilemode = maybe\n",
            )
        }),
        ("an unknown repository extension", |fixture| {
            git(
                &fixture.source,
                &["config", "core.repositoryformatversion", "1"],
            )?;
            git(
                &fixture.source,
                &["config", "extensions.partialclone", "origin"],
            )?;
            Ok(())
        }),
        ("a split index", |fixture| {
            git(&fixture.worktree, &["update-index", "--split-index"])?;
            Ok(())
        }),
        ("a symlinked ref", |fixture| {
            let refs = fixture.source.join(".git/refs/heads");
            std::os::unix::fs::symlink(refs.join("main"), refs.join("linked"))?;
            Ok(())
        }),
    ];
    for (name, damage) in cases {
        let fixture = Fixture::new()?;
        assert_eq!(
            open(&fixture.worktree).await.has_uncommitted().await,
            Ok(false),
            "{name}: the undamaged fixture reads"
        );
        damage(&fixture)?;
        let opened = Checkout::open(&fixture.worktree).await;
        let status = match &opened {
            Ok(checkout) => checkout.has_uncommitted().await,
            Err(unavailable) => Err(*unavailable),
        };
        assert_eq!(status, Err(Unavailable), "{name}");
    }
    Ok(())
}
