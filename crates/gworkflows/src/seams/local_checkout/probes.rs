//! Hub-local path probes ported from `src/gobby/hooks/_path_scope.py:208-281`.
//!
//! Links resolve through gobby-core's port of Python's `realpath(strict=False)`, which follows
//! a chain of any length. Where Python keeps a link literally because it loops or cannot be
//! read, these probes answer [`LinkUnresolved`] instead, which the checkout reads refuse.

use crate::normalize::pyre::{py_splitlines, py_strip};
use gobby_core::deployment::{LinkUnresolved, resolve_links};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

/// `find_project_root` (`utils/project_context.py:67-86`): resolve first, then the nearest
/// directory holding `.gobby/project.json`. No other marker counts. A link that loops or
/// cannot be read refuses; Python kept it literally and searched upward.
pub(super) fn project_root(cwd: &Path) -> Result<Option<PathBuf>, LinkUnresolved> {
    Ok(resolve_lenient(cwd)?
        .ancestors()
        .find(|directory| directory.join(".gobby").join("project.json").exists())
        .map(Path::to_path_buf))
}

/// `checkout_root`: the nearest directory holding a `.git` entry.
pub(super) fn checkout_root(path: &Path) -> Option<PathBuf> {
    let start = search_start(path);
    start
        .ancestors()
        .map(dot_if_empty)
        .find(|directory| directory.join(".git").exists())
        .map(Path::to_path_buf)
}

/// `_git_common_dir`: a checkout's Git common dir, read without spawning Git. A `.git`
/// marker or `commondir` that loops or cannot be read refuses; Python read past it to an
/// outer checkout, no checkout, or the worktree's own gitdir.
pub(super) fn git_common_dir(path: &Path) -> Result<Option<PathBuf>, LinkUnresolved> {
    let start = search_start(path);
    for directory in start.ancestors().map(dot_if_empty) {
        let marker = directory.join(".git");
        if fs::symlink_metadata(&marker)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied)
        {
            return Err(LinkUnresolved::Unreadable);
        }
        if marker.is_dir() {
            return resolve_links(&marker).map(Some);
        }
        if !marker.is_file() {
            // A chain past the kernel's link limit fails stat (ELOOP) though it resolves;
            // Python read past it to an outer checkout or none.
            if marker.is_symlink() {
                let resolved = resolve_links(&marker)?;
                if resolved.is_dir() || resolved.is_file() {
                    return Err(LinkUnresolved::Unreadable);
                }
            }
            continue;
        }
        let Some(git_dir) = linked_git_dir(&marker)? else {
            return Ok(None);
        };
        let Some(raw) = read_metadata(&git_dir.join("commondir"))? else {
            return resolve_links(&git_dir).map(Some);
        };
        let raw = py_strip(&raw);
        if raw.is_empty() {
            return resolve_links(&git_dir).map(Some);
        }
        return resolve_links(&git_dir.join(raw)).map(Some);
    }
    Ok(None)
}

/// `_linked_git_dir`: the `gitdir:` target named by the first line of a `.git` file.
fn linked_git_dir(marker: &Path) -> Result<Option<PathBuf>, LinkUnresolved> {
    let Some(text) = read_metadata(marker)? else {
        return Ok(None);
    };
    let Some(rest) = py_splitlines(&text)
        .first()
        .and_then(|first_line| strip_prefix_ignoring_case(first_line, "gitdir:"))
    else {
        return Ok(None);
    };
    let raw = py_strip(rest);
    if raw.is_empty() {
        return Ok(None);
    }
    let parent = marker.parent().map_or(Path::new("."), dot_if_empty);
    resolve_links(&parent.join(raw)).map(Some)
}

/// `resolve_tool_path` on the hub: expand `~`, join a relative path onto `cwd`, resolve.
pub(super) fn resolve_tool_path(
    path: &str,
    cwd: Option<&Path>,
) -> Result<Option<PathBuf>, LinkUnresolved> {
    if py_strip(path).is_empty() {
        return Ok(None);
    }
    let Some(candidate) = expand_user(path) else {
        return Ok(None);
    };
    let candidate = match cwd {
        _ if candidate.is_absolute() => candidate,
        Some(cwd) => cwd.join(candidate),
        None => return Ok(None),
    };
    resolve_lenient(&candidate).map(Some)
}

/// `Path.resolve(strict=False)`: follow every link, keep a missing name literally, and refuse
/// a link Python would keep unresolved.
pub(super) fn resolve_lenient(path: &Path) -> Result<PathBuf, LinkUnresolved> {
    resolve_links(path)
}

