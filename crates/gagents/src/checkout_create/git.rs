//! The Git half of a worktree create, blocking: the managed root and checkout paths, base
//! selection (`worktrees/base_branch.py:44-115`), the Git worktree create
//! (`worktrees/git/_lifecycle.py:95-224`) and the rollback of what one call made.
//!
//! Every command is argv-only, run in the project's checkout on this machine, with caller
//! values only where Python puts them, and Python's timeouts.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gobby_core::deployment::resolve_user_path;
use gobby_core::git_child::{GitChildError, GitExit, GitOutput, run_git};

use super::Failure;

const GIT_TIMEOUT: Duration = Duration::from_secs(30);
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const ADD_TIMEOUT: Duration = Duration::from_secs(60);

/// Python's refusal when there is no branch to take as the base.
pub(super) const DETACHED_HEAD: &str =
    "Detached HEAD requires an explicit base branch; retry with base_branch.";
pub(super) const DETACHED_HEAD_CODE: &str = "detached_head_requires_base";

/// One Git command's outcome as Python's `subprocess.run` gives it to its caller.
enum Run {
    Done(GitOutput),
    TimedOut(String),
    /// Git could not start; Python's caller would see an exception.
    Failed,
}

impl Run {
    fn ok(&self) -> Option<String> {
        match self {
            Self::Done(output) if output.status == GitExit::Code(0) => {
                Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
            }
            _ => None,
        }
    }

    fn code(&self) -> Option<i32> {
        match self {
            Self::Done(GitOutput {
                status: GitExit::Code(code),
                ..
            }) => Some(*code),
            _ => None,
        }
    }

    fn stderr(&self) -> String {
        match self {
            Self::Done(output) => String::from_utf8_lossy(&output.stderr).into_owned(),
            _ => String::new(),
        }
    }
}

fn git(directory: &Path, args: &[&str], timeout: Duration) -> Run {
    let argv: Vec<OsString> = args.iter().map(OsString::from).collect();
    match run_git(directory, &argv, None, timeout) {
        Ok(output) => Run::Done(output),
        Err(GitChildError::TimedOut) => Run::TimedOut(timeout_text(args, timeout)),
        Err(GitChildError::SpawnFailed) => Run::Failed,
    }
}

/// Python's `str(subprocess.TimeoutExpired)` for the command.
fn timeout_text(args: &[&str], timeout: Duration) -> String {
    let argv: Vec<String> = std::iter::once("git")
        .chain(args.iter().copied())
        .map(py_repr)
        .collect();
    format!(
        "Command '[{}]' timed out after {} seconds",
        argv.join(", "),
        timeout.as_secs()
    )
}

/// Python's `repr` of a string.
pub(super) fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut shown = String::with_capacity(text.len() + 2);
    shown.push(quote);
    for character in text.chars() {
        match character {
            '\\' => shown.push_str("\\\\"),
            '\n' => shown.push_str("\\n"),
            '\r' => shown.push_str("\\r"),
            '\t' => shown.push_str("\\t"),
            character if character == quote => {
                shown.push('\\');
                shown.push(character);
            }
            character if (character as u32) < 0x20 || character as u32 == 0x7f => {
                shown.push_str(&format!("\\x{:02x}", character as u32));
            }
            character => shown.push(character),
        }
    }
    shown.push(quote);
    shown
}

/// The managed root, canonical as Python's `WORKTREES_ROOT.expanduser().resolve()`.
pub(super) fn managed_root(home: &Path) -> PathBuf {
    resolve_user_path(&home.join("worktrees"))
}

/// A supplied path canonicalized, following symlinks, when it lies strictly below the
/// managed root (`creation.py:75-81`); otherwise Python's refusal.
pub(super) fn supplied_path(home: &Path, supplied: &str) -> Result<PathBuf, Failure> {
    let root = managed_root(home);
    let resolved = resolve_user_path(Path::new(supplied));
    if resolved == root || !resolved.starts_with(&root) {
        return Err(Failure::new(
            format!("Worktree path must be under {}", root.display()),
            "worktree_path_outside_root",
        ));
    }
    Ok(resolved)
}

