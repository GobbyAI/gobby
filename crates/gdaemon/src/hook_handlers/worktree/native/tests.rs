use std::{cell::RefCell, ffi::OsString, fs, path::PathBuf, time::Duration};

use gobby_core::git_child::{GitExit, GitOutput, run_git};
use tempfile::TempDir;

use super::*;
use crate::hook_handlers::worktree::{
    BranchMode, CreateProject, PinnedBase, Recovery, Stage, WitnessUpdate,
};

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
    trace: RefCell<Vec<(&'static str, Owner)>>,
}

impl Default for Records {
    fn default() -> Self {
        Self {
            access: Access::Vacant,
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
        Ok(())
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

thread_local! {
    /// The home every test Git call gets, removed when its test's thread ends.
    static GIT_HOME: TempDir = tempfile::tempdir().expect("an isolated Git home");
}

/// The test build's environment for `launch_git`: the operator's Git configuration is never read.
pub(super) fn git_environment() -> ProviderEnvironment {
    let mut environment: ProviderEnvironment = std::env::vars_os()
        .filter(|(name, _)| !name.as_encoded_bytes().starts_with(b"GIT_"))
        .collect();
    let home = GIT_HOME.with(|home| home.path().to_owned());
    environment.insert("XDG_CONFIG_HOME".into(), home.join("xdg").into());
    environment.insert("HOME".into(), home.into());
    environment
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
fn missing_checkout_outside_the_root_is_replaced_while_a_session_is_bound_to_it() {
    let fixture = Fixture::new();
    let outside = fixture.scratch().join("elsewhere");
    let old = outside.to_str().expect("fixture path");
    git(
        &fixture.project.repo,
        &["worktree", "add", "-b", BRANCH, old, &fixture.base.commit],
    );
    fs::remove_dir_all(&outside).expect("remove disposable fixture directory");
    let registry = Records {
        access: Access::Occupied,
        ..Records::default()
    };
    let adapter = fixture.adapter(&registry);
    adapter
        .clear_missing_branch(BRANCH, &fixture.base.commit)
        .expect("Python releases a missing checkout wherever it was");
    let request = fixture.create(BranchMode::Reuse);
    adapter
        .create_checkout(&request)
        .expect("Python creates without asking who was bound to the old one");
    let stale = Record {
        path: outside,
        ..fixture.record()
    };
    let id = adapter
        .replace_record(Some(&stale), &request)
        .expect("the old row is replaced");
    assert_eq!(id, NEW_RECORD);
    assert!(fixture.listed());
}

#[test]
fn clearing_a_branch_leaves_another_missing_checkout_registered() {
    let fixture = Fixture::new();
    fixture.add();
    let other = fixture.root.join("other");
    git(
        &fixture.project.repo,
        &[
            "worktree",
            "add",
            "-b",
            "other",
            other.to_str().expect("fixture path"),
            &fixture.base.commit,
        ],
    );
    for checkout in [&fixture.checkout, &other] {
        fs::remove_dir_all(checkout).expect("remove disposable fixture directory");
    }
    let registry = Records::default();
    fixture
        .adapter(&registry)
        .clear_missing_branch("other", &fixture.base.commit)
        .expect("clear the named branch only");
    assert!(fixture.listed());
    let listed = git(&fixture.project.repo, &["worktree", "list", "--porcelain"]);
    assert!(!listed.contains("refs/heads/other"), "{listed}");
}

#[test]
fn a_git_call_past_its_deadline_names_the_seconds() {
    let fixture = Fixture::new();
    let error = run_git_child(
        &fixture.project.repo,
        &["-c", "alias.wait=!sleep 30", "wait"],
        Duration::from_secs(1),
        git_environment(),
    )
    .expect_err("the call outlives its deadline");
    assert_eq!(error.0, "Git command timed out after 1s");
}

#[test]
fn clearing_a_branch_preserves_a_present_linked_or_moved_checkout() {
    let fixture = Fixture::new();
    fixture.add();
    let registry = Records::default();
    let adapter = fixture.adapter(&registry);
    let commit = &fixture.base.commit;
    let refused = |commit: &str| {
        let error = adapter
            .clear_missing_branch(BRANCH, commit)
            .expect_err("the registration must stay");
        assert!(fixture.listed());
        error.0
    };
    let present = "Branch checkout is still present; registration was preserved";
    assert_eq!(refused(commit), present);

    let moved = fixture.scratch().join("moved");
    fs::rename(&fixture.checkout, &moved).expect("move the fixture checkout");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&moved, &fixture.checkout).expect("a link in its place");
        assert_eq!(refused(commit), "Checkout path is not a directory");
        fs::remove_file(&fixture.checkout).expect("remove the link");
    }

    assert_eq!(
        refused(&"0".repeat(40)),
        "Branch registration differs from the selected commit or is locked"
    );
}

#[test]
fn a_linked_worktree_project_creates_rolls_back_and_never_removes_the_primary() {
    let fixture = Fixture::new();
    let linked = fixture.scratch().join("linked");
    let path = linked.to_str().expect("fixture path");
    git(
        &fixture.project.repo,
        &["worktree", "add", "-b", "linked", path],
    );
    let project = CreateProject {
        repo: linked.clone(),
        project_id: Some(OWNER.project),
    };
    let registry = Records::default();
    let adapter = LocalWorktrees::new(
        LocalScope {
            owner: OWNER,
            repository: &linked,
            checkout_root: fixture.scratch(),
        },
        &registry,
    );
    let request = CreateCheckout {
        project: &project,
        ..fixture.create(BranchMode::Create)
    };
    adapter
        .create_checkout(&request)
        .expect("Python creates from a linked worktree");
    assert!(fixture.listed());
    adapter
        .rollback_checkout(&request)
        .expect("and rolls the new checkout back");
    assert!(!fixture.listed());
    assert_eq!(fixture.branch(), None);

    let error = adapter
        .remove_checkout(&RemoveCheckout {
            repo: &linked,
            path: &fixture.project.repo,
            ..fixture.remove()
        })
        .expect_err("the primary checkout is never removed");
    assert_eq!(error.0, "Primary checkout cannot be mutated");
    assert!(fixture.project.repo.join(".git").is_dir());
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
fn rollback_works_from_another_adapter_than_the_create() {
    let fixture = Fixture::new();
    let registry = Records::default();
    let request = fixture.create(BranchMode::Create);
    fixture
        .adapter(&registry)
        .create_checkout(&request)
        .expect("create disposable worktree");
    fixture
        .adapter(&registry)
        .rollback_checkout(&request)
        .expect("roll back through a second adapter");
    assert!(!fixture.listed());
    assert!(!fixture.checkout.exists());
    assert_eq!(fixture.branch(), None);
}

#[test]
fn rollback_removes_a_checkout_that_setup_wrote_files_into() {
    let fixture = Fixture::new();
    let registry = Records::default();
    let adapter = fixture.adapter(&registry);
    let request = fixture.create(BranchMode::Create);
    adapter
        .create_checkout(&request)
        .expect("create disposable worktree");
    fs::write(fixture.checkout.join("setup.json"), "{}").expect("a setup file");
    adapter
        .rollback_checkout(&request)
        .expect("roll back past an untracked file");
    assert!(!fixture.listed());
    assert!(!fixture.checkout.exists());
    assert_eq!(fixture.branch(), None);
}

#[test]
fn missing_checkout_without_a_record_is_cleared_by_branch_unless_locked() {
    for locked in [false, true] {
        let fixture = Fixture::new();
        fixture.add();
        if locked {
            let checkout = fixture.checkout.to_str().expect("fixture path");
            git(&fixture.project.repo, &["worktree", "lock", checkout]);
        }
        fs::remove_dir_all(&fixture.checkout).expect("remove disposable fixture directory");
        let registry = Records::default();
        let cleared = fixture
            .adapter(&registry)
            .clear_missing_branch(BRANCH, &fixture.base.commit);
        assert_eq!(fixture.listed(), locked);
        assert_eq!(cleared.is_err(), locked);
        assert_eq!(
            fixture.branch().as_deref(),
            Some(fixture.base.commit.as_str())
        );
    }
}

#[test]
fn refused_create_preserves_the_checkout_and_branch_already_there() {
    for mode in [BranchMode::Create, BranchMode::Reuse] {
        let fixture = Fixture::new();
        fixture.add();
        let registry = Records::default();
        let error = fixture
            .adapter(&registry)
            .create_checkout(&fixture.create(mode))
            .expect_err("the path is already a checkout");
        assert_eq!(
            error.0,
            format!("Path already exists: {}", fixture.checkout.display())
        );
        assert!(fixture.listed());
        assert!(fixture.checkout.is_dir());
        assert_eq!(
            fixture.branch().as_deref(),
            Some(fixture.base.commit.as_str())
        );
    }
}

#[test]
fn failed_post_add_verification_rolls_back_and_answers_as_python() {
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
        let request = fixture.create(mode);

        let error = adapter
            .create_checkout_with(&request, launch_git, |_, _| {
                assert!(fixture.listed());
                Err(refusal("Verification timed out"))
            })
            .expect_err("verification failure must reach the caller");
        assert_eq!(error.0, "Destination branch moved after fork selection");
        assert!(!fixture.listed());
        assert!(!fixture.checkout.exists());
        assert_eq!(
            fixture.branch().as_deref(),
            Some(fixture.base.commit.as_str())
        );
    }
}

#[test]
fn a_branch_that_moves_during_create_keeps_its_commit_and_loses_the_checkout() {
    for mode in [BranchMode::Create, BranchMode::Reuse] {
        let fixture = Fixture::new();
        let repo = &fixture.project.repo;
        let base = fixture.base.commit.as_str();
        if mode == BranchMode::Reuse {
            git(repo, &["branch", BRANCH, base]);
        }
        let tree = format!("{base}^{{tree}}");
        let moved = git(
            repo,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit-tree",
                &tree,
                "-p",
                base,
                "-m",
                "moved",
            ],
        );
        let registry = Records::default();
        let error = fixture
            .adapter(&registry)
            .create_checkout_with(&fixture.create(mode), launch_git, |_, reference| {
                git(repo, &["update-ref", reference, &moved]);
                Err(refusal("Created checkout differs from selected commit"))
            })
            .expect_err("the branch moved");
        assert_eq!(error.0, "Destination branch moved after fork selection");
        assert!(!fixture.listed());
        assert!(!fixture.checkout.exists());
        assert_eq!(fixture.branch(), Some(moved));
    }
}

#[test]
fn a_create_git_refuses_answers_with_its_error_text() {
    let fixture = Fixture::new();
    let elsewhere = fixture.root.join("elsewhere");
    git(
        &fixture.project.repo,
        &[
            "worktree",
            "add",
            "-b",
            BRANCH,
            elsewhere.to_str().expect("fixture path"),
            &fixture.base.commit,
        ],
    );
    let registry = Records::default();
    let error = fixture
        .adapter(&registry)
        .create_checkout(&fixture.create(BranchMode::Reuse))
        .expect_err("the branch is checked out elsewhere");
    assert!(
        error.0.starts_with("Failed to create worktree: ") && error.0.contains("fatal: "),
        "{error}"
    );
    assert!(!fixture.listed());
    assert!(elsewhere.is_dir());
}

#[test]
fn completed_add_with_capture_error_rolls_back() {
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
    assert!(!fixture.listed());
    assert!(!fixture.checkout.exists());
    assert_eq!(
        fixture.branch().as_deref(),
        Some(fixture.base.commit.as_str())
    );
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
        .create_checkout(&request)
        .expect("create another disposable worktree");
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
fn removal_without_a_record_preserves_the_checkout_as_python_does() {
    let fixture = Fixture::new();
    fixture.add();
    let registry = Records::default();
    let error = fixture
        .adapter(&registry)
        .remove_checkout(&fixture.remove())
        .expect_err("Python refuses branch deletion without a stored base");
    assert!(error.0.contains("no base_branch was provided"), "{error}");
    assert!(fixture.checkout.is_dir());
    assert!(fixture.listed());
    assert_eq!(
        fixture.branch().as_deref(),
        Some(fixture.base.commit.as_str())
    );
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

impl Fixture {
    /// The temp folder outside the managed root, for markers and isolated homes.
    fn scratch(&self) -> &Path {
        self.project
            .repo
            .parent()
            .expect("fixture repository parent")
    }

    fn commit_in(&self, folder: &Path, message: &str) -> String {
        git(
            folder,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--allow-empty",
                "-m",
                message,
            ],
        );
        git(folder, &["rev-parse", "HEAD"])
    }

    fn remove_recorded<'a>(&'a self, record: &'a Record) -> RemoveCheckout<'a> {
        RemoveCheckout {
            record: Some(record),
            ..self.remove()
        }
    }
}

#[test]
fn every_git_call_gets_the_deadline_python_gives_it() {
    let path = "/managed/topic";
    let calls: [(&[&str], u64); 10] = [
        (&["worktree", "add", "-b", BRANCH, "--", path, "abc"], 60),
        (&["worktree", "add", "--", path, BRANCH], 60),
        (&["worktree", "remove", "--force", "--", path], 240),
        (&["worktree", "remove", "--", path], 10),
        (&["rev-parse", "--verify", "HEAD"], 30),
        (
            &["rev-parse", "--verify", "--quiet", "refs/heads/topic"],
            30,
        ),
        (&["cat-file", "-e", "abc^{commit}"], 30),
        (
            &[
                "merge-base",
                "--is-ancestor",
                "refs/heads/topic",
                "refs/heads/main",
            ],
            10,
        ),
        (&["branch", "-D", BRANCH], 10),
        (&["worktree", "list", "--porcelain", "-z"], 5),
    ];
    for (args, seconds) in calls {
        assert_eq!(deadline_for(args), Duration::from_secs(seconds), "{args:?}");
    }
}

#[cfg(unix)]
#[test]
fn repository_hooks_run_with_terminal_prompts_off() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let marker = fixture.scratch().join("hook-ran");
    let hook = fixture.project.repo.join(".git/hooks/post-checkout");
    fs::create_dir_all(hook.parent().expect("hooks folder")).expect("hooks folder");
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\nprintf '%s' \"$GIT_TERMINAL_PROMPT\" > '{}'\n",
            marker.display()
        ),
    )
    .expect("repository hook");
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).expect("executable hook");
    let registry = Records::default();

    fixture
        .adapter(&registry)
        .create_checkout(&fixture.create(BranchMode::Create))
        .expect("checkout created");

    assert_eq!(
        fs::read_to_string(&marker).expect("the repository hook ran, as under Python"),
        "0"
    );
}

