use std::{cell::RefCell, ffi::OsString, fs, path::PathBuf, time::Duration};

use gobby_core::git_child::{GitExit, GitOutput, run_git};
use tempfile::TempDir;

use super::*;
use crate::hook_handlers::worktree::{BranchMode, CreateProject, PinnedBase};

const OWNER: Owner = Owner {
    project: Uuid::from_u128(1),
    machine: Uuid::from_u128(2),
    session: Some(Uuid::from_u128(3)),
};
const RECORD: Uuid = Uuid::from_u128(4);
const NEW_RECORD: Uuid = Uuid::from_u128(5);
const BRANCH: &str = "topic";

#[derive(Clone, Copy)]
enum Access {
    Vacant,
    Occupied,
    Unavailable,
}

struct Records {
    access: Access,
    fail_cargo: bool,
    trace: RefCell<Vec<(&'static str, Owner)>>,
}

impl Default for Records {
    fn default() -> Self {
        Self {
            access: Access::Vacant,
            fail_cargo: false,
            trace: RefCell::default(),
        }
    }
}

impl Registry for Records {
    type Permit<'a> = ();

    fn acquire<'a>(
        &'a self,
        owner: Owner,
        _path: &Path,
        _expected: Option<Uuid>,
    ) -> Effect<Self::Permit<'a>> {
        self.trace.borrow_mut().push(("acquire", owner));
        if owner != OWNER {
            return Err(WorktreeFailure("scope mismatch".into()));
        }
        match self.access {
            Access::Vacant => Ok(()),
            Access::Occupied => Err(WorktreeFailure("checkout is occupied".into())),
            Access::Unavailable => Err(WorktreeFailure("checkout occupancy unavailable".into())),
        }
    }

    fn clean_cargo(&self, owner: Owner, record: &Record) -> Effect<()> {
        assert_eq!(record.id, RECORD);
        self.trace.borrow_mut().push(("cargo", owner));
        if self.fail_cargo {
            Err(WorktreeFailure("Cargo target cleanup failed".into()))
        } else {
            Ok(())
        }
    }

    fn replace(
        &self,
        owner: Owner,
        existing: Option<&Record>,
        request: &CreateCheckout<'_>,
    ) -> Effect<Uuid> {
        assert_eq!(request.project.project_id, Some(owner.project));
        let mut trace = self.trace.borrow_mut();
        if let Some(record) = existing {
            assert_eq!(record.id, RECORD);
            assert_eq!(record.project_id, owner.project);
            trace.push(("delete", owner));
        }
        trace.push(("insert", owner));
        Ok(NEW_RECORD)
    }
}

struct Fixture {
    _temp: TempDir,
    project: CreateProject,
    base: PinnedBase,
    root: PathBuf,
    checkout: PathBuf,
}

fn git_output(repo: &Path, args: &[&str]) -> GitOutput {
    let args: Vec<_> = [
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "commit.gpgsign=false",
    ]
    .into_iter()
    .chain(args.iter().copied())
    .map(OsString::from)
    .collect();
    run_git(repo, &args, None, Duration::from_secs(10)).expect("fixture Git runs")
}

