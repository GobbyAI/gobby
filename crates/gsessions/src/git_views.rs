//! Checkout selection and session Git read projections, ported from Python's
//! `servers/session_changes.py`, `routes/sessions/core.py` `_get_commit_count` and
//! `mcp_proxy/tools/sessions/_commits.py`.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, FixedOffset, Utc};
use gobby_core::admission::py_strip;
use gobby_core::daemon_git::{DaemonGit, GitOutcome, GitRequest};
use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use gobby_core::session_ref::{SessionRefError, resolve_reference};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::model::isoformat;
use crate::owner::{OwnerChannel, OwnerCommits, internal, owner_unavailable_message, remote_owned};
use crate::ports::ProjectScope;
use crate::store::session_row;

const CHANGES_TIMEOUT: Duration = Duration::from_secs(10);
const COMMITS_TIMEOUT: Duration = Duration::from_secs(10);
const COUNT_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_NEW_FILE_BYTES: u64 = 1_000_000;
/// Internal paths that never show as a user's changes.
const IGNORED_FRAGMENTS: [&str; 2] = [".gobby/", ".claude/plans/"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckoutMode {
    None,
    Worktree,
    Clone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    pub directory: PathBuf,
    pub project_id: Uuid,
    pub base_ref: String,
    pub mode: CheckoutMode,
    pub base_branch: Option<String>,
    pub base_tip: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct CheckoutSession {
    pub id: Uuid,
    pub project_id: Uuid,
    pub machine_id: Uuid,
}

pub trait CheckoutRead: Send + Sync {
    /// The isolated checkouts of the session's claimed tasks, in Python's order
    /// (`servers/session_changes.py:196-222`). Read workspace metadata only: filesystem
    /// and Git access belong to the caller after scope checks.
    fn isolated_workspace(
        &self,
        session: CheckoutSession,
        scope: ProjectScope,
    ) -> BoxFut<'_, Result<Vec<Workspace>, DomainError>>;

    fn primary_checkout(
        &self,
        project_id: Uuid,
        machine_id: Uuid,
    ) -> BoxFut<'_, Result<Option<PathBuf>, DomainError>>;
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct ChangedFile {
    pub path: String,
    pub status: char,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitWindow {
    pub since: DateTime<FixedOffset>,
    pub until: DateTime<FixedOffset>,
}

impl CommitWindow {
    pub fn new(since: DateTime<Utc>, until: DateTime<Utc>) -> Self {
        Self {
            since: since.fixed_offset(),
            until: until.fixed_offset(),
        }
    }

    /// The `--since` and `--until` arguments. They carry the offset, so Git never reads
    /// them as local time, and the count and the commit list share them.
    fn git_args(&self) -> [String; 2] {
        let bound = |time: &DateTime<FixedOffset>| time.format("%Y-%m-%dT%H:%M:%S%z").to_string();
        [
            format!("--since={}", bound(&self.since)),
            format!("--until={}", bound(&self.until)),
        ]
    }
}

#[derive(Debug, Serialize)]
pub struct SessionCommit {
    pub hash: String,
    pub message: String,
    pub timestamp: String,
}

#[derive(Debug, Serialize)]
pub struct CommitTimeframe {
    pub since: String,
    pub until: String,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum SessionCommits {
    Found {
        success: bool,
        session_id: Uuid,
        commits: Vec<SessionCommit>,
        count: usize,
        timeframe: CommitTimeframe,
    },
    Failed {
        success: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        session_id: Option<Uuid>,
        error: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        stderr: Option<String>,
    },
    /// The owning machine's tool result, as it came.
    Relayed(Value),
}

impl SessionCommits {
    fn failed(session_id: Option<Uuid>, error: impl Into<String>) -> Self {
        Self::Failed {
            success: false,
            session_id,
            error: error.into(),
            stderr: None,
        }
    }
}

fn unavailable() -> DomainError {
    DomainError::new(
        DomainErrorClass::Missing,
        "Session working directory not found",
    )
}

/// Whether a confined caller is kept from `project`.
fn hidden(scope: ProjectScope, project: Uuid) -> bool {
    matches!(scope, ProjectScope::Confined(held) if held != project)
}

/// The session's isolated checkout, else the primary checkout on its own machine. A
/// confined caller gets the missing answer for a foreign session before any owner
/// read, and for a foreign isolated checkout before any file or Git access and with
/// no fall-through to the primary one. An isolated lookup that fails is a miss.
pub async fn resolve_changes_workspace(
    session: Option<CheckoutSession>,
    serving_machine: Uuid,
    scope: ProjectScope,
    owner: &dyn CheckoutRead,
) -> Result<Workspace, DomainError> {
    let session = session
        .filter(|session| !hidden(scope, session.project_id))
        .ok_or_else(unavailable)?;
    // Python takes the first candidate whose directory exists. Python has no confinement:
    // here a candidate outside the caller's scope refuses before anything is stat'ed, even
    // when a later candidate would have been served.
    if let Ok(candidates) = owner.isolated_workspace(session, scope).await {
        for isolated in candidates {
            if hidden(scope, isolated.project_id) {
                return Err(unavailable());
            }
            if is_dir(&isolated.directory).await {
                return Ok(isolated);
            }
        }
    }
    let project_id = session.project_id;
    if session.machine_id != serving_machine {
        let message = format!(
            "Project_checkout {project_id} belongs to machine {}, not current machine {serving_machine}",
            session.machine_id
        );
        return Err(
            DomainError::new(DomainErrorClass::Conflict, message.clone())
                .with_detail(json!({"error": "MachineOwnershipMismatchError", "message": message})),
        );
    }
    let directory = owner
        .primary_checkout(project_id, serving_machine)
        .await
        .map_err(|_| unavailable())?
        .ok_or_else(|| {
            let message = "No checkout for this session's project on this machine";
            DomainError::new(DomainErrorClass::Missing, message)
                .with_detail(json!({"error": "CheckoutNotFoundError", "message": message}))
        })?;
    if !is_dir(&directory).await {
        return Err(unavailable());
    }
    Ok(Workspace {
        directory,
        project_id,
        base_ref: "HEAD".into(),
        mode: CheckoutMode::None,
        base_branch: None,
        base_tip: None,
    })
}

async fn is_dir(path: &Path) -> bool {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || path.is_dir())
        .await
        .unwrap_or(false)
}

/// Stripped stdout of one Git command in the workspace, or Python's failure text.
async fn git(workspace: &Workspace, args: &[&str]) -> Result<String, String> {
    let request = GitRequest::new(&workspace.directory, args, CHANGES_TIMEOUT);
    git_output(DaemonGit::new().run(request).await)
        .map(|stdout| py_strip(&stdout).to_owned())
        .map_err(|detail| format!("Git command failed: {detail}"))
}

/// What Git printed, or why it failed.
pub(crate) fn git_output(outcome: GitOutcome) -> Result<String, String> {
    let (stderr, status) = match outcome {
        GitOutcome::Exited {
            code: 0, stdout, ..
        } => return Ok(String::from_utf8_lossy(&stdout).into_owned()),
        GitOutcome::Exited { stderr, .. } => (stripped(&stderr), "failed"),
        GitOutcome::SpawnFailed(failure) => (failure.to_string(), "failed"),
        GitOutcome::TimedOut { stderr, .. } => (stripped(stderr.as_bytes()), "timeout"),
    };
    Err(if stderr.is_empty() {
        status.to_owned()
    } else {
        stderr
    })
}

fn stripped(output: &[u8]) -> String {
    py_strip(&String::from_utf8_lossy(output)).to_owned()
}

/// The fork from the landed base tip, else the recorded base. A recorded base that
/// Git would read as an option is refused.
async fn diff_base(workspace: &Workspace) -> Result<String, String> {
    if let Some(tip) = workspace
        .base_tip
        .as_deref()
        .filter(|tip| !tip.is_empty() && !tip.starts_with('-'))
        && let Ok(fork) = git(workspace, &["merge-base", "HEAD", tip]).await
        && !fork.is_empty()
    {
        return Ok(fork);
    }
    if workspace.base_ref.starts_with('-') {
        return Err("Git command failed: invalid base".into());
    }
    Ok(workspace.base_ref.clone())
}

/// The workspace's changes from its base: new files, edits, then deletions, each
/// ordered by path. A Git failure is the route's 500.
pub async fn changed_files(workspace: &Workspace) -> Result<Vec<ChangedFile>, DomainError> {
    let failed = |error: String| {
        tracing::warn!(%error, "session changes read failed");
        DomainError::new(
            DomainErrorClass::Internal,
            "Failed to compute session changes",
        )
    };
    let base = diff_base(workspace).await.map_err(failed)?;
    const QUOTE: [&str; 2] = ["-c", "core.quotepath=false"];
    let diff = [&QUOTE[..], &["diff", base.as_str(), "--name-status"]].concat();
    let others = [&QUOTE[..], &["ls-files", "--others", "--exclude-standard"]].concat();
    let (tracked, untracked) = tokio::join!(git(workspace, &diff), git(workspace, &others));
    let (tracked, untracked) = (tracked.map_err(failed)?, untracked.map_err(failed)?);
    let mut files: HashMap<String, char> = HashMap::new();
    for line in splitlines(&tracked) {
        let mut columns = line.split('\t');
        let code = columns.next().unwrap_or_default();
        // A rename or copy reports both paths; the destination is last.
        if let Some(path) = columns.next_back() {
            let status = match code.chars().next() {
                Some('A') => 'W',
                Some('D') => 'D',
                _ => 'E',
            };
            files.insert(path.to_owned(), status);
        }
    }
    for path in splitlines(&untracked).into_iter().map(py_strip) {
        if !path.is_empty() {
            files.entry(path.to_owned()).or_insert('W');
        }
    }
    let mut files: Vec<_> = files
        .into_iter()
        .filter(|(path, _)| !IGNORED_FRAGMENTS.iter().any(|part| path.contains(part)))
        .map(|(path, status)| ChangedFile { path, status })
        .collect();
    let group = |status| match status {
        'W' => 0,
        'E' => 1,
        _ => 2,
    };
    files.sort_by(|a, b| (group(a.status), &a.path).cmp(&(group(b.status), &b.path)));
    Ok(files)
}

/// The unified diff of one file. An unsafe path is a `Validation` refusal before any
/// Git or file read. A Git failure is `Unavailable` with Python's text, which the diff
/// route answers in its 200 body.
pub async fn file_diff(workspace: &Workspace, path: &str) -> Result<String, DomainError> {
    let (directory, relative) = (workspace.directory.clone(), PathBuf::from(path));
    let target = tokio::task::spawn_blocking(move || resolve_inside(&directory, &relative))
        .await
        .ok()
        .flatten()
        .ok_or_else(|| DomainError::new(DomainErrorClass::Validation, "Invalid path"))?;
    let failed = |error: String| {
        tracing::warn!(%error, "session file diff failed");
        DomainError::new(DomainErrorClass::Unavailable, error)
    };
    let base = diff_base(workspace).await.map_err(failed)?;
    let diff = git(workspace, &["diff", &base, "--", path])
        .await
        .map_err(failed)?;
    if !diff.is_empty() {
        return Ok(diff);
    }
    // An untracked file is absent from the base, so it shows as one addition.
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || new_file_diff(&target, &path).unwrap_or_default())
        .await
        .map_err(|error| internal("session file read", error))
}

/// A "new file" diff of `target`, the checked path. `None` when it is not a readable
/// UTF-8 regular file.
fn new_file_diff(target: &Path, path: &str) -> Option<String> {
    let header = format!("diff --git a/{path} b/{path}\nnew file mode 100644\n");
    let metadata = target.metadata().ok()?;
    if !metadata.is_file() {
        return None;
    }
    let size = metadata.len();
    if size > MAX_NEW_FILE_BYTES {
        return Some(format!(
            "{header}File too large to display ({size} bytes)\n"
        ));
    }
    let mut content = Vec::new();
    File::open(target)
        .ok()?
        .take(MAX_NEW_FILE_BYTES + 1)
        .read_to_end(&mut content)
        .ok()?;
    if content.len() as u64 > MAX_NEW_FILE_BYTES {
        return Some(format!(
            "{header}File too large to display (more than {MAX_NEW_FILE_BYTES} bytes)\n"
        ));
    }
    let content = String::from_utf8(content).ok()?;
    let lines = splitlines(&content);
    let body: String = lines.iter().map(|line| format!("+{line}\n")).collect();
    Some(format!(
        "{header}--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{} @@\n{body}",
        lines.len()
    ))
}

/// Python's `str.splitlines()`, which breaks on more than `str::lines`.
fn splitlines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let end = rest.find([
            '\n', '\r', '\u{b}', '\u{c}', '\u{1c}', '\u{1d}', '\u{1e}', '\u{85}', '\u{2028}',
            '\u{2029}',
        ]);
        let Some(end) = end else {
            lines.push(rest);
            break;
        };
        lines.push(&rest[..end]);
        let tail = &rest[end..];
        rest = tail.strip_prefix("\r\n").unwrap_or_else(|| {
            let mut chars = tail.chars();
            chars.next();
            chars.as_str()
        });
    }
    lines
}

/// Whether `path` resolves inside `directory`, as Python's `is_safe_relative_path`.
pub fn is_safe_relative_path(directory: &Path, path: &Path) -> bool {
    resolve_inside(directory, path).is_some()
}

/// `path` resolved under `directory`, or `None` when it is empty, starts with a
/// forward slash, holds a NUL or leaves the directory.
fn resolve_inside(directory: &Path, path: &Path) -> Option<PathBuf> {
    let bytes = path.as_os_str().as_encoded_bytes();
    if bytes.is_empty() || bytes[0] == b'/' || bytes.contains(&0) {
        return None;
    }
    let base = directory.canonicalize().ok()?;
    resolve_from(base.clone(), path).filter(|target| target.starts_with(&base))
}

/// POSIX `realpath`: each component resolves before a following `..` pops, and a
/// missing one is kept as written so that `..` pops it too.
#[cfg(not(windows))]
pub(crate) fn resolve_from(base: PathBuf, path: &Path) -> Option<PathBuf> {
    /// Links that resolve to nothing are followed by hand, this many deep.
    const MAX_LINKS: u8 = 40;

    fn walk(mut at: PathBuf, path: &Path, links: u8) -> Option<PathBuf> {
        for part in path.components() {
            match part {
                Component::Prefix(_) => return None,
                Component::RootDir => at = PathBuf::from("/"),
                Component::CurDir => {}
                Component::ParentDir => {
                    at.pop();
                }
                Component::Normal(name) => {
                    let parent = at.clone();
                    at.push(name);
                    if let Ok(real) = at.canonicalize() {
                        at = real;
                    } else if let Ok(link) = at.read_link() {
                        at = walk(parent, &link, links.checked_sub(1)?)?;
                    }
                }
            }
        }
        Some(at)
    }
    walk(base, path, MAX_LINKS)
}

/// Windows `realpath`: `..` folds as text first, then the longest existing prefix
/// resolves. A path on another drive or share is refused, and a rooted or
/// drive-relative one stays on the directory's volume.
#[cfg(windows)]
pub(crate) fn resolve_from(base: PathBuf, path: &Path) -> Option<PathBuf> {
    use std::path::Prefix;

    fn volume(prefix: Prefix<'_>) -> Option<String> {
        match prefix {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => {
                Some(char::from(drive).to_lowercase().to_string())
            }
            Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                Some(format!(r"\\{}\{}", server.to_str()?, share.to_str()?).to_lowercase())
            }
            _ => None,
        }
    }
    let Some(Component::Prefix(held)) = base.components().next() else {
        return None;
    };
    let held = volume(held.kind())?;
    let mut at = base;
    for part in path.components() {
        match part {
            Component::Prefix(prefix) if volume(prefix.kind())? == held => {}
            Component::Prefix(_) => return None,
            Component::RootDir => at = at.ancestors().last()?.to_path_buf(),
            Component::CurDir => {}
            Component::ParentDir => {
                at.pop();
            }
            Component::Normal(name) => at.push(name),
        }
    }
    let mut existing = at.as_path();
    loop {
        if let Ok(real) = existing.canonicalize() {
            return Some(real.join(at.strip_prefix(existing).ok()?));
        }
        existing = existing.parent()?;
    }
}