#[test]
fn global_config_filters_run_as_under_python() {
    let fixture = Fixture::new();
    let repo = &fixture.project.repo;
    let home = fixture.scratch().join("home");
    fs::create_dir_all(home.join("xdg")).expect("isolated home");
    fs::write(
        home.join(".gitconfig"),
        "[filter \"upper\"]\n\tsmudge = tr a-z A-Z\n\tclean = cat\n",
    )
    .expect("isolated global config");
    fs::write(repo.join(".gitattributes"), "*.txt filter=upper\n").expect("attributes");
    fs::write(repo.join("note.txt"), "hello\n").expect("tracked file");
    git(repo, &["add", ".gitattributes", "note.txt"]);
    let commit = fixture.commit_in(repo, "filtered");
    let mut environment = ProviderEnvironment::new();
    if let Some(path) = std::env::var_os("PATH") {
        environment.insert("PATH".into(), path);
    }
    environment.insert("HOME".into(), home.clone().into());
    environment.insert("XDG_CONFIG_HOME".into(), home.join("xdg").into());
    let checkout = fixture.checkout.to_str().expect("fixture path");

    let (output, _) = run_git_child(
        repo,
        &["worktree", "add", "-b", BRANCH, "--", checkout, &commit],
        ADD_DEADLINE,
        environment,
    )
    .expect("Git runs");

    assert_eq!(output.status, GitExit::Code(0));
    assert_eq!(
        fs::read_to_string(fixture.checkout.join("note.txt")).expect("checked-out file"),
        "HELLO\n"
    );
}