fn git(repo: &Path, args: &[&str]) -> String {
    let output = git_output(repo, args);
    assert_eq!(
        output.status,
        GitExit::Code(0),
        "fixture Git {args:?}: {:?}",
        output.stderr
    );
    String::from_utf8(output.stdout)
        .expect("fixture Git UTF-8")
        .trim()
        .to_owned()
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().expect("isolated Git fixture");
        let temp_path = temp.path().canonicalize().expect("canonical fixture root");
        let repo = temp_path.join("repo");
        let root = temp_path.join("managed");
        fs::create_dir(&repo).expect("fixture repository");
        fs::create_dir(&root).expect("fixture checkout root");
        git(&repo, &["init", "-b", "main"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                "base",
            ],
        );
        let base = PinnedBase {
            branch: "main".into(),
            commit: git(&repo, &["rev-parse", "HEAD"]),
        };
        Self {
            _temp: temp,
            project: CreateProject {
                repo,
                project_id: Some(OWNER.project),
            },
            base,
            checkout: root.join(BRANCH),
            root,
        }
    }

    fn adapter<'a>(&'a self, registry: &'a Records) -> LocalWorktrees<'a, Records> {
        LocalWorktrees::new(
            LocalScope {
                owner: OWNER,
                repository: &self.project.repo,
                checkout_root: &self.root,
            },
            registry,
        )
    }

    fn create(&self, mode: BranchMode) -> CreateCheckout<'_> {
        CreateCheckout {
            project: &self.project,
            name: BRANCH,
            path: &self.checkout,
            base: &self.base,
            mode,
        }
    }

    fn remove(&self) -> RemoveCheckout<'_> {
        RemoveCheckout {
            repo: &self.project.repo,
            path: &self.checkout,
            record: None,
            leaving_session: OWNER.session,
        }
    }

    fn record(&self) -> Record {
        Record {
            id: RECORD,
            project_id: OWNER.project,
            path: self.checkout.clone(),
            branch: BRANCH.into(),
            base_branch: "main".into(),
        }
    }

    fn add(&self) {
        git(
            &self.project.repo,
            &[
                "worktree",
                "add",
                "-b",
                BRANCH,
                self.checkout.to_str().expect("fixture path"),
                &self.base.commit,
            ],
        );
    }

    fn add_detached(&self) {
        git(
            &self.project.repo,
            &[
                "worktree",
                "add",
                "--detach",
                self.checkout.to_str().expect("fixture path"),
                &self.base.commit,
            ],
        );
    }

    fn branch(&self) -> Option<String> {
        let output = git_output(
            &self.project.repo,
            &["rev-parse", "--verify", "--quiet", "refs/heads/topic"],
        );
        match output.status {
            GitExit::Code(0) => Some(
                String::from_utf8(output.stdout)
                    .expect("fixture Git UTF-8")
                    .trim()
                    .into(),
            ),
            GitExit::Code(1) => None,
            other => panic!("unexpected Git exit {other:?}"),
        }
    }

    fn listed(&self) -> bool {
        git(&self.project.repo, &["worktree", "list", "--porcelain"])
            .lines()
            .any(|line| {
                line.strip_prefix("worktree ")
                    .is_some_and(|path| Path::new(path) == self.checkout)
            })
    }
}

#[test]
fn pinned_create_checks_out_exact_commit() {
    let fixture = Fixture::new();
    let registry = Records::default();
    fixture
        .adapter(&registry)
        .create_checkout(&fixture.create(BranchMode::Create))
        .expect("create pinned worktree");
    assert_eq!(
        fixture.branch().as_deref(),
        Some(fixture.base.commit.as_str())
    );
    assert_eq!(
        git(&fixture.checkout, &["rev-parse", "HEAD"]),
        fixture.base.commit
    );
}

#[test]
fn reuse_checks_out_existing_unchanged_branch() {
    let fixture = Fixture::new();
    git(
        &fixture.project.repo,
        &["branch", BRANCH, &fixture.base.commit],
    );
    let registry = Records::default();
    fixture
        .adapter(&registry)
        .create_checkout(&fixture.create(BranchMode::Reuse))
        .expect("reuse exact branch");
    assert_eq!(
        git(&fixture.checkout, &["symbolic-ref", "--short", "HEAD"]),
        BRANCH
    );
    assert_eq!(
        fixture.branch().as_deref(),
        Some(fixture.base.commit.as_str())
    );
}

#[test]
fn reuse_rejects_changed_tip_before_creating_checkout() {
    let fixture = Fixture::new();
    git(
        &fixture.project.repo,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "new tip",
        ],
    );
    git(&fixture.project.repo, &["branch", BRANCH, "HEAD"]);
    let actual = fixture.branch();
    let registry = Records::default();
    let error = fixture
        .adapter(&registry)
        .create_checkout(&fixture.create(BranchMode::Reuse))
        .expect_err("changed tip must refuse");
    assert!(error.to_string().contains("differs from selected commit"));
    assert!(!fixture.checkout.exists());
    assert_eq!(fixture.branch(), actual);
}

#[test]
fn stale_registration_fences_cargo_before_clearing_only_that_registration() {
    let fixture = Fixture::new();
    fixture.add();
    fs::remove_dir_all(&fixture.checkout).expect("remove disposable fixture directory");
    let record = fixture.record();
    let mut registry = Records {
        fail_cargo: true,
        ..Records::default()
    };
    let error = fixture
        .adapter(&registry)
        .clear_missing_registration(&record, &fixture.base.commit)
        .expect_err("failed Cargo cleanup retains registration");
    assert!(error.to_string().contains("Cargo target cleanup failed"));
    assert!(fixture.listed());
    registry.fail_cargo = false;
    fixture
        .adapter(&registry)
        .clear_missing_registration(&record, &fixture.base.commit)
        .expect("clear stale registration");
    assert!(!fixture.listed());
    assert_eq!(
        fixture.branch().as_deref(),
        Some(fixture.base.commit.as_str())
    );
    assert_eq!(
        registry
            .trace
            .borrow()
            .iter()
            .filter(|(event, _)| *event == "cargo")
            .count(),
        2
    );
}

