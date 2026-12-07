//! Hub-local path probes ported from `src/gobby/hooks/_path_scope.py:208-281`.

use crate::normalize::pyre::{py_splitlines, py_strip};
use std::ffi::OsString;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Symbolic links followed in one resolution before the rest is kept literally.
const MAX_LINKS: usize = 40;

/// `find_project_root` (`utils/project_context.py:67-86`): resolve first, then the nearest
/// directory holding `.gobby/project.json`. No other marker counts.
pub(super) fn project_root(cwd: &Path) -> Option<PathBuf> {
    resolve_lenient(cwd)
        .ancestors()
        .find(|directory| directory.join(".gobby").join("project.json").exists())
        .map(Path::to_path_buf)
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

/// `_git_common_dir`: a checkout's Git common dir, read without spawning Git.
pub(super) fn git_common_dir(path: &Path) -> Option<PathBuf> {
    let start = search_start(path);
    for directory in start.ancestors().map(dot_if_empty) {
        let marker = directory.join(".git");
        if marker.is_dir() {
            return Some(resolve_lenient(&marker));
        }
        if !marker.is_file() {
            continue;
        }
        let git_dir = linked_git_dir(&marker)?;
        let Some(raw) = read_text(&git_dir.join("commondir")) else {
            return Some(resolve_lenient(&git_dir));
        };
        let raw = py_strip(&raw);
        if raw.is_empty() {
            return Some(resolve_lenient(&git_dir));
        }
        return Some(resolve_lenient(&git_dir.join(raw)));
    }
    None
}

/// `_linked_git_dir`: the `gitdir:` target named by the first line of a `.git` file.
fn linked_git_dir(marker: &Path) -> Option<PathBuf> {
    let text = read_text(marker)?;
    let first_line = *py_splitlines(&text).first()?;
    let rest = strip_prefix_ignoring_case(first_line, "gitdir:")?;
    let raw = py_strip(rest);
    if raw.is_empty() {
        return None;
    }
    let parent = marker.parent().map_or(Path::new("."), dot_if_empty);
    Some(resolve_lenient(&parent.join(raw)))
}

/// `resolve_tool_path` on the hub: expand `~`, join a relative path onto `cwd`, resolve.
pub(super) fn resolve_tool_path(path: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    if py_strip(path).is_empty() {
        return None;
    }
    let candidate = expand_user(path)?;
    let candidate = if candidate.is_absolute() {
        candidate
    } else {
        cwd?.join(candidate)
    };
    Some(resolve_lenient(&candidate))
}

/// `Path.resolve(strict=False)`: follow every link that exists, keep the rest literally.
pub(super) fn resolve_lenient(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        match std::env::current_dir() {
            Ok(cwd) => cwd.join(path),
            Err(_) => path.to_path_buf(),
        }
    };
    let mut links = 0;
    resolve_from(PathBuf::new(), &absolute, &mut links)
}

fn resolve_from(mut resolved: PathBuf, rest: &Path, links: &mut usize) -> PathBuf {
    for component in rest.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => resolved.push(component),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                let next = resolved.join(name);
                if let Ok(canonical) = fs::canonicalize(&next) {
                    resolved = canonical;
                    continue;
                }
                match fs::read_link(&next) {
                    Ok(target) if *links < MAX_LINKS => {
                        *links += 1;
                        resolved = resolve_from(resolved, &target, links);
                    }
                    _ => resolved = next,
                }
            }
        }
    }
    resolved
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

/// `Path.read_text(encoding="utf-8")`: strict UTF-8 with universal newlines.
fn read_text(path: &Path) -> Option<String> {
    let text = String::from_utf8(fs::read(path).ok()?).ok()?;
    Some(text.replace("\r\n", "\n").replace('\r', "\n"))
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