#[test]
fn first_checkout_for_a_repository_creates_its_parent_folder() {
    let fixture = Fixture::new();
    let checkout = fixture.root.join("repo").join(BRANCH);
    let request = CreateCheckout {
        path: &checkout,
        ..fixture.create(BranchMode::Create)
    };
    let registry = Records::default();

    fixture
        .adapter(&registry)
        .create_checkout(&request)
        .expect("Python makes the parent folder before it adds the worktree");

    assert!(checkout.is_dir());
}

#[test]
fn removal_forces_a_dirty_checkout_and_deletes_its_merged_branch() {
    let fixture = Fixture::new();
    fixture.add();
    fs::write(fixture.checkout.join("scratch.txt"), "untracked").expect("dirty checkout");
    let record = fixture.record();
    let registry = Records::default();

    fixture
        .adapter(&registry)
        .remove_checkout(&fixture.remove_recorded(&record))
        .expect("Python removes with --force and deletes the merged branch");

    assert!(!fixture.checkout.exists());
    assert!(!fixture.listed());
    assert_eq!(fixture.branch(), None);
}

#[test]
fn removal_preserves_an_unmerged_branch_and_its_checkout() {
    let fixture = Fixture::new();
    fixture.add();
    let tip = fixture.commit_in(&fixture.checkout, "unmerged work");
    let record = fixture.record();
    let registry = Records::default();

    let error = fixture
        .adapter(&registry)
        .remove_checkout(&fixture.remove_recorded(&record))
        .expect_err("Python refuses to delete an unmerged branch");

    assert!(error.0.contains("it is not merged into 'main'"), "{error}");
    assert!(fixture.checkout.is_dir());
    assert!(fixture.listed());
    assert_eq!(fixture.branch().as_deref(), Some(tip.as_str()));
}

