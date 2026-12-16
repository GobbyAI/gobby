//! Shared Git hygiene: which checkout paths are generated client files.

use gobby_core::deployment::resolve_user_path;
use serde_json::Value;
use std::{fs, io, path::Path};

#[cfg(test)]
#[path = "tree_adoption/tests.rs"]
mod tests;

/// Whether a relative status path is a generated client file, for delete's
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