/// The default checkout path, `<root>/<repo dir>/<branch dir>`, canonical; the root is
/// made first as Python's `generate_worktree_path` makes it.
pub(super) fn default_path(home: &Path, repo: &Path, branch: &str) -> Result<PathBuf, String> {
    let root = home.join("worktrees");
    std::fs::create_dir_all(&root).map_err(|error| error.to_string())?;
    let mut path = root;
    if let Some(name) = repo.file_name() {
        path.push(name);
    }
    path.push(checkout_dir_name(branch));
    Ok(resolve_user_path(&path))
}

/// Python's `checkout_dir_name`: separators, wildcards and whitespace become `-`, runs of
/// `-` collapse, and `-` is trimmed from both ends.
fn checkout_dir_name(branch: &str) -> String {
    let mut name = String::with_capacity(branch.len());
    for character in branch.chars() {
        let replaced = matches!(
            character,
            '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '/' | '\x1c'..='\x1f'
        ) || character.is_whitespace();
        if replaced || character == '-' {
            if !name.ends_with('-') {
                name.push('-');
            }
        } else {
            name.push(character);
        }
    }
    let name = name.trim_matches('-');
    if name.is_empty() {
        "unnamed-branch".to_owned()
    } else {
        name.to_owned()
    }
}

/// The selected base: its branch name as stored, and the exact fork commit.
pub(super) struct Base {
    pub(super) branch: String,
    pub(super) commit: String,
}

fn timed_out(detail: &str) -> Failure {
    Failure::new(
        format!("Timed out selecting worktree base: {detail}"),
        "base_selection_timeout",
    )
}

/// Python's `select_worktree_base`: the caller's current branch at HEAD when omitted,
/// else a local branch or an explicitly remote `origin` branch, which alone fetches.
pub(super) fn select_base(repo: &Path, requested: Option<&str>) -> Result<Base, Failure> {
    let (branch, reference) = match requested {
        None => {
            let current = git(repo, &["branch", "--show-current"], GIT_TIMEOUT);
            if let Run::TimedOut(detail) = &current {
                return Err(timed_out(detail));
            }
            match current.ok().filter(|branch| !branch.is_empty()) {
                Some(branch) => (branch, "HEAD".to_owned()),
                None => {
                    return Err(Failure::new(DETACHED_HEAD, DETACHED_HEAD_CODE));
                }
            }
        }
        Some(requested) => {
            match unreferenced_sha(repo, requested) {
                Ok(false) => {}
                Ok(true) => {
                    return Err(Failure::new(
                        "base_branch must name a branch, not a commit sha",
                        "base_branch_is_commit_sha",
                    ));
                }
                Err(Refs::TimedOut(detail)) => return Err(timed_out(&detail)),
                Err(Refs::Failed(detail)) => {
                    return Err(Failure::new(detail, "base_branch_refs_unavailable"));
                }
            }
            let remote =
                requested.starts_with("origin/") || requested.starts_with("refs/remotes/origin/");
            let branch = requested
                .strip_prefix("refs/remotes/origin/")
                .unwrap_or(requested);
            let branch = branch.strip_prefix("origin/").unwrap_or(branch);
            let branch = branch.strip_prefix("refs/heads/").unwrap_or(branch);
            if branch.starts_with("refs/") {
                return Err(Failure::new(
                    format!("Unsupported base ref: {requested}"),
                    "invalid_base_ref",
                ));
            }
            let valid = git(repo, &["check-ref-format", "--branch", branch], GIT_TIMEOUT);
            if let Run::TimedOut(detail) = &valid {
                return Err(timed_out(detail));
            }
            if valid.ok().is_none() {
                return Err(Failure::new(
                    format!("Invalid base branch: {requested}"),
                    "invalid_base_ref",
                ));
            }
            let mut reference = format!("refs/heads/{branch}");
            if remote {
                reference = format!("refs/remotes/origin/{branch}");
                let refspec = format!("+refs/heads/{branch}:{reference}");
                let fetched = git(repo, &["fetch", "origin", &refspec], FETCH_TIMEOUT);
                if let Run::TimedOut(detail) = &fetched {
                    return Err(timed_out(detail));
                }
                if fetched.ok().is_none() {
                    return Err(Failure::new(
                        redact_userinfo(&format!(
                            "Failed to fetch {requested}: {}",
                            fetched.stderr().trim()
                        )),
                        "base_ref_unavailable",
                    ));
                }
            }
            (branch.to_owned(), reference)
        }
    };
    match local_commit(repo, &format!("{reference}^{{commit}}")) {
        Some(commit) => Ok(Base { branch, commit }),
        None => Err(Failure::new(
            format!("Cannot resolve selected base {reference}"),
            "base_ref_unavailable",
        )),
    }
}