#[test]
fn removal_preserves_a_detached_checkout_without_a_record() {
    let fixture = Fixture::new();
    fixture.add_detached();
    let registry = Records::default();

    let error = fixture
        .adapter(&registry)
        .remove_checkout(&fixture.remove())
        .expect_err("Python preserves a detached checkout");

    assert!(
        error.0.contains("detached; worktree was preserved"),
        "{error}"
    );
    assert!(fixture.checkout.is_dir());
    assert!(fixture.listed());
}

#[test]
fn removal_refuses_a_remote_style_base() {
    let fixture = Fixture::new();
    fixture.add();
    let record = Record {
        base_branch: "origin/main".into(),
        ..fixture.record()
    };
    let registry = Records::default();

    let error = fixture
        .adapter(&registry)
        .remove_checkout(&fixture.remove_recorded(&record))
        .expect_err("a remote-style base cannot prove local merge state");

    assert!(error.0.contains("remote-style base branch"), "{error}");
    assert!(fixture.checkout.is_dir());
    assert!(fixture.listed());
}

#[test]
fn failed_forced_removal_falls_back_as_python_does() {
    let fixture = Fixture::new();
    fixture.add();
    git(
        &fixture.project.repo,
        &[
            "worktree",
            "lock",
            fixture.checkout.to_str().expect("fixture path"),
        ],
    );
    let record = fixture.record();
    let registry = Records::default();

    fixture
        .adapter(&registry)
        .remove_checkout(&fixture.remove_recorded(&record))
        .expect_err("a locked registration survives the fallback");

    assert!(
        !fixture.checkout.exists(),
        "Python deletes the folder itself"
    );
    assert!(fixture.listed(), "the locked registration stays");
    assert_eq!(
        fixture.branch().as_deref(),
        Some(fixture.base.commit.as_str())
    );
}

