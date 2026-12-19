//! Dormant local Git and registry operations behind the worktree hook ports.

use std::{
    ffi::OsString,
    fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

use gobby_core::{
    child::{
        Capture, ChildSpec, EnvPolicy, LeaderExit, ProviderEnvironment, RunOutcome, RunSpec,
        run_blocking,
    },
    deployment::resolve_user_path,
    git_child::{GitExit, GitOutput},
};
use rustix::fs::{Access, access};
use uuid::Uuid;

use super::{BranchMode, CreateCheckout, Effect, Record, RemoveCheckout, WorktreeFailure};
use crate::nodes::agents::removal_lock::RemovalLock;

/// Project and machine identities obtained during admission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Owner {
    pub project: Uuid,
    pub machine: Uuid,
    pub session: Option<Uuid>,
}

/// The repository and checkout directory selected by the admitted project.
#[derive(Clone, Copy)]
pub struct LocalScope<'a> {
    pub owner: Owner,
    pub repository: &'a Path,
    pub checkout_root: &'a Path,
}

/// Hold a current ownership and occupancy decision until the filesystem effect completes.
pub trait Registry {
    type Permit<'a>
    where
        Self: 'a;

    /// Refuse foreign, occupied, or unverifiable paths. An absent expected ID
    /// still requires current ownership and occupancy checks by canonical path.
    fn acquire<'a>(
        &'a self,
        owner: Owner,
        path: &Path,
        expected: Option<Uuid>,
    ) -> Effect<Self::Permit<'a>>;

    fn clean_cargo(&self, owner: Owner, record: &Record) -> Effect<()>;
    /// Replace the expected scoped row and insert the new checkout atomically.
    fn replace(
        &self,
        owner: Owner,
        existing: Option<&Record>,
        request: &CreateCheckout<'_>,
    ) -> Effect<Uuid>;
}

/// Git runs as it does under Python: the daemon's environment and the user's and repository's
/// configuration apply, hooks and filters included. Only terminal prompts are off.
pub struct LocalWorktrees<'a, R> {
    scope: LocalScope<'a>,
    registry: &'a R,
}

impl<'a, R: Registry> LocalWorktrees<'a, R> {
    pub fn new(scope: LocalScope<'a>, registry: &'a R) -> Self {
        Self { scope, registry }
    }

    /// Run on the checkout effect worker, which owns blocking Git and filesystem I/O.
    pub fn create_checkout(&self, request: &CreateCheckout<'_>) -> Effect<()> {
        self.create_checkout_with(request, launch_git, |repo, reference| {
            let created = registration(repo, request.path)?
                .ok_or_else(|| refusal("Created checkout registration is unavailable"))?;
            let head = checkout_head(repo, request.path, &created)?;
            if created.branch.as_deref() != Some(reference) || head != request.base.commit {
                return Err(refusal("Created checkout differs from selected commit"));
            }
            Ok(())
        })
    }

