//! Dormant local Git and registry operations behind the worktree hook ports.

use std::{
    ffi::OsString,
    fs,
    io::ErrorKind,
    path::{Component, Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

use gobby_core::{
    child::{
        Capture, ChildSpec, EnvPolicy, LeaderExit, ProviderEnvironment, RunOutcome, RunSpec,
        run_blocking,
    },
    git_child::{GitExit, GitOutput},
};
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

/// Before binding this adapter to live hooks, confine repository-configured Git
/// helpers (including checkout filters) or refuse repositories that can run them.
pub struct LocalWorktrees<'a, R> {
    scope: LocalScope<'a>,
    registry: &'a R,
    attempt: Mutex<Option<CreatedCheckout>>,
}

struct CreatedCheckout {
    path: PathBuf,
    reference: String,
    commit: String,
    new_branch: bool,
    rolled_back: bool,
}

impl<'a, R: Registry> LocalWorktrees<'a, R> {
    pub fn new(scope: LocalScope<'a>, registry: &'a R) -> Self {
        Self {
            scope,
            registry,
            attempt: Mutex::new(None),
        }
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
        let mut attempt = self
            .attempt
            .lock()
            .map_err(|_| refusal("Checkout attempt unavailable"))?;
        if attempt.as_ref().is_some_and(|entry| !entry.rolled_back) {
            return Err(refusal("A checkout creation attempt is still active"));
        }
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
        // Git has already changed the repository. Retain the pinned identity so
        // rollback can re-prove ownership after failed capture or verification.
        let created = attempt.insert(CreatedCheckout {
            path: request.path.to_owned(),
            reference,
            commit: request.base.commit.clone(),
            new_branch,
            rolled_back: false,
        });
        let verified = if capture_failed {
            Err(refusal("Git command output unavailable"))
        } else {
            verify(repo, &created.reference)
        };
        verified.map_err(|error| {
            WorktreeFailure(format!(
                "Checkout created but could not be verified (rollback required): {error}"
            ))
        })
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
        remove_registration(repo, &record.path)
    }

    /// Release the missing checkout that still holds `name` at `commit`, with or without a
    /// record. A shell for now: nothing is released, as today.
    pub fn clear_missing_branch(&self, _name: &str, _commit: &str) -> Effect<()> {
        Ok(())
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

    pub fn rollback_checkout(&self, request: &CreateCheckout<'_>) -> Effect<()> {
        self.check_create_request(request)?;
        let _lock = checkout_lock(request.path)?;
        let _permit = self
            .registry
            .acquire(self.scope.owner, request.path, None)?;
        let mut current = self
            .attempt
            .lock()
            .map_err(|_| refusal("Checkout attempt unavailable"))?;
        let repo = self.scope.repository;
        let reference = branch_ref(repo, request.name)?;
        let attempt = current
            .as_mut()
            .filter(|entry| {
                entry.path == request.path
                    && entry.reference == reference
                    && entry.commit == request.base.commit
                    && entry.new_branch == (request.mode == BranchMode::Create)
            })
            .ok_or_else(|| refusal("Checkout rollback has no matching creation attempt"))?;
        if attempt.rolled_back {
            return Ok(());
        }
        let tip = branch_tip(repo, &reference)?;
        if tip.as_deref().is_some_and(|tip| tip != attempt.commit) {
            return Err(refusal("Checkout branch changed after creation"));
        }
        if let Some(entry) = registration(repo, request.path)? {
            if entry.branch.as_deref() != Some(reference.as_str()) || entry.head != attempt.commit {
                return Err(refusal("Checkout registration changed after creation"));
            }
            if path_exists(request.path)? {
                checkout_head(repo, request.path, &entry)?;
            }
            self.check_create_request(request)?;
            remove_registration(repo, request.path)?;
        } else if path_exists(request.path)? {
            return Err(refusal("Cannot roll back an unverified checkout"));
        }
        if attempt.new_branch && tip.is_some() {
            self.scope.check_repo(repo)?;
            if registrations(repo)?
                .iter()
                .any(|entry| entry.branch.as_deref() == Some(reference.as_str()))
            {
                return Err(refusal("Checkout branch is still in use"));
            }
            checked_git(
                repo,
                &[
                    "update-ref",
                    "--no-deref",
                    "-d",
                    &reference,
                    &attempt.commit,
                ],
            )?;
        }
        attempt.rolled_back = true;
        Ok(())
    }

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
        let Some(entry) = registration(repo, request.path)? else {
            return if exists {
                Err(refusal("Checkout registration unavailable"))
            } else {
                Ok(())
            };
        };
        if exists {
            checkout_head(repo, request.path, &entry)?;
        }
        if let Some(record) = request.record
            && entry.branch.as_deref() != Some(branch_ref(repo, &record.branch)?.as_str())
        {
            return Err(refusal("Worktree record branch mismatch"));
        }
        self.scope.check_repo(request.repo)?;
        self.scope.check_path(request.path)?;
        remove_registration(repo, request.path)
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
        let parent = path
            .parent()
            .ok_or_else(|| refusal("Checkout parent unavailable"))?;
        if canonical(self.checkout_root)? != self.checkout_root || canonical(parent)? != parent {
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
const ADD_DEADLINE: Duration = Duration::from_secs(10);
/// Python bounds `git worktree remove --force` at 240 s (`_lifecycle.py:508`).
const REMOVE_DEADLINE: Duration = Duration::from_secs(10);
/// Python bounds commit and checkout reads at 30 s (`_lifecycle.py:139, :151, :181`).
const READ_DEADLINE: Duration = Duration::from_secs(10);
/// Python bounds every other worktree Git call at 10 s or less.
const GIT_DEADLINE: Duration = Duration::from_secs(10);

/// The deadline Python gives the same Git call.
fn deadline_for(args: &[&str]) -> Duration {
    match args {
        ["worktree", "add", ..] => ADD_DEADLINE,
        ["worktree", "remove", "--force", ..] => REMOVE_DEADLINE,
        ["rev-parse", "--verify", ..] | ["cat-file", "-e", ..] => READ_DEADLINE,
        _ => GIT_DEADLINE,
    }
}

fn launch_git(repo: &Path, args: &[&str]) -> Effect<(GitOutput, bool)> {
    run_git_child(
        repo,
        args,
        deadline_for(args),
        std::env::vars_os().collect(),
    )
}

fn run_git_child(
    repo: &Path,
    args: &[&str],
    deadline: Duration,
    environment: ProviderEnvironment,
) -> Effect<(GitOutput, bool)> {
    const NULL_DEVICE: &str = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let hooks = format!("core.hooksPath={NULL_DEVICE}");
    let config = [
        "-c",
        hooks.as_str(),
        "-c",
        "core.fsmonitor=false",
        "-c",
        "credential.helper=",
        "-c",
        "protocol.allow=never",
        "-c",
        "maintenance.auto=false",
    ];
    // Match the isolated Git launcher: keep only the environment required to
    // locate and start Git, with no inherited home, config, or credentials.
    let allow: &[&str] = if cfg!(windows) {
        &["PATH", "PATHEXT", "SYSTEMROOT", "TEMP"]
    } else {
        &["PATH"]
    };
    let overlay = [
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_CONFIG_GLOBAL", NULL_DEVICE),
        ("GIT_TERMINAL_PROMPT", "0"),
    ]
    .into_iter()
    .map(|(key, value)| (OsString::from(key), OsString::from(value)))
    .collect();
    let child = ChildSpec::new("git", repo.to_owned())
        .args(
            config
                .into_iter()
                .chain(args.iter().copied())
                .map(OsString::from),
        )
        .env(environment, EnvPolicy::Clear { allow, overlay });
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

fn registrations(repo: &Path) -> Effect<Vec<Registration>> {
    let text = checked_git(repo, &["worktree", "list", "--porcelain", "-z"])?;
    let entries: Vec<_> = text
        .split("\0\0")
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
        .collect::<Effect<_>>()?;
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

fn registration(repo: &Path, path: &Path) -> Effect<Option<Registration>> {
    if path == repo {
        return Err(refusal("Primary checkout cannot be mutated"));
    }
    let mut matches = registrations(repo)?
        .into_iter()
        .filter(|entry| entry.path == path);
    let entry = matches.next();
    if matches.next().is_some() || entry.as_ref().is_some_and(|entry| entry.locked) {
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

fn remove_registration(repo: &Path, path: &Path) -> Effect<()> {
    checked_git(repo, &["worktree", "remove", "--", path_text(path)?])?;
    if path_exists(path)? || registration(repo, path)?.is_some() {
        return Err(refusal("Checkout removal could not be verified"));
    }
    Ok(())
}

#[cfg(test)]
#[path = "native/tests.rs"]
mod tests;