const KEY: &str = "fixture-key";

/// A fixture checkout created by a keyed first run that published its witness under
/// `witnesses`, with its row stage recorded when `row`.
fn witnessed(fixture: &Fixture, registry: &Records, witnesses: &Path, row: bool) {
    let adapter = fixture.adapter(registry);
    let request = fixture.create(BranchMode::Create);
    let first = Recovery {
        spool_key: KEY,
        detached_replay: false,
        witnesses,
    };
    adapter
        .create_witnessed_checkout(&request, Some(&first))
        .expect("a witnessed checkout");
    if row {
        adapter
            .record_witness(&request, &first, WitnessUpdate::Done(Stage::Row))
            .expect("the row stage is recorded");
    }
}

fn witness_files(witnesses: &Path) -> Vec<PathBuf> {
    fs::read_dir(witnesses)
        .expect("a readable witness folder")
        .map(|entry| entry.expect("a folder entry").path())
        .collect()
}

/// Plan §3: a witnessed checkout whose Git registration is locked opens no recovery, so
/// neither adoption (`row` pending) nor continuation (`row` recorded) proceeds. Returns the
/// unlocked open's row stage, the locked open's refusal and the witnesses left after it.
fn open_after_locking(row: bool) -> (bool, String, usize) {
    let fixture = Fixture::new();
    let registry = Records::default();
    let folder = tempfile::tempdir().expect("an isolated witness root");
    let witnesses = folder
        .path()
        .canonicalize()
        .expect("a canonical witness root")
        .join("witnesses");
    witnessed(&fixture, &registry, &witnesses, row);
    let request = fixture.create(BranchMode::Create);
    let replay = Recovery {
        spool_key: KEY,
        detached_replay: true,
        witnesses: &witnesses,
    };
    let adapter = fixture.adapter(&registry);
    let held = adapter
        .open_recovery(&request, &replay)
        .expect("an unlocked registration opens")
        .expect("a witness");
    let unlocked_row = held.stages().row;
    drop(held);

    let checkout = fixture.checkout.to_str().expect("fixture path");
    git(&fixture.project.repo, &["worktree", "lock", checkout]);
    let Err(error) = adapter.open_recovery(&request, &replay) else {
        panic!("a locked registration opens no recovery");
    };
    (unlocked_row, error.0, witness_files(&witnesses).len())
}