/// Python's `get_local_commit`: any failure, a timeout included, is no commit.
pub(super) fn local_commit(repo: &Path, revision: &str) -> Option<String> {
    git(repo, &["rev-parse", revision], GIT_TIMEOUT)
        .ok()
        .filter(|commit| !commit.is_empty())
}

enum Refs {
    TimedOut(String),
    Failed(String),
}

/// Python's `rejects_unreferenced_sha_base`: a hex-shaped base naming no ref.
fn unreferenced_sha(repo: &Path, base: &str) -> Result<bool, Refs> {
    let sha_shaped = (10..=40).contains(&base.len()) && base.bytes().all(|b| b.is_ascii_hexdigit());
    if !sha_shaped {
        return Ok(false);
    }
    let refs = git(
        repo,
        &["for-each-ref", "--format=%(refname:short)"],
        GIT_TIMEOUT,
    );
    if let Run::TimedOut(detail) = refs {
        return Err(Refs::TimedOut(detail));
    }
    let Some(names) = refs.ok() else {
        let detail = refs.stderr().trim().to_owned();
        return Err(Refs::Failed(if detail.is_empty() {
            "git for-each-ref failed".to_owned()
        } else {
            detail
        }));
    };
    Ok(!names.lines().any(|name| name.trim() == base))
}

/// A URL's userinfo in Git's text replaced by `***`, so a credential in the origin URL is
/// never answered or logged.
pub(super) fn redact_userinfo(text: &str) -> String {
    let mut redacted = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (before, after) = rest.split_at(at + 3);
        redacted.push_str(before);
        let authority_end = after
            .find(|c: char| matches!(c, '/' | '?' | '#' | '\'' | '"') || c.is_whitespace())
            .unwrap_or(after.len());
        match after[..authority_end].rfind('@') {
            Some(userinfo_end) => {
                redacted.push_str("***");
                rest = &after[userinfo_end..];
            }
            None => rest = after,
        }
    }
    redacted.push_str(rest);
    redacted
}

/// What Git made: the checkout, and the branch ref when this call created it.
pub(super) struct Created {
    pub(super) branch_ref: Option<String>,
}