    fn create_checkout_with(
        &self,
        request: &CreateCheckout<'_>,
        add: impl FnOnce(&Path, &[&str]) -> Effect<(GitOutput, bool)>,
        verify: impl FnOnce(&Path, &str) -> Effect<()>,
    ) -> Effect<()> {
        self.check_create_request(request)?;
        let _lock = checkout_lock(request.path)?;
        let _permit = self
            .registry
            .acquire(self.scope.owner, request.path, None)?;
        let repo = self.scope.repository;
        let reference = branch_ref(repo, request.name)?;
        let new_branch = request.mode == BranchMode::Create;
        if path_exists(request.path)? || registration(repo, request.path)?.is_some() {
            return Err(refusal("Checkout path is already in use"));
        }
        let tip = branch_tip(repo, &reference)?;
        if new_branch && tip.is_some() {
            return Err(refusal("Branch already exists"));
        }
        if !new_branch && tip.as_deref() != Some(request.base.commit.as_str()) {
            return Err(refusal("Existing branch differs from selected commit"));
        }
        checked_git(
            repo,
            &[
                "cat-file",
                "-e",
                &format!("{}^{{commit}}", request.base.commit),
            ],
        )?;
        if let Some(parent) = request.path.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| WorktreeFailure(format!("Error creating worktree: {error}")))?;
        }
        self.check_create_request(request)?;
        let path = path_text(request.path)?;
        let (output, capture_failed) = if new_branch {
            add(
                repo,
                &[
                    "worktree",
                    "add",
                    "-b",
                    request.name,
                    "--",
                    path,
                    &request.base.commit,
                ],
            )?
        } else {
            add(repo, &["worktree", "add", "--", path, request.name])?
        };
        if output.status != GitExit::Code(0) {
            return Err(refusal("Git could not add the worktree"));
        }
        let verified = if capture_failed {
            Err(refusal("Git command output unavailable"))
        } else {
            verify(repo, &reference)
                .map_err(|_| refusal("Destination branch moved after fork selection"))
        };
        // Git has already changed the repository, so a failure here undoes the add.
        verified.map_err(
            |error| match self.roll_back(request, &reference, remove_unforced) {
                Ok(()) => error,
                Err(cleanup) => WorktreeFailure(format!("{error}; cleanup failed: {cleanup}")),
            },
        )
    }

    pub fn clear_missing_registration(&self, record: &Record, commit: &str) -> Effect<()> {
        self.check_record(record)?;
        commit_id(commit)?;
        let _lock = checkout_lock(&record.path)?;
        let _permit = self
            .registry
            .acquire(self.scope.owner, &record.path, Some(record.id))?;
        let repo = self.scope.repository;
        let reference = branch_ref(repo, &record.branch)?;
        if path_exists(&record.path)? {
            return Err(refusal("Branch checkout is still present"));
        }
        let Some(entry) = registration(repo, &record.path)? else {
            return Ok(());
        };
        if entry.branch.as_deref() != Some(reference.as_str()) || entry.head != commit {
            return Err(refusal("Branch registration differs from selected commit"));
        }
        self.registry.clean_cargo(self.scope.owner, record)?;
        self.check_record(record)?;
        if path_exists(&record.path)? || registration(repo, &record.path)?.as_ref() != Some(&entry)
        {
            return Err(refusal("Branch registration changed during cleanup"));
        }
        remove_registration(repo, &record.path, GIT_DEADLINE)
    }

    /// Release the missing, unlocked checkout that still holds `name` at `commit`, with or
    /// without a record: Python's `remove_missing_branch_registration` (`_lifecycle.py:67-92`).
    pub fn clear_missing_branch(&self, name: &str, commit: &str) -> Effect<()> {
        commit_id(commit)?;
        let repo = self.scope.repository;
        self.scope.check_repo(repo)?;
        let reference = branch_ref(repo, name)?;
        let Some(entry) = branch_registration(repo, &reference)? else {
            return Ok(());
        };
        let check = |entry: &Registration| {
            if path_exists(&entry.path)? {
                return Err(refusal(
                    "Branch checkout is still present; registration was preserved",
                ));
            }
            if entry.locked || entry.head != commit {
                return Err(refusal(
                    "Branch registration differs from the selected commit or is locked",
                ));
            }
            Ok(())
        };
        check(&entry)?;
        self.scope.check_path(&entry.path)?;
        let _lock = checkout_lock(&entry.path)?;
        let _permit = self.registry.acquire(self.scope.owner, &entry.path, None)?;
        if branch_registration(repo, &reference)?.as_ref() != Some(&entry) {
            return Err(refusal("Branch registration changed during cleanup"));
        }
        check(&entry)?;
        remove_registration(repo, &entry.path, GIT_DEADLINE)
    }

    pub fn replace_record(
        &self,
        existing: Option<&Record>,
        request: &CreateCheckout<'_>,
    ) -> Effect<Uuid> {
        self.check_create_request(request)?;
        let _lock = checkout_lock(request.path)?;
        let expected_id = existing
            .filter(|record| record.path == request.path)
            .map(|record| record.id);
        let _permit = self
            .registry
            .acquire(self.scope.owner, request.path, expected_id)?;
        let repo = self.scope.repository;
        let expected = branch_ref(repo, request.name)?;
        let entry = registration(repo, request.path)?
            .ok_or_else(|| refusal("Checkout registration unavailable"))?;
        if entry.branch.as_deref() != Some(expected.as_str())
            || checkout_head(repo, request.path, &entry)? != request.base.commit
        {
            return Err(refusal("Checkout does not match its pinned branch"));
        }
        if let Some(record) = existing {
            self.check_record(record)?;
            if record.branch != request.name {
                return Err(refusal("Worktree record branch mismatch"));
            }
            if record.path != request.path {
                let _stale_lock = checkout_lock(&record.path)?;
                let _stale_permit =
                    self.registry
                        .acquire(self.scope.owner, &record.path, Some(record.id))?;
                if path_exists(&record.path)? || registration(repo, &record.path)?.is_some() {
                    return Err(refusal("Stale checkout is still present"));
                }
                return self
                    .registry
                    .replace(self.scope.owner, Some(record), request);
            }
        }
        self.registry.replace(self.scope.owner, existing, request)
    }

    /// Undo a checkout that [`Self::create_checkout`] made for the same request, from any
    /// instance. Call it only after that create succeeded: the request alone cannot tell the
    /// caller's checkout from an identical one that was there before. Files that setup wrote
    /// since go with it, as under Python's `cleanup_git_worktree`.
    pub fn rollback_checkout(&self, request: &CreateCheckout<'_>) -> Effect<()> {
        self.check_create_request(request)?;
        let _lock = checkout_lock(request.path)?;
        let _permit = self
            .registry
            .acquire(self.scope.owner, request.path, None)?;
        let reference = branch_ref(self.scope.repository, request.name)?;
        self.roll_back(request, &reference, remove_forced)
    }

    /// Remove the checkout, and the branch when the create made it, only while both still hold
    /// the pinned commit. The caller holds the checkout lock.
    fn roll_back(
        &self,
        request: &CreateCheckout<'_>,
        reference: &str,
        remove: fn(&Path, &Path) -> Effect<()>,
    ) -> Effect<()> {
        let repo = self.scope.repository;
        let commit = request.base.commit.as_str();
        let tip = branch_tip(repo, reference)?;
        if tip.as_deref().is_some_and(|tip| tip != commit) {
            return Err(refusal("Checkout branch changed after creation"));
        }
        if let Some(entry) = registration(repo, request.path)? {
            if entry.branch.as_deref() != Some(reference) || entry.head != commit {
                return Err(refusal("Checkout registration changed after creation"));
            }
            if path_exists(request.path)? {
                checkout_head(repo, request.path, &entry)?;
            }
            self.check_create_request(request)?;
            remove(repo, request.path)?;
        } else if path_exists(request.path)? {
            return Err(refusal("Cannot roll back an unverified checkout"));
        }
        if request.mode == BranchMode::Create && tip.is_some() {
            self.scope.check_repo(repo)?;
            if registrations(repo)?
                .iter()
                .any(|entry| entry.branch.as_deref() == Some(reference))
            {
                return Err(refusal("Checkout branch is still in use"));
            }
            checked_git(repo, &["update-ref", "--no-deref", "-d", reference, commit])?;
        }
        Ok(())
    }

    /// Python's `delete_worktree(force=True, delete_branch=True)` with the record's branch and
    /// base (`worktrees/git/_lifecycle.py:395-569`). Every refusal comes before anything is
    /// removed.
    pub fn remove_checkout(&self, request: &RemoveCheckout<'_>) -> Effect<()> {
        self.scope.check_repo(request.repo)?;
        self.scope.check_path(request.path)?;
        if request.leaving_session != self.scope.owner.session {
            return Err(refusal("Leaving session scope mismatch"));
        }
        if let Some(record) = request.record {
            self.check_record(record)?;
            if record.path != request.path {
                return Err(refusal("Worktree record path mismatch"));
            }
        }
        let _lock = checkout_lock(request.path)?;
        let _permit = self.registry.acquire(
            self.scope.owner,
            request.path,
            request.record.map(|record| record.id),
        )?;
        let repo = self.scope.repository;
        let exists = path_exists(request.path)?;
        let entry = find_registration(repo, request.path)?;
        // A registry row may hold no branch or base; Python reads both as absent.
        let recorded = request
            .record
            .map(|record| record.branch.as_str())
            .filter(|branch| !branch.is_empty());
        let base = request
            .record
            .map(|record| record.base_branch.as_str())
            .filter(|base| !base.is_empty());
        let current = entry.as_ref().and_then(Registration::branch_name);
        if exists {
            let entry = entry
                .as_ref()
                .ok_or_else(|| refusal("Checkout registration unavailable"))?;
            checkout_head(repo, request.path, entry)?;
        } else if let Some(entry) = &entry
            && (entry.locked || recorded.is_none() || current != recorded)
        {
            return Err(refusal(
                "Cannot verify the missing checkout's recorded branch; registration was preserved",
            ));
        }
        let branch = match recorded {
            None if exists => Some(current.ok_or_else(|| {
                refusal(
                    "The current worktree branch differs or is detached; worktree was preserved",
                )
            })?),
            recorded => recorded,
        };
        if let Some(branch) = branch {
            refuse_unmerged(repo, branch, base)?;
        }
        if exists && recorded.is_some() && current != recorded {
            return Err(refusal(
                "The current worktree branch differs or is unavailable; worktree was preserved",
            ));
        }
        self.scope.check_repo(request.repo)?;
        self.scope.check_path(request.path)?;
        remove_forced(repo, request.path)?;
        if let Some(branch) = branch {
            // The merge proof above covers the tip; Git's own `-d` check reads the wrong target.
            let (output, _) = launch_git(repo, &["branch", "-D", branch])?;
            if output.status != GitExit::Code(0) {
                return Err(WorktreeFailure(format!(
                    "Worktree removed, but failed to delete branch: {}",
                    stderr(&output)
                )));
            }
        }
        Ok(())
    }

    fn check_create_request(&self, request: &CreateCheckout<'_>) -> Effect<()> {
        if request.project.project_id != Some(self.scope.owner.project) {
            return Err(refusal("Worktree project scope mismatch"));
        }
        self.scope.check_repo(&request.project.repo)?;
        self.scope.check_path(request.path)?;
        commit_id(&request.base.commit)
    }

    fn check_record(&self, record: &Record) -> Effect<()> {
        if record.project_id != self.scope.owner.project {
            return Err(refusal("Worktree record scope mismatch"));
        }
        self.scope.check_repo(self.scope.repository)?;
        self.scope.check_path(&record.path)
    }
}