#[test]
fn a_locked_registration_refuses_adoption() {
    let (unlocked_row, refusal, witnesses) = open_after_locking(false);
    assert!(!unlocked_row, "an adoption witness has no row yet");
    assert_eq!(refusal, "Checkout registration is ambiguous or locked");
    assert_eq!(witnesses, 1, "the witness stays");
}

#[test]
fn a_locked_registration_refuses_continuation() {
    let (unlocked_row, refusal, witnesses) = open_after_locking(true);
    assert!(unlocked_row, "a continuation witness has its row");
    assert_eq!(refusal, "Checkout registration is ambiguous or locked");
    assert_eq!(witnesses, 1, "the witness stays");
}

/// An expired witness authorizes nothing: the next locked access unlinks it.
#[test]
fn an_expired_witness_is_unlinked_at_the_next_locked_access() {
    let fixture = Fixture::new();
    let registry = Records::default();
    let folder = tempfile::tempdir().expect("an isolated witness root");
    let witnesses = folder
        .path()
        .canonicalize()
        .expect("a canonical witness root")
        .join("witnesses");
    witnessed(&fixture, &registry, &witnesses, false);
    let [file] = witness_files(&witnesses)
        .try_into()
        .expect("one published witness");
    let mut witness: serde_json::Value =
        serde_json::from_slice(&fs::read(&file).expect("a readable witness")).expect("JSON");
    witness["created_at"] = serde_json::json!(
        (chrono::Utc::now() - chrono::TimeDelta::hours(25))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    );
    fs::write(&file, serde_json::to_vec(&witness).expect("JSON")).expect("an aged witness");
    let replay = Recovery {
        spool_key: KEY,
        detached_replay: true,
        witnesses: &witnesses,
    };

    let opened = fixture
        .adapter(&registry)
        .open_recovery(&fixture.create(BranchMode::Create), &replay)
        .expect("an expired witness is no error");

    assert!(opened.is_none(), "an expired witness opens no recovery");
    assert!(
        witness_files(&witnesses).is_empty(),
        "the expired witness was unlinked"
    );
}

/// Disposition (a): a create whose witness publication is uncertain fails closed. Git's add is
/// undone, so the witness that may remain names a checkout instance that no longer exists: the
/// next locked access refuses it, and so does any later access after a fresh checkout at the
/// same path.
#[test]
#[cfg(unix)]
fn an_uncertain_publication_fails_the_create_closed() {
    let fixture = Fixture::new();
    let registry = Records::default();
    let folder = tempfile::tempdir().expect("an isolated witness root");
    let witnesses = folder
        .path()
        .canonicalize()
        .expect("a canonical witness root")
        .join("witnesses");
    let adapter = fixture.adapter(&registry);
    let first = Recovery {
        spool_key: KEY,
        detached_replay: false,
        witnesses: &witnesses,
    };

    let error = adapter
        .create_publishing(
            &fixture.create(BranchMode::Create),
            Some(&first),
            |_| Err(refusal("Witness folder could not be synced")),
            |_, _| Err(refusal("Witness could not be removed")),
        )
        .expect_err("an uncertain publication fails the create");

    assert_eq!(
        error.0,
        "Recovery witness publication is uncertain, so the checkout was undone: \
         Witness folder could not be synced; Witness could not be removed"
    );
    assert!(!fixture.listed(), "the add was undone");
    assert!(!fixture.checkout.exists(), "the checkout is gone");
    assert_eq!(witness_files(&witnesses).len(), 1, "the witness may remain");
    let replay = Recovery {
        spool_key: KEY,
        detached_replay: true,
        witnesses: &witnesses,
    };
    let request = fixture.create(BranchMode::Reuse);
    assert!(
        adapter.open_recovery(&request, &replay).is_err(),
        "the remaining witness opens no recovery"
    );

    adapter
        .create_checkout(&request)
        .expect("a fresh checkout at the same path");
    let Err(refused) = adapter.open_recovery(&request, &replay) else {
        panic!("a fresh checkout is another instance");
    };
    assert_eq!(refused.0, "Checkout instance differs from its witness");
}