/// pathlib `Path.expanduser`; `None` where Python raises `RuntimeError`.
fn expand_user(path: &str) -> Option<PathBuf> {
    if !path.starts_with('~') {
        return Some(PathBuf::from(path));
    }
    let (first, rest) = path.split_at(
        path.find(['/', std::path::MAIN_SEPARATOR])
            .unwrap_or(path.len()),
    );
    let home = home_of(&first[1..])?;
    if home.as_encoded_bytes().first() == Some(&b'~') {
        return None;
    }
    // An empty home expands to the root, as `(userhome + rest) or "/"` does.
    let mut expanded = if home.is_empty() {
        PathBuf::from(std::path::MAIN_SEPARATOR_STR)
    } else {
        PathBuf::from(home)
    };
    let rest = rest.trim_start_matches(['/', std::path::MAIN_SEPARATOR]);
    if !rest.is_empty() {
        expanded.push(rest);
    }
    Some(expanded)
}

/// `os.path.expanduser`'s home for `~` (empty user) or `~user`.
#[cfg(unix)]
fn home_of(user: &str) -> Option<OsString> {
    use nix::unistd::{Uid, User};
    if user.is_empty() {
        if let Some(home) = std::env::var_os("HOME") {
            return Some(home);
        }
        return User::from_uid(Uid::current())
            .ok()
            .flatten()
            .map(|entry| entry.dir.into_os_string());
    }
    User::from_name(user)
        .ok()
        .flatten()
        .map(|entry| entry.dir.into_os_string())
}

/// `ntpath.expanduser`'s home for `~` (empty user) or `~user`.
#[cfg(windows)]
fn home_of(user: &str) -> Option<OsString> {
    let home = match std::env::var_os("USERPROFILE") {
        Some(home) => PathBuf::from(home),
        None => {
            let path = std::env::var_os("HOMEPATH")?;
            let mut home = OsString::from(std::env::var_os("HOMEDRIVE").unwrap_or_default());
            home.push(path);
            PathBuf::from(home)
        }
    };
    if user.is_empty() || home.file_name().is_some_and(|name| name == user) {
        return Some(home.into_os_string());
    }
    Some(home.with_file_name(user).into_os_string())
}

/// A Git metadata file read as `Path.read_text(encoding="utf-8")` does: strict UTF-8 with
/// universal newlines. A missing file, a dangling link, a directory and text that is not
/// UTF-8 read as `None`, as Python's `except (OSError, UnicodeError)` reads them. A link
/// that loops or cannot be read, or a file whose read is denied, refuses, because its
/// content is unknown.
fn read_metadata(path: &Path) -> Result<Option<String>, LinkUnresolved> {
    use std::io::ErrorKind::{InvalidFilename, IsADirectory, NotADirectory, NotFound};
    let absent = |kind| {
        matches!(
            kind,
            NotFound | NotADirectory | IsADirectory | InvalidFilename
        )
    };
    let target = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => resolve_links(path)?,
        Ok(_) => path.to_path_buf(),
        Err(error) if absent(error.kind()) => return Ok(None),
        Err(_) => return Err(LinkUnresolved::Unreadable),
    };
    let bytes = match fs::read(&target) {
        Ok(bytes) => bytes,
        Err(error) if absent(error.kind()) => return Ok(None),
        Err(_) => return Err(LinkUnresolved::Unreadable),
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return Ok(None);
    };
    Ok(Some(text.replace("\r\n", "\n").replace('\r', "\n")))
}

/// `text.lower().startswith(prefix)` for an ASCII `prefix`, then `text[len(prefix):]`.
fn strip_prefix_ignoring_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let mut chars = text.char_indices();
    for expected in prefix.chars() {
        let (_, ch) = chars.next()?;
        let mut lower = ch.to_lowercase();
        if lower.next() != Some(expected) || lower.next().is_some() {
            return None;
        }
    }
    Some(chars.as_str())
}

fn search_start(path: &Path) -> &Path {
    if path.is_dir() {
        path
    } else {
        path.parent().unwrap_or(path)
    }
}

fn dot_if_empty(path: &Path) -> &Path {
    if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    }
}

/// `os.path.isdir(path) and os.access(path, os.X_OK)`: `cd` into `path` certainly succeeds.
#[cfg(unix)]
pub(super) fn enterable(path: &Path) -> bool {
    use nix::unistd::{AccessFlags, access};
    path.is_dir() && access(path, AccessFlags::X_OK).is_ok()
}

/// `ntpath` grants `os.X_OK` to every existing path.
#[cfg(windows)]
pub(super) fn enterable(path: &Path) -> bool {
    path.is_dir()
}