/// Commits in the window on the session machine's primary checkout. Any miss or
/// failure counts zero, and so does a session hidden from a confined caller.
pub async fn detail_commit_count(
    session: Option<CheckoutSession>,
    serving_machine: Uuid,
    scope: ProjectScope,
    window: &CommitWindow,
    owner: &dyn CheckoutRead,
) -> i64 {
    let Some(session) = session.filter(|session| {
        session.machine_id == serving_machine && !hidden(scope, session.project_id)
    }) else {
        return 0;
    };
    let Ok(Some(directory)) = owner
        .primary_checkout(session.project_id, serving_machine)
        .await
    else {
        return 0;
    };
    let [since, until] = window.git_args();
    let args = ["rev-list", "--count", &since, &until, "HEAD"];
    let request = GitRequest::new(directory, args, COUNT_TIMEOUT);
    match DaemonGit::new().run(request).await {
        GitOutcome::Exited {
            code: 0, stdout, ..
        } => stripped(&stdout).parse().unwrap_or(0),
        _ => 0,
    }
}

/// Python's `get_session_commits`: the commits made on the session's primary checkout
/// while it ran. Only a hub or owner fault is an error; every other miss is a reply.
/// Without an owner channel, another machine's session reads as an unavailable owner.
pub async fn get_session_commits(
    pool: &Pool,
    reference: &str,
    project_id: Option<Uuid>,
    serving_machine: Uuid,
    max_commits: i64,
    owner: &dyn CheckoutRead,
) -> Result<SessionCommits, DomainError> {
    session_commits(
        pool,
        reference,
        project_id,
        serving_machine,
        max_commits,
        owner,
        None,
    )
    .await
}

