//! Lane-local team worktree adoption inspection seam and shared Git hygiene.

use gobby_core::deployment::resolve_user_path;
use gobby_core::git_child::{GitChildError, GitOutput, run_git};
use serde_json::Value;
use std::{ffi::OsString, fs, io, path::Path, process::Command, time::Duration};

// Matches daemon_git.run's default timeout (src/gobby/utils/daemon_git.py).
const STATUS_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(test)]
#[path = "tree_adoption/tests.rs"]
mod tests;

/// Recorded facts the adoption policy consumes before inspecting the checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdoptionTree {
    pub id: String,
    pub project_id: String,
    pub task_id: Option<String>,
    pub branch_name: String,
    pub base_branch: Option<String>,
    pub worktree_path: String,
    pub status_live: bool,
}

/// Return a refusal reason, or None for a checkout eligible for adoption.
pub async fn adoption_refusal(
    tree: &AdoptionTree,
    base_branch: &str,
    leaf_branch: &str,
    main_path: &str,
) -> Option<String> {
    if tree.branch_name != leaf_branch {
        return Some(format!("it is on {}, not {leaf_branch}", tree.branch_name));
    }
    if tree.base_branch.as_deref() != Some(base_branch) {
        let actual = tree.base_branch.as_deref().unwrap_or("None");
        return Some(format!("it is based on {actual}, not {base_branch}"));
    }
    let checkout = tree.worktree_path.clone();
    let main = main_path.to_owned();
    let task = tokio::task::spawn_blocking(move || {
        status_refusal(
            Path::new(&checkout),
            Path::new(&main),
            STATUS_TIMEOUT,
            run_git,
        )
    });
    match task.await {
        Ok(refusal) => refusal,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(_) => Some("its status could not be read".into()),
    }
}

fn status_refusal(
    worktree: &Path,
    main: &Path,
    _timeout: Duration,
    _run: impl FnOnce(&Path, &[OsString], Option<&[u8]>, Duration) -> Result<GitOutput, GitChildError>,
) -> Option<String> {
    let status = Command::new("git")
        .current_dir(worktree)
        .args(["status", "--porcelain"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .ok()
        .filter(|result| result.status.success())
        .and_then(|result| String::from_utf8(result.stdout).ok());
    let Some(status) = status else {
        return Some("its status could not be read".into());
    };
    if blocking_status_lines(&status, worktree, Some(main)).is_empty() {
        None
    } else {
        Some("it has uncommitted changes".into())
    }
}

/// Python's blocking_status_lines over the plain porcelain v1 output used by adoption.
pub(crate) fn blocking_status_lines(
    status: &str,
    worktree: &Path,
    main: Option<&Path>,
) -> Vec<String> {
    status
        .lines()
        .filter(|line| {
            !generated_status_path(
                line.starts_with("?? "),
                porcelain_path(line),
                worktree,
                main,
            )
        })
        .map(str::to_owned)
        .collect()
}

fn porcelain_path(line: &str) -> &str {
    let path = if line.len() > 3 {
        line.get(3..).unwrap_or(line).trim()
    } else {
        line.trim()
    };
    path.rsplit_once(" -> ")
        .map_or(path, |(_, target)| target)
        .trim_matches('"')
}

/// A single relative path rule for both the plain adoption reader and delete's
/// already-decoded NUL-delimited untracked entries.
pub(crate) fn generated_status_path(
    untracked: bool,
    relative: &str,
    worktree: &Path,
    main: Option<&Path>,
) -> bool {
    if matches!(
        relative,
        ".mcp.json"
            | ".claude/"
            | ".codex/"
            | ".factory/hooks/hooks.json"
            | ".gobby/isolation.json"
    ) {
        return true;
    }
    if untracked
        && [".claude/", ".codex/", ".factory/"]
            .iter()
            .any(|prefix| relative.starts_with(prefix))
    {
        return true;
    }
    relative == ".gobby/project.json"
        && main.is_some_and(|main| generated_project_json(worktree, main))
}

fn generated_project_json(worktree: &Path, main: &Path) -> bool {
    let Ok(Some(data)) = read_metadata(worktree) else {
        return false;
    };
    let (Some(id), Some(parent_id), Some(parent_path)) = (
        nonempty_string(&data, "id"),
        nonempty_string(&data, "parent_project_id"),
        nonempty_string(&data, "parent_project_path"),
    ) else {
        return false;
    };
    if resolve_user_path(Path::new(parent_path)) != resolve_user_path(main) {
        return false;
    }
    let Ok(source) = read_metadata(main) else {
        return false;
    };
    match source.as_ref().and_then(|data| nonempty_string(data, "id")) {
        Some(source_id) => id == source_id && parent_id == source_id,
        None => id == parent_id,
    }
}

fn nonempty_string<'a>(data: &'a Value, key: &str) -> Option<&'a str> {
    data.get(key)?.as_str().filter(|value| !value.is_empty())
}

/// Read only an ordinary metadata file, without following links at the root,
/// .gobby or project.json. Missing and invalid JSON mean no source metadata;
/// unreadable or non-regular metadata is a conservative refusal.
fn read_metadata(root: &Path) -> io::Result<Option<Value>> {
    use rustix::{
        fs::{Mode, OFlags, open, openat},
        io::Errno,
    };
    let descriptor = (|| -> rustix::io::Result<_> {
        let directory = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let root = open(root, directory, Mode::empty())?;
        let parent = openat(&root, ".gobby", directory, Mode::empty())?;
        openat(
            &parent,
            "project.json",
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
    })();
    let file = match descriptor {
        Ok(fd) => fs::File::from(fd),
        Err(Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "project metadata is not an ordinary file",
        ));
    }
    match serde_json::from_reader::<_, Value>(file) {
        Ok(data) if data.is_object() => Ok(Some(data)),
        Ok(_) => Ok(None),
        Err(error) if error.is_io() => Err(io::Error::other(error)),
        Err(_) => Ok(None),
    }
}