impl LocalScope<'_> {
    fn check_repo(&self, candidate: &Path) -> Effect<()> {
        if canonical(candidate)? != self.repository
            || canonical(self.repository)? != self.repository
        {
            return Err(refusal("Worktree repository mismatch"));
        }
        let root = checked_git(self.repository, &["rev-parse", "--show-toplevel"])?;
        if Path::new(&root) != self.repository {
            return Err(refusal("Worktree repository mismatch"));
        }
        Ok(())
    }

    fn check_path(&self, path: &Path) -> Effect<()> {
        let relative = path
            .strip_prefix(self.checkout_root)
            .map_err(|_| refusal("Checkout is outside its managed root"))?;
        let mut components = relative.components();
        if !matches!(components.next(), Some(Component::Normal(_)))
            || components.any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err(refusal("Invalid managed checkout path"));
        }
        // The managed root and the repository's folder may not exist before the first checkout.
        let parent = path
            .ancestors()
            .skip(1)
            .find(|folder| {
                !matches!(fs::symlink_metadata(folder), Err(error) if error.kind() == ErrorKind::NotFound)
            })
            .ok_or_else(|| refusal("Checkout parent unavailable"))?;
        if canonical(parent)? != parent {
            return Err(refusal("Checkout parent could not be verified"));
        }
        if path_exists(path)? && canonical(path)? != path {
            return Err(refusal("Checkout path could not be verified"));
        }
        Ok(())
    }
}