/// Python's `WorktreeGitManager.create_worktree`. `Err` carries the Git layer's error, which
/// the create answers in place of its message (`None` answers "Failed to create git
/// worktree").
pub(super) fn create(
    repo: &Path,
    path: &Path,
    branch: &str,
    base: &str,
    fork: &str,
    create_branch: bool,
) -> Result<Created, Option<String>> {
    if base.strip_prefix("refs/heads/").unwrap_or(base)
        == branch.strip_prefix("refs/heads/").unwrap_or(branch)
    {
        return Err(Some("merge_target_is_source_branch".into()));
    }
    match unreferenced_sha(repo, base) {
        Ok(false) => {}
        Ok(true) => return Err(Some("base_branch_is_commit_sha".into())),
        Err(Refs::TimedOut(detail) | Refs::Failed(detail)) => return Err(Some(detail)),
    }
    if path.exists() {
        return Err(None);
    }
    let path_text = path.to_string_lossy().into_owned();
    let selected = git(
        repo,
        &["rev-parse", "--verify", &format!("{fork}^{{commit}}")],
        GIT_TIMEOUT,
    );
    if let Run::TimedOut(detail) = selected {
        return Err(Some(detail));
    }
    if selected.ok().as_deref() != Some(fork) {
        return Err(Some("invalid_fork_commit".into()));
    }
    let branch_ref = if branch.starts_with("refs/heads/") {
        branch.to_owned()
    } else {
        format!("refs/heads/{branch}")
    };
    let existing = git(
        repo,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{branch_ref}^{{commit}}"),
        ],
        GIT_TIMEOUT,
    );
    let exists = match (&existing, existing.code()) {
        (Run::TimedOut(detail), _) => return Err(Some(detail.clone())),
        (_, Some(0)) => {
            if existing.ok().as_deref() != Some(fork) {
                return Err(Some("existing_branch_commit_mismatch".into()));
            }
            true
        }
        (_, Some(1)) => false,
        _ => return Err(Some(existing.stderr()).filter(|error| !error.is_empty())),
    };
    if !create_branch && !exists {
        return Err(Some("branch_not_found".into()));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| Some(error.to_string()))?;
    }
    let added = if exists {
        // `--` keeps a caller's branch from ever reading as an option.
        git(
            repo,
            &["worktree", "add", "--", &path_text, branch],
            ADD_TIMEOUT,
        )
    } else {
        git(
            repo,
            &["worktree", "add", "-b", branch, &path_text, fork],
            ADD_TIMEOUT,
        )
    };
    if let Run::TimedOut(detail) = added {
        return Err(Some(detail));
    }
    if added.ok().is_none() {
        return Err(Some(added.stderr()).filter(|error| !error.is_empty()));
    }
    if git(path, &["rev-parse", "HEAD"], GIT_TIMEOUT)
        .ok()
        .as_deref()
        != Some(fork)
    {
        git(repo, &["worktree", "remove", &path_text], ADD_TIMEOUT);
        return Err(Some("fork_commit_changed".into()));
    }
    Ok(Created {
        branch_ref: (!exists).then(|| format!("refs/heads/{branch}")),
    })
}

/// Remove the checkout this call made, and its branch only when this call created it and
/// its tip is still the fork commit; a reused or moved branch survives. Best effort, as
/// Python's `cleanup_git_worktree` is.
pub(super) fn rollback(repo: &Path, path: &Path, created: &Created, fork: &str) {
    let path_text = path.to_string_lossy();
    git(
        repo,
        &["worktree", "remove", "--force", &path_text],
        ADD_TIMEOUT,
    );
    if let Some(branch_ref) = &created.branch_ref {
        git(repo, &["update-ref", "-d", branch_ref, fork], GIT_TIMEOUT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checkout_dir_names_follow_python() {
        for (branch, name) in [
            ("feature/x", "feature-x"),
            ("a b", "a-b"),
            ("--a//b--", "a-b"),
            ("..", ".."),
            ("/", "unnamed-branch"),
        ] {
            assert_eq!(checkout_dir_name(branch), name, "{branch}");
        }
    }

    #[test]
    fn userinfo_is_redacted() {
        assert_eq!(
            redact_userinfo(
                "fatal: 'file:///x/https://user:secret@127.0.0.1/none.git' does not exist"
            ),
            "fatal: 'file:///x/https://***@127.0.0.1/none.git' does not exist"
        );
        assert_eq!(redact_userinfo("https://host/a@b"), "https://host/a@b");
    }

    #[test]
    fn repr_quotes_as_python() {
        assert_eq!(py_repr("a..b"), "'a..b'");
        assert_eq!(py_repr("it's"), "\"it's\"");
        assert_eq!(py_repr("a\nb"), "'a\\nb'");
    }
}