/// [`get_session_commits`], with another machine's session answered by its owner through
/// `channel`, after the reference resolved in the caller's project.
pub(crate) async fn session_commits(
    pool: &Pool,
    reference: &str,
    project_id: Option<Uuid>,
    serving_machine: Uuid,
    max_commits: i64,
    owner: &dyn CheckoutRead,
    channel: Option<&dyn OwnerChannel>,
) -> Result<SessionCommits, DomainError> {
    let project = project_id.map(|project| project.to_string());
    let resolved = {
        let client = pool
            .get()
            .await
            .map_err(|error| internal("session reference read", error))?;
        resolve_reference(&client, reference, project.as_deref()).await
    };
    let id = match resolved {
        Ok(id) => id,
        Err(SessionRefError::Query(error)) => {
            return Err(internal("session reference read", error));
        }
        Err(error) => return Ok(SessionCommits::failed(None, error.to_string())),
    };
    let id = Uuid::try_parse(&id).map_err(|error| internal("session reference read", error))?;
    let row = pool
        .transaction(None, async |tx| session_row(tx, id).await)
        .await
        .map_err(|error: TransactionError| internal("session read", error))?;
    let Some(row) = row else {
        let error = format!("Session {reference} not found");
        return Ok(SessionCommits::failed(None, error));
    };
    if remote_owned(&row, Some(serving_machine)) {
        // The caller's project is the authority the owner is asked under, and the resolver
        // only defaults to it: a row outside it, or a caller with no project, is no session
        // this caller may have answered elsewhere.
        if project_id != Some(row.project_id) {
            let error = format!("Session {reference} not found");
            return Ok(SessionCommits::failed(None, error));
        }
        let request = OwnerCommits {
            machine_id: row.machine_id,
            session_id: id,
            max_commits,
        };
        let reply = match channel {
            Some(channel) => channel.session_commits(request).await.ok(),
            None => None,
        };
        return Ok(reply.map_or_else(
            || SessionCommits::failed(None, owner_unavailable_message(id, row.machine_id)),
            SessionCommits::Relayed,
        ));
    }
    if row.machine_id != serving_machine {
        let error = format!(
            "Session {id} belongs to remote machine {}; local machine is {serving_machine}",
            row.machine_id
        );
        return Ok(SessionCommits::failed(None, error));
    }
    let Some(directory) = owner
        .primary_checkout(row.project_id, serving_machine)
        .await
        .map_err(|error| internal("project checkout read", error))?
    else {
        let error = "Registered project checkout is unavailable";
        return Ok(SessionCommits::failed(Some(id), error));
    };
    let [since, until] = CommitWindow::new(row.created_at, row.updated_at).git_args();
    let limit = format!("-{max_commits}");
    let args = ["log", &since, &until, &limit, "--format=%H|%s|%aI"];
    let request = GitRequest::new(directory, args, COMMITS_TIMEOUT);
    let stderr = match DaemonGit::new().run(request).await {
        GitOutcome::Exited {
            code: 0, stdout, ..
        } => {
            let commits: Vec<_> = stripped(&stdout).split('\n').filter_map(commit).collect();
            return Ok(SessionCommits::Found {
                success: true,
                session_id: id,
                count: commits.len(),
                commits,
                timeframe: CommitTimeframe {
                    since: isoformat(&row.created_at),
                    until: isoformat(&row.updated_at),
                },
            });
        }
        GitOutcome::TimedOut { .. } => {
            return Ok(SessionCommits::failed(Some(id), "Git command timed out"));
        }
        GitOutcome::Exited { stderr, .. } => stripped(&stderr),
        GitOutcome::SpawnFailed(failure) => failure.to_string(),
    };
    Ok(SessionCommits::Failed {
        success: false,
        session_id: Some(id),
        error: "Git command failed".into(),
        stderr: Some(stderr),
    })
}

/// One `%H|%s|%aI` line, split at its first two bars as Python splits it.
fn commit(line: &str) -> Option<SessionCommit> {
    let mut parts = line.splitn(3, '|');
    let hash = parts.next()?.to_owned();
    Some(SessionCommit {
        hash,
        message: parts.next()?.to_owned(),
        timestamp: parts.next().unwrap_or_default().to_owned(),
    })
}