fn refusal(message: &str) -> WorktreeFailure {
    WorktreeFailure(message.into())
}

fn path_text(path: &Path) -> Effect<&str> {
    path.to_str()
        .ok_or_else(|| refusal("Checkout path is not UTF-8"))
}

fn canonical(path: &Path) -> Effect<PathBuf> {
    fs::canonicalize(path).map_err(|_| refusal("Checkout path could not be resolved"))
}

fn path_exists(path: &Path) -> Effect<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(true),
        Ok(_) => Err(refusal("Checkout path is not a directory")),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(_) => Err(refusal("Checkout path could not be checked")),
    }
}

fn checkout_lock(path: &Path) -> Effect<RemovalLock> {
    RemovalLock::acquire(path)
        .map_err(|_| refusal("Checkout lock unavailable"))?
        .ok_or_else(|| refusal("Checkout operation already in progress"))
}

/// Python bounds `git worktree add` at 60 s (`worktrees/git/_lifecycle.py:179`).
const ADD_DEADLINE: Duration = Duration::from_secs(60);
/// Python bounds `git worktree remove --force` at 240 s (`_lifecycle.py:508`).
const REMOVE_DEADLINE: Duration = Duration::from_secs(240);
/// Python bounds the removal that undoes a failed create at 60 s (`_lifecycle.py:184`).
const ROLLBACK_REMOVE_DEADLINE: Duration = Duration::from_secs(60);
/// Python bounds commit and checkout reads at 30 s (`_lifecycle.py:139, :151, :181`).
const READ_DEADLINE: Duration = Duration::from_secs(30);
/// Python bounds registration listings at 5 s (`_lifecycle.py:69, :362`), and the hook's own
/// reads of a head, a branch tip and a missing branch (`_misc.py`, `deletion.py`).
const HOOK_READ_DEADLINE: Duration = Duration::from_secs(5);
/// Python bounds every other worktree Git call at 10 s or less.
const GIT_DEADLINE: Duration = Duration::from_secs(10);