#[test]
fn replacement_scopes_both_record_mutations_to_admitted_project_and_machine() {
    let fixture = Fixture::new();
    fixture.add();
    let record = fixture.record();
    let registry = Records::default();
    let id = fixture
        .adapter(&registry)
        .replace_record(Some(&record), &fixture.create(BranchMode::Reuse))
        .expect("replace scoped record");
    assert_eq!(id, NEW_RECORD);
    let mutations: Vec<_> = registry
        .trace
        .borrow()
        .iter()
        .copied()
        .filter(|(effect, _)| *effect != "acquire")
        .collect();
    assert_eq!(mutations, [("delete", OWNER), ("insert", OWNER)]);
    let mismatched = Record {
        project_id: Uuid::nil(),
        ..record
    };
    assert!(
        fixture
            .adapter(&registry)
            .replace_record(Some(&mismatched), &fixture.create(BranchMode::Reuse))
            .is_err()
    );
    assert_eq!(
        registry
            .trace
            .borrow()
            .iter()
            .filter(|(effect, _)| *effect == "delete")
            .count(),
        1
    );
}

#[test]
fn rollback_drops_new_branch_after_checkout_removal() {
    let fixture = Fixture::new();
    let registry = Records::default();
    let adapter = fixture.adapter(&registry);
    let request = fixture.create(BranchMode::Create);
    adapter
        .create_checkout(&request)
        .expect("create disposable worktree");
    adapter
        .rollback_checkout(&request)
        .expect("roll back new worktree");
    assert!(!fixture.listed());
    assert_eq!(fixture.branch(), None);
}

#[test]
fn rollback_reuse_preserves_preexisting_branch() {
    let fixture = Fixture::new();
    git(
        &fixture.project.repo,
        &["branch", BRANCH, &fixture.base.commit],
    );
    let registry = Records::default();
    let adapter = fixture.adapter(&registry);
    let request = fixture.create(BranchMode::Reuse);
    adapter
        .create_checkout(&request)
        .expect("checkout reused branch");
    adapter
        .rollback_checkout(&request)
        .expect("roll back reused checkout");
    assert!(!fixture.listed());
    assert_eq!(
        fixture.branch().as_deref(),
        Some(fixture.base.commit.as_str())
    );
}

#[test]
fn failed_post_add_verification_allows_scoped_rollback() {
    for mode in [BranchMode::Create, BranchMode::Reuse] {
        let fixture = Fixture::new();
        let registry = Records::default();
        let adapter = fixture.adapter(&registry);
        if mode == BranchMode::Reuse {
            git(
                &fixture.project.repo,
                &["branch", BRANCH, &fixture.base.commit],
            );
        }
        let prior_tip = fixture.branch();
        let request = fixture.create(mode);

        let error = adapter
            .create_checkout_with(&request, launch_git, |_, _| {
                assert!(fixture.listed());
                Err(refusal("Verification timed out"))
            })
            .expect_err("verification failure must reach the caller");
        assert!(error.0.contains("Verification timed out"));
        adapter
            .rollback_checkout(&request)
            .expect("roll back the checkout");

        assert!(!fixture.listed());
        assert!(!fixture.checkout.exists());
        assert_eq!(fixture.branch(), prior_tip);
    }
}

#[test]
fn completed_add_with_capture_error_allows_rollback() {
    let fixture = Fixture::new();
    let registry = Records::default();
    let adapter = fixture.adapter(&registry);
    let request = fixture.create(BranchMode::Create);

    let error = adapter
        .create_checkout_with(
            &request,
            |repo, args| {
                let (output, capture_failed) = launch_git(repo, args)?;
                assert_eq!(output.status, GitExit::Code(0));
                assert!(!capture_failed);
                Ok((output, true))
            },
            |_, _| panic!("capture failure must stop verification"),
        )
        .expect_err("capture error must reach the caller");
    assert!(error.0.contains("Git command output unavailable"));
    assert!(fixture.listed());
    adapter
        .rollback_checkout(&request)
        .expect("roll back the checkout");
    assert!(!fixture.listed());
    assert!(!fixture.checkout.exists());
    assert_eq!(fixture.branch(), None);
}

