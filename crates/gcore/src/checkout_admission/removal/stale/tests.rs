use std::os::unix::fs::DirBuilderExt;
use std::{fs, path::PathBuf};

use anyhow::{Context, Result, ensure};

use super::*;
use crate::git_checkout::clean_git;

struct Fixture {
    _temp: tempfile::TempDir,
    source: PathBuf,
    selected: PathBuf,
    unrelated: PathBuf,
}

impl Fixture {
    fn new() -> Result<Self> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let source = root.join("repo");
        fs::create_dir(&source)?;
        let case = Self {
            _temp: temp,
            source,
            selected: root.join("selected"),
            unrelated: root.join("unrelated"),
        };
        case.git(&["init", "-b", "main"])?;
        case.git(&["commit", "--allow-empty", "-m", "base"])?;
        case.add("unrelated", &case.unrelated)?;
        fs::remove_dir_all(&case.unrelated)?;
        Ok(case)
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        Self::git_at(&self.source, args)
    }

    fn git_at(cwd: &Path, args: &[&str]) -> Result<String> {
        let result = clean_git()
            .into_std()
            .current_dir(cwd)
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.test",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()?;
        ensure!(result.status.success(), "fixture Git operation failed");
        Ok(String::from_utf8(result.stdout)?
            .trim_ascii_end()
            .to_owned())
    }

    fn add(&self, branch: &str, path: &Path) -> Result<()> {
        self.git(&[
            "worktree",
            "add",
            "-b",
            branch,
            path.to_str().context("worktree fixture path")?,
        ])?;
        Ok(())
    }

    fn assert_registration(&self, path: &Path, present: bool) -> Result<()> {
        let listing = self.git(&["worktree", "list", "--porcelain", "-z"])?;
        let entry = format!("worktree {}", path.display());
        assert_eq!(listing.split('\0').any(|field| field == entry), present);
        Ok(())
    }

    fn assert_branch(&self, present: bool) -> Result<()> {
        let names = self.git(&["for-each-ref", "--format=%(refname)", "refs/heads"])?;
        assert_eq!(
            names.lines().any(|name| name == "refs/heads/topic"),
            present
        );
        Ok(())
    }

    fn prepare(
        &self,
        policy: BranchDeletion<'_>,
        before_write: impl Fn() -> bool,
    ) -> Result<Option<Witness>, StaleWorktreeError> {
        let Some(plan) = self.plan(policy)? else {
            return Ok(None);
        };
        plan.intent.remove_registration(
            &plan.witness,
            &self.selected,
            &self.source,
            before_write,
        )?;
        Ok(Some(plan.witness))
    }

    fn plan(
        &self,
        policy: BranchDeletion<'_>,
    ) -> Result<Option<PreparedMissingWorktree>, StaleWorktreeError> {
        prepare_missing_worktree(&self.selected, &self.source, "topic", policy)
    }

    fn diverge(&self) -> Result<()> {
        self.git(&["switch", "-c", "topic"])?;
        self.git(&["commit", "--allow-empty", "-m", "topic"])?;
        self.git(&["switch", "main"])?;
        Ok(())
    }
}

#[test]
fn refuses_ambiguous_or_unsafe_registration_records() -> Result<()> {
    let case = Fixture::new()?;
    let listing = case.git(&["worktree", "list", "--porcelain", "-z"])?;
    let head = case.git(&["rev-parse", "HEAD"])?;
    let record = |fields: &str| {
        format!(
            "worktree {}\0HEAD {head}\0{fields}\0\0",
            case.selected.display()
        )
    };
    for malformed in [
        record("branch refs/heads/other"),
        record("bare"),
        record("detached"),
        record("branch refs/heads/topic\0locked"),
        record("branch refs/heads/topic\0locked owner"),
        record("missing-branch"),
        record("branch refs/heads/topic").repeat(2),
        "unknown fixture record\0\0".into(),
    ] {
        assert_eq!(
            registration(
                &format!("{listing}{malformed}"),
                &case.selected,
                "refs/heads/topic",
                &head,
            ),
            Err(StaleWorktreeError::RegistrationMismatch),
        );
        case.assert_registration(&case.unrelated, true)?;
    }
    assert_eq!(
        registration("", &case.selected, "refs/heads/topic", &head),
        Err(StaleWorktreeError::RegistrationMismatch)
    );
    Ok(())
}