/// The deadline Python gives the same Git call.
fn deadline_for(args: &[&str]) -> Duration {
    match args {
        ["worktree", "add", ..] => ADD_DEADLINE,
        ["worktree", "remove", "--force", ..] => REMOVE_DEADLINE,
        ["worktree", "list", ..] => HOOK_READ_DEADLINE,
        ["rev-parse", "--verify", ..] | ["cat-file", "-e", ..] => READ_DEADLINE,
        _ => GIT_DEADLINE,
    }
}

/// The daemon's whole environment, as Python's Git calls inherit it.
#[cfg(not(test))]
fn git_environment() -> ProviderEnvironment {
    std::env::vars_os().collect()
}
#[cfg(test)]
use tests::git_environment;

fn launch_git(repo: &Path, args: &[&str]) -> Effect<(GitOutput, bool)> {
    run_git_child(repo, args, deadline_for(args), git_environment())
}

fn run_git_child(
    repo: &Path,
    args: &[&str],
    deadline: Duration,
    environment: ProviderEnvironment,
) -> Effect<(GitOutput, bool)> {
    let overlay = [(OsString::from("GIT_TERMINAL_PROMPT"), OsString::from("0"))]
        .into_iter()
        .collect();
    let child = ChildSpec::new("git", repo.to_owned())
        .args(args.iter().copied().map(OsString::from))
        .env(
            environment,
            EnvPolicy::Inherit {
                remove: &[],
                overlay,
            },
        );
    let spec = RunSpec {
        child,
        stdin: None,
        stdout: Capture::Uncapped,
        stderr: Capture::Uncapped,
        leader_exit: LeaderExit::AwaitEof,
    };
    let (status, capture) = match run_blocking(spec, Instant::now() + deadline) {
        RunOutcome::Exited { code, capture, .. } => (GitExit::Code(code), capture),
        RunOutcome::Signaled { capture, .. } => (GitExit::Signaled, capture),
        RunOutcome::TimedOut { .. } => return Err(refusal("Git command timed out")),
        _ => return Err(refusal("Git command could not run")),
    };
    Ok((
        GitOutput {
            status,
            stdout: capture.stdout,
            stderr: capture.stderr,
        },
        capture.io.is_some(),
    ))
}

fn git(repo: &Path, args: &[&str]) -> Effect<GitOutput> {
    let (output, capture_failed) = launch_git(repo, args)?;
    if capture_failed {
        return Err(refusal("Git command output unavailable"));
    }
    Ok(output)
}