#[test]
fn partial_rollback_retries_without_discarding_current_branch_tip() {
    let fixture = Fixture::new();
    let registry = Records::default();
    let adapter = fixture.adapter(&registry);
    let request = fixture.create(BranchMode::Create);
    adapter
        .create_checkout(&request)
        .expect("create disposable worktree");
    git(
        &fixture.project.repo,
        &[
            "worktree",
            "remove",
            fixture.checkout.to_str().expect("fixture path"),
        ],
    );
    adapter
        .rollback_checkout(&request)
        .expect("complete an interrupted rollback");
    adapter
        .rollback_checkout(&request)
        .expect("already rolled back");
    assert!(!fixture.listed());
    assert_eq!(fixture.branch(), None);

    adapter
        .create_checkout_with(&request, launch_git, |_, _| {
            Err(refusal("Verification timed out"))
        })
        .expect_err("verification failed after creating another checkout");
    git(
        &fixture.project.repo,
        &[
            "worktree",
            "remove",
            fixture.checkout.to_str().expect("fixture path"),
        ],
    );
    git(
        &fixture.project.repo,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--allow-empty",
            "-m",
            "new tip",
        ],
    );
    git(&fixture.project.repo, &["branch", "-f", BRANCH, "HEAD"]);
    let changed = fixture.branch();
    assert_ne!(changed.as_deref(), Some(fixture.base.commit.as_str()));
    assert!(adapter.rollback_checkout(&request).is_err());
    assert_eq!(fixture.branch(), changed);
}

#[test]
fn unregistered_local_checkout_removes_only_itself_and_preserves_branch() {
    let fixture = Fixture::new();
    fixture.add();
    let registry = Records::default();
    fixture
        .adapter(&registry)
        .remove_checkout(&fixture.remove())
        .expect("verified local same-repo checkout");
    assert!(!fixture.checkout.exists());
    assert!(!fixture.listed());
    assert_eq!(
        fixture.branch().as_deref(),
        Some(fixture.base.commit.as_str())
    );
    assert!(fixture.project.repo.exists());
}

#[test]
fn removal_rejects_mismatched_local_identity() {
    let fixture = Fixture::new();
    fixture.add();
    let registry = Records::default();
    let mut adapter = fixture.adapter(&registry);
    adapter.scope.owner.machine = Uuid::nil();
    let error = adapter
        .remove_checkout(&fixture.remove())
        .expect_err("incorrect local identity");
    assert!(error.to_string().contains("scope mismatch"));
    assert!(fixture.listed());
}

#[test]
fn removal_rejects_worktree_from_another_repository() {
    let fixture = Fixture::new();
    let other = Fixture::new();
    fixture.add();
    let registry = Records::default();
    let request = RemoveCheckout {
        repo: &other.project.repo,
        ..fixture.remove()
    };
    let error = fixture
        .adapter(&registry)
        .remove_checkout(&request)
        .expect_err("wrong repository candidate");
    assert!(error.to_string().contains("repository mismatch"));
    assert!(fixture.listed());
}

#[test]
fn removal_refuses_occupied_checkout_before_git_effect() {
    let fixture = Fixture::new();
    fixture.add_detached();
    let registry = Records {
        access: Access::Occupied,
        ..Records::default()
    };
    let error = fixture
        .adapter(&registry)
        .remove_checkout(&fixture.remove())
        .expect_err("occupied checkout");
    assert!(error.to_string().contains("checkout is occupied"));
    assert!(fixture.listed());
    assert!(fixture.checkout.is_dir());
}

#[test]
fn removal_lookup_error_leaves_checkout_in_place() {
    let fixture = Fixture::new();
    fixture.add_detached();
    let registry = Records {
        access: Access::Unavailable,
        ..Records::default()
    };
    let error = fixture
        .adapter(&registry)
        .remove_checkout(&fixture.remove())
        .expect_err("unproved occupancy");
    assert!(error.to_string().contains("checkout occupancy unavailable"));
    assert!(fixture.listed());
    assert!(fixture.checkout.is_dir());
}

#[test]
fn removal_of_already_absent_checkout_is_a_verified_noop() {
    let fixture = Fixture::new();
    let registry = Records::default();
    fixture
        .adapter(&registry)
        .remove_checkout(&fixture.remove())
        .expect("confirmed absent checkout");
    assert!(!fixture.listed());
    assert!(!fixture.checkout.exists());
    assert_eq!(registry.trace.borrow().as_slice(), [("acquire", OWNER)]);
}