#[test]
fn merged_branch_is_prepared_with_or_without_a_stale_registration() -> Result<()> {
    for registered in [false, true] {
        let case = Fixture::new()?;
        if registered {
            case.add("topic", &case.selected)?;
            fs::remove_dir_all(&case.selected)?;
            assert!(matches!(
                case.prepare(BranchDeletion::MergedInto("main"), || false),
                Err(StaleWorktreeError::Changed)
            ));
            case.assert_registration(&case.selected, true)?;
            case.assert_branch(true)?;
        } else {
            case.git(&["branch", "topic"])?;
        }
        let witness = case
            .prepare(BranchDeletion::MergedInto("main"), || true)
            .map_err(|error| anyhow::anyhow!("{error:?}"))?
            .context("retained branch witness")?;
        case.assert_registration(&case.selected, false)?;
        case.assert_registration(&case.unrelated, true)?;
        case.assert_branch(true)?;
        witness.delete_branch(&case.selected, &case.source, || true)?;
        case.assert_branch(false)?;
        case.assert_registration(&case.unrelated, true)?;
    }
    Ok(())
}

#[test]
fn persisted_keep_intent_clears_only_the_stale_registration() -> Result<()> {
    let case = Fixture::new()?;
    case.add("topic", &case.selected)?;
    Fixture::git_at(
        &case.selected,
        &["commit", "--allow-empty", "-m", "unmerged"],
    )?;
    fs::remove_dir_all(&case.selected)?;
    let stray = case.source.join(".git/worktrees/.DS_Store");
    fs::write(&stray, b"unrelated")?;
    let plan = case
        .plan(BranchDeletion::Keep)
        .map_err(|error| anyhow::anyhow!("{error:?}"))?
        .context("persisted worktree plan")?;
    case.assert_registration(&case.selected, true)?;
    case.assert_branch(true)?;

    let (witness, intent): (Witness, StaleRemovalIntent) =
        serde_json::from_slice(&serde_json::to_vec(&(plan.witness, plan.intent))?)?;
    for _ in 0..2 {
        intent
            .finish(&witness, &case.selected, &case.source, || true)
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        case.assert_registration(&case.selected, false)?;
        case.assert_branch(true)?;
        case.assert_registration(&case.unrelated, true)?;
    }
    assert_eq!(fs::read(stray)?, b"unrelated");
    Ok(())
}

#[test]
fn unmerged_stale_registration_requires_explicit_branch_force() -> Result<()> {
    let case = Fixture::new()?;
    case.add("topic", &case.selected)?;
    Fixture::git_at(
        &case.selected,
        &["commit", "--allow-empty", "-m", "unmerged"],
    )?;
    fs::remove_dir_all(&case.selected)?;
    assert!(matches!(
        case.prepare(BranchDeletion::MergedInto("main"), || true),
        Err(StaleWorktreeError::Unmerged)
    ));
    case.assert_registration(&case.selected, true)?;
    case.assert_registration(&case.unrelated, true)?;
    case.assert_branch(true)?;

    let witness = case
        .prepare(BranchDeletion::Force, || true)
        .map_err(|error| anyhow::anyhow!("{error:?}"))?
        .context("forced stale branch witness")?;
    case.assert_registration(&case.selected, false)?;
    witness.delete_branch(&case.selected, &case.source, || true)?;
    case.assert_branch(false)?;
    case.assert_registration(&case.unrelated, true)
}

#[test]
fn dangling_symlink_preserves_the_registration() -> Result<()> {
    let case = Fixture::new()?;
    case.add("topic", &case.selected)?;
    fs::remove_dir_all(&case.selected)?;
    std::os::unix::fs::symlink(&case.unrelated, &case.selected)?;

    assert!(matches!(
        case.prepare(BranchDeletion::MergedInto("main"), || true),
        Err(StaleWorktreeError::RegistrationMismatch)
    ));
    assert_eq!(fs::read_link(&case.selected)?, case.unrelated);
    case.assert_registration(&case.selected, true)?;
    case.assert_registration(&case.unrelated, true)?;
    case.assert_branch(true)
}

#[test]
fn reappearing_path_prevents_targeted_registration_removal() -> Result<()> {
    let case = Fixture::new()?;
    case.add("topic", &case.selected)?;
    fs::remove_dir_all(&case.selected)?;
    assert!(matches!(
        case.prepare(BranchDeletion::MergedInto("main"), || {
            fs::create_dir_all(&case.selected).expect("restore fixture path");
            fs::write(case.selected.join("untracked"), b"keep me").expect("write fixture file");
            true
        }),
        Err(StaleWorktreeError::Changed)
    ));
    assert_eq!(fs::read(case.selected.join("untracked"))?, b"keep me");
    case.assert_registration(&case.selected, true)?;
    case.assert_registration(&case.unrelated, true)?;
    case.assert_branch(true)
}

#[test]
fn replacement_registration_with_identical_listing_is_preserved() -> Result<()> {
    let case = Fixture::new()?;
    case.add("topic", &case.selected)?;
    fs::remove_dir_all(&case.selected)?;
    let admin = case.source.join(".git/worktrees/selected");
    let moved = case.source.join(".git/previous-selected");
    let selected = case.selected.to_str().context("selected path")?;
    assert!(matches!(
        case.prepare(BranchDeletion::MergedInto("main"), || {
            fs::rename(&admin, &moved).expect("move fixture registration");
            case.git(&["worktree", "add", selected, "topic"])
                .expect("re-register the same worktree");
            fs::remove_dir_all(&case.selected).expect("make replacement stale");
            true
        }),
        Err(StaleWorktreeError::Changed)
    ));
    assert!(admin.is_dir());
    assert!(moved.is_dir());
    case.assert_registration(&case.selected, true)?;
    case.assert_registration(&case.unrelated, true)?;
    case.assert_branch(true)
}