fn checked_git(repo: &Path, args: &[&str]) -> Effect<String> {
    let output = git(repo, args)?;
    if output.status != GitExit::Code(0) {
        return Err(refusal("Git worktree operation failed"));
    }
    String::from_utf8(output.stdout)
        .map_err(|_| refusal("Git returned non-UTF-8 output"))
        .map(|text| text.trim_end_matches('\n').to_owned())
}

fn stderr(output: &GitOutput) -> String {
    String::from_utf8_lossy(&output.stderr).trim().to_owned()
}

/// A hook read at Python's 5 s: its output, with no check of its exit.
fn hook_read(folder: &Path, args: &[&str]) -> Effect<GitOutput> {
    let (output, capture_failed) =
        run_git_child(folder, args, HOOK_READ_DEADLINE, git_environment())?;
    if capture_failed {
        return Err(refusal("Git command output unavailable"));
    }
    Ok(output)
}

fn stdout(output: &GitOutput) -> String {
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// The commit a checkout is at, or `None` when Git cannot read one (`_misc.py`).
pub(crate) fn read_head(checkout: &Path) -> Effect<Option<String>> {
    let output = hook_read(checkout, &["rev-parse", "HEAD"])?;
    Ok((output.status == GitExit::Code(0)).then(|| stdout(&output)))
}

/// The commit a local branch is at, or `None` when there is no such branch (`_misc.py`).
pub(crate) fn read_branch_tip(repo: &Path, name: &str) -> Effect<Option<String>> {
    let commit = format!("refs/heads/{name}^{{commit}}");
    let output = hook_read(repo, &["rev-parse", "--verify", "--quiet", &commit])?;
    match output.status {
        GitExit::Code(0) => Ok(Some(stdout(&output))),
        GitExit::Code(1) => Ok(None),
        _ => Err(WorktreeFailure(format!(
            "Cannot inspect branch '{name}': {}",
            stderr(&output)
        ))),
    }
}

/// Whether a missing checkout and its branch need no further Git deletion: Python's
/// `probe_missing_worktree_git_state` (`worktrees/deletion.py:794-828`). Reads only.
pub(crate) fn registration_gone(repo: &Path, path: &Path, branch: &str) -> Effect<bool> {
    if path.exists() {
        return Ok(false);
    }
    if branch.is_empty() {
        return if registration_absent(repo, path)? {
            Ok(true)
        } else {
            Err(refusal(
                "Cannot verify missing worktree without its source branch",
            ))
        };
    }
    let reference = format!("refs/heads/{branch}");
    let output = hook_read(repo, &["show-ref", "--verify", "--quiet", &reference])?;
    match output.status {
        GitExit::Code(0) => Ok(false),
        GitExit::Code(1) => registration_absent(repo, path),
        _ => Err(refusal("Failed to verify missing worktree branch")),
    }
}

/// Python's `worktree_registration_is_absent` (`worktrees/git/_status.py:15-33`).
fn registration_absent(repo: &Path, path: &Path) -> Effect<bool> {
    let entries = list_registrations(repo)?;
    if entries.is_empty() {
        return Err(refusal(
            "Git returned no authoritative worktree registrations",
        ));
    }
    let path = resolve_user_path(path);
    Ok(entries
        .iter()
        .all(|entry| resolve_user_path(&entry.path) != path))
}

/// Refuse to delete a branch that is not merged into its recorded local base
/// (`_lifecycle.py:234-335`).
fn refuse_unmerged(repo: &Path, branch: &str, base: Option<&str>) -> Effect<()> {
    let refuse = |why: String| {
        Err(WorktreeFailure(format!(
            "Refusing to delete branch '{branch}': {why}"
        )))
    };
    let Some(base) = base else {
        return refuse(
            "no base_branch was provided for the merge preflight. Pass the worktree's stored \
             base branch, or force_delete_branch=True to deliberately abandon the branch."
                .into(),
        );
    };
    if base.starts_with("origin/") || base.starts_with("refs/remotes/") {
        return refuse(format!(
            "remote-style base branch '{base}' cannot prove local merge state."
        ));
    }
    let source = branch_ref(repo, branch)?;
    let target = if base.starts_with("refs/") {
        base.to_owned()
    } else {
        format!("refs/heads/{base}")
    };
    if !target.starts_with("refs/heads/") {
        return Err(WorktreeFailure(format!(
            "Merge target '{base}' must be a local branch"
        )));
    }
    if target == source {
        return Err(refusal(
            "The branch being deleted cannot prove its own merge state",
        ));
    }
    let output = git(repo, &["merge-base", "--is-ancestor", &source, &target])?;
    match output.status {
        GitExit::Code(0) => Ok(()),
        GitExit::Code(1) => refuse(format!(
            "it is not merged into '{base}'. Merge it first, or pass force_delete_branch=True \
             to deliberately abandon its commits."
        )),
        _ => refuse(format!(
            "merge state against '{base}' could not be verified: {}",
            stderr(&output)
        )),
    }
}

/// Refuse a folder that cannot be emptied before Git drops its registration
/// (`_lifecycle.py:338-355`). Links are never followed.
fn check_removable(checkout: &Path) -> std::io::Result<()> {
    if !checkout.exists() {
        return Ok(());
    }
    let writable = |folder: &Path| {
        access(folder, Access::WRITE_OK | Access::EXEC_OK).map_err(|_| {
            std::io::Error::new(
                ErrorKind::PermissionDenied,
                format!("Directory is not writable/searchable: {}", folder.display()),
            )
        })
    };
    if let Some(parent) = checkout.parent() {
        writable(parent)?;
    }
    let mut folders = vec![checkout.to_owned()];
    while let Some(folder) = folders.pop() {
        writable(&folder)?;
        for entry in fs::read_dir(&folder)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                folders.push(entry.path());
            }
        }
    }
    Ok(())
}

/// Python's forced removal and its fallback (`_lifecycle.py:488-546`): when Git fails and the
/// folder is still there, delete the folder, then have Git drop the registration.
fn remove_forced(repo: &Path, path: &Path) -> Effect<()> {
    check_removable(path).map_err(|error| {
        WorktreeFailure(format!(
            "Worktree remains registered; cannot remove it: {error}"
        ))
    })?;
    let target = path_text(path)?;
    let (mut output, _) = launch_git(repo, &["worktree", "remove", "--force", "--", target])?;
    if output.status == GitExit::Code(0) {
        return Ok(());
    }
    if path_exists(path)? {
        tracing::warn!(target: "gobby.hooks", "git worktree remove failed; deleting the checkout folder");
        // What matters is whether the folder is gone, so that is what is checked.
        let _ = fs::remove_dir_all(path);
        if path_exists(path)? {
            return Err(WorktreeFailure(format!(
                "Failed to remove worktree: {}",
                stderr(&output)
            )));
        }
        (output, _) = launch_git(repo, &["worktree", "remove", "--", target])?;
    }
    if output.status != GitExit::Code(0) && !registration_absent(repo, path)? {
        return Err(refusal("Git worktree registration was preserved"));
    }
    Ok(())
}

fn commit_id(value: &str) -> Effect<()> {
    if matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(())
    } else {
        Err(refusal("Pinned commit is invalid"))
    }
}

fn branch_ref(repo: &Path, name: &str) -> Effect<String> {
    if name.is_empty() || name.starts_with('-') || name.starts_with("refs/") {
        return Err(refusal("Worktree branch name is invalid"));
    }
    let reference = format!("refs/heads/{name}");
    checked_git(repo, &["check-ref-format", &reference])?;
    Ok(reference)
}

fn branch_tip(repo: &Path, reference: &str) -> Effect<Option<String>> {
    match git(repo, &["symbolic-ref", "-q", reference])?.status {
        GitExit::Code(1) => (),
        GitExit::Code(0) => return Err(refusal("Worktree branch is not a direct ref")),
        _ => return Err(refusal("Worktree branch type unavailable")),
    }
    let output = git(repo, &["rev-parse", "--verify", "--quiet", reference])?;
    match output.status {
        GitExit::Code(1) => Ok(None),
        GitExit::Code(0) => {
            let value =
                String::from_utf8(output.stdout).map_err(|_| refusal("Invalid Git commit"))?;
            let value = value.trim_end_matches('\n');
            commit_id(value)?;
            Ok(Some(value.to_owned()))
        }
        _ => Err(refusal("Worktree branch tip unavailable")),
    }
}