#[test]
fn locking_registration_before_the_effect_preserves_it() -> Result<()> {
    let case = Fixture::new()?;
    case.add("topic", &case.selected)?;
    fs::remove_dir_all(&case.selected)?;
    let selected = case.selected.to_str().context("selected path")?;
    assert!(
        case.prepare(BranchDeletion::MergedInto("main"), || {
            case.git(&["worktree", "lock", selected])
                .expect("lock the fixture registration");
            true
        })
        .is_err()
    );
    assert!(case.source.join(".git/worktrees/selected/locked").is_file());
    case.assert_registration(&case.selected, true)?;
    case.assert_registration(&case.unrelated, true)?;
    case.assert_branch(true)
}

#[test]
fn restarts_resume_captured_and_partially_removed_metadata() -> Result<()> {
    for stage in ["candidate", "verified"] {
        let case = Fixture::new()?;
        case.add("topic", &case.selected)?;
        fs::remove_dir_all(&case.selected)?;
        let plan = case
            .plan(BranchDeletion::Keep)
            .map_err(|error| anyhow::anyhow!("{error:?}"))?
            .context("stale worktree plan")?;
        let metadata = plan
            .intent
            .metadata
            .as_ref()
            .context("registration proof")?;
        let common = case.source.join(".git");
        let quarantine = common.join(metadata.quarantine_name());
        fs::DirBuilder::new().mode(0o700).create(&quarantine)?;
        let captured = quarantine.join(stage);
        fs::rename(common.join("worktrees/selected"), &captured)?;
        let serialized = serde_json::to_value(&plan.intent)?;
        if stage == "verified" {
            fs::remove_file(captured.join("HEAD"))?;
            let mut legacy = serialized.clone();
            legacy["metadata"]["birth_times"] = serde_json::Value::Null;
            let legacy: StaleRemovalIntent = serde_json::from_value(legacy)?;
            assert_eq!(
                legacy.finish(&plan.witness, &case.selected, &case.source, || true),
                Err(StaleWorktreeError::Changed)
            );
            let mut reused = serialized.clone();
            let other_birth = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
            reused["metadata"]["birth_times"]["registration"] = serde_json::to_value(other_birth)?;
            let reused: StaleRemovalIntent = serde_json::from_value(reused)?;
            assert!(matches!(
                reused.finish(&plan.witness, &case.selected, &case.source, || true),
                Err(StaleWorktreeError::RegistrationParked(_))
            ));
            assert!(captured.join("gitdir").is_file());
        }

        let intent: StaleRemovalIntent = serde_json::from_value(serialized)?;
        assert_eq!(
            intent.finish(&plan.witness, &case.selected, &case.source, || true),
            Ok(())
        );
        assert!(!quarantine.exists());
        case.assert_registration(&case.selected, false)?;
        case.assert_registration(&case.unrelated, true)?;
        case.assert_branch(true)?;
    }
    Ok(())
}

#[test]
fn forced_unregistered_branch_still_requires_a_stable_and_unused_ref() -> Result<()> {
    let case = Fixture::new()?;
    case.diverge()?;
    assert!(matches!(
        case.prepare(BranchDeletion::MergedInto("main"), || true),
        Err(StaleWorktreeError::Unmerged)
    ));
    let elsewhere = case.source.with_file_name("elsewhere");
    case.git(&[
        "worktree",
        "add",
        elsewhere.to_str().context("other fixture checkout path")?,
        "topic",
    ])?;
    assert!(case.prepare(BranchDeletion::Force, || true).is_err());
    case.assert_branch(true)?;
    case.git(&[
        "worktree",
        "remove",
        elsewhere.to_str().context("other fixture checkout path")?,
    ])?;

    let prepare_force = || {
        case.prepare(BranchDeletion::Force, || true)
            .map_err(|error| anyhow::anyhow!("{error:?}"))?
            .context("forced branch witness")
    };
    let witness = prepare_force()?;
    case.git(&["branch", "-f", "topic", "main"])?;
    assert!(
        witness
            .delete_branch(&case.selected, &case.source, || true)
            .is_err()
    );
    case.assert_branch(true)?;

    case.git(&["switch", "topic"])?;
    case.git(&["commit", "--allow-empty", "-m", "unmerged again"])?;
    case.git(&["switch", "main"])?;
    prepare_force()?.delete_branch(&case.selected, &case.source, || true)?;
    case.assert_branch(false)?;
    case.assert_registration(&case.unrelated, true)
}