#[derive(PartialEq, Eq)]
struct Registration {
    path: PathBuf,
    head: String,
    branch: Option<String>,
    locked: bool,
}

impl Registration {
    fn branch_name(&self) -> Option<&str> {
        self.branch.as_deref()?.strip_prefix("refs/heads/")
    }
}

fn list_registrations(repo: &Path) -> Effect<Vec<Registration>> {
    let text = checked_git(repo, &["worktree", "list", "--porcelain", "-z"])?;
    text.split("\0\0")
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let mut fields = entry.split('\0');
            let path = fields
                .next()
                .and_then(|field| field.strip_prefix("worktree "))
                .ok_or_else(|| refusal("Invalid Git worktree registration"))?;
            let mut row = Registration {
                path: path.into(),
                head: String::new(),
                branch: None,
                locked: false,
            };
            for field in fields {
                if let Some(head) = field.strip_prefix("HEAD ") {
                    row.head = head.into();
                } else if let Some(branch) = field.strip_prefix("branch ") {
                    row.branch = Some(branch.into());
                } else if matches!(field, "locked" | "bare") || field.starts_with("locked ") {
                    row.locked = true;
                }
            }
            Ok(row)
        })
        .collect()
}

/// The registrations, once they prove `repo` is the primary checkout.
fn registrations(repo: &Path) -> Effect<Vec<Registration>> {
    let entries = list_registrations(repo)?;
    if entries
        .first()
        .is_none_or(|entry| entry.path != repo || entry.locked)
    {
        return Err(refusal(
            "Git worktree registrations do not prove the repository",
        ));
    }
    Ok(entries)
}

/// The one registration that holds a branch, locked or not.
fn branch_registration(repo: &Path, reference: &str) -> Effect<Option<Registration>> {
    let mut matches = registrations(repo)?
        .into_iter()
        .filter(|entry| entry.branch.as_deref() == Some(reference));
    let entry = matches.next();
    if matches.next().is_some() {
        return Err(refusal("Git returned ambiguous branch registrations"));
    }
    Ok(entry)
}

/// The path's one registration, locked or not.
fn find_registration(repo: &Path, path: &Path) -> Effect<Option<Registration>> {
    if path == repo {
        return Err(refusal("Primary checkout cannot be mutated"));
    }
    let mut matches = registrations(repo)?
        .into_iter()
        .filter(|entry| entry.path == path);
    let entry = matches.next();
    if matches.next().is_some() {
        return Err(refusal("Checkout registration is ambiguous or locked"));
    }
    Ok(entry)
}

/// The path's one registration, refusing a locked one.
fn registration(repo: &Path, path: &Path) -> Effect<Option<Registration>> {
    let entry = find_registration(repo, path)?;
    if entry.as_ref().is_some_and(|entry| entry.locked) {
        return Err(refusal("Checkout registration is ambiguous or locked"));
    }
    Ok(entry)
}

fn checkout_head(repo: &Path, path: &Path, entry: &Registration) -> Effect<String> {
    let common = checked_git(
        path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let expected = checked_git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let root = checked_git(path, &["rev-parse", "--show-toplevel"])?;
    let head = checked_git(path, &["rev-parse", "--verify", "HEAD"])?;
    if common != expected || Path::new(&root) != path || head != entry.head {
        return Err(refusal("Checkout repository or HEAD could not be verified"));
    }
    Ok(head)
}

/// Python's plain removal of a checkout whose create failed its own check.
fn remove_unforced(repo: &Path, path: &Path) -> Effect<()> {
    remove_registration(repo, path, ROLLBACK_REMOVE_DEADLINE)
}

fn remove_registration(repo: &Path, path: &Path, deadline: Duration) -> Effect<()> {
    let args = ["worktree", "remove", "--", path_text(path)?];
    let (output, _) = run_git_child(repo, &args, deadline, git_environment())?;
    if output.status != GitExit::Code(0) {
        return Err(refusal("Git worktree operation failed"));
    }
    if path_exists(path)? || registration(repo, path)?.is_some() {
        return Err(refusal("Checkout removal could not be verified"));
    }
    Ok(())
}

#[cfg(test)]
#[path = "native/tests.rs"]
mod tests;
