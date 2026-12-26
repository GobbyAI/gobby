//! Host reads: the environment filter, the host-local day and the checkout file probe.
//!
//! The file probe assumes a fixed checkout: it checks components by pathname and later looks
//! them up again by pathname, as Python's renderer does. A writable checkout component swapped
//! for a symlink between those lookups could carry the final `is_file` outside the checkout.
//! That is accepted because the checkout belongs to the daemon's own user and the probe reveals
//! only whether a regular file exists. This is an activation note: a probe that must hold
//! against a concurrently changing checkout needs directory-handle lookups instead.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Underscore-delimited name segments that withhold a variable (`renderer.py:47-59`).
const SENSITIVE_SEGMENTS: [&str; 9] = [
    "AUTH",
    "CREDENTIAL",
    "CREDENTIALS",
    "KEY",
    "OAUTH",
    "PASSWORD",
    "PAT",
    "SECRET",
    "TOKEN",
];

/// Database credentials, withheld even from an explicit allowlist (`renderer.py:63`, which
/// lacks `GOBBY_DATABASE_URL`).
const DATABASE_CREDENTIAL_NAMES: [&str; 4] = [
    "DATABASE_URL",
    "GCODE_DATABASE_URL",
    "GOBBY_POSTGRES_DSN",
    "GOBBY_DATABASE_URL",
];

/// Other names withheld by default (`renderer.py:66-73`).
const SENSITIVE_NAMES: [&str; 4] = [
    "AWS_SECRET_ACCESS_KEY",
    "API_KEY",
    "AUTH_TOKEN",
    "OAUTH_TOKEN",
];

/// Host-local calendar date as `YYYY-MM-DD`, the day dated reports are named by.
///
/// Mirrors `host_local_today` (`renderer.py:28-30`).
pub fn host_local_today() -> String {
    chrono::Local::now()
        .date_naive()
        .format("%Y-%m-%d")
        .to_string()
}

/// Whether a regular file exists at `relative_path` under the project checkout at
/// `project_path`, after resolving symlinks, and stays inside it.
///
/// Mirrors the closure `_project_file_exists` builds (`renderer.py:33-43`): no project path, an
/// empty or absolute relative path, a missing file, a directory, or a resolved path outside the
/// resolved checkout all answer `false`. Unlike Python's `resolve()`, resolution never steps
/// outside the checkout: a `..` above it or a symlink leaving it answers `false` before any
/// outside path is probed, even when a later component would lead back in.
pub fn project_file_exists(project_path: Option<&str>, relative_path: &str) -> bool {
    let Some(project_path) = project_path.filter(|path| !path.is_empty()) else {
        return false;
    };
    let relative = Path::new(relative_path);
    if relative_path.is_empty() || relative.is_absolute() {
        return false;
    }
    let Ok(root) = fs::canonicalize(project_path) else {
        return false;
    };
    let Ok(given) = std::path::absolute(project_path) else {
        return false;
    };
    resolve_under(&root, &given, relative)
        .is_some_and(|candidate| candidate.starts_with(&root) && candidate.is_file())
}

/// Symlinks followed in one resolution before it gives up, as `realpath` does on a loop.
const SYMLINK_HOPS: usize = 40;

/// `(root / relative).resolve()` confined to `root`: `.` is skipped, `..` pops the resolved
/// prefix, a missing component stays literal, and each symlink's target is walked component by
/// component from where it points. A `..` at the root, an absolute target outside the checkout
/// (spelled from the canonical `root` or the `given` checkout path), or too many hops answer
/// `None`, so on a fixed checkout (see the module note) no path outside `root` is inspected.
fn resolve_under(root: &Path, given: &Path, relative: &Path) -> Option<PathBuf> {
    let mut path = root.to_path_buf();
    let mut pending = reversed_components(relative);
    let mut hops = 0;
    while let Some(component) = pending.pop() {
        match component.components().next()? {
            Component::CurDir => {}
            Component::ParentDir => {
                if path == root {
                    return None;
                }
                path.pop();
            }
            Component::Normal(name) => {
                path.push(name);
                if !fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_symlink()) {
                    continue;
                }
                hops += 1;
                if hops > SYMLINK_HOPS {
                    return None;
                }
                let target = fs::read_link(&path).ok()?;
                path.pop();
                let rest = if target.is_absolute() {
                    path = root.to_path_buf();
                    target
                        .strip_prefix(root)
                        .or_else(|_| target.strip_prefix(given))
                        .ok()?
                        .to_path_buf()
                } else {
                    target
                };
                pending.extend(reversed_components(&rest));
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(path)
}

/// `path`'s components as one-component paths, last first, for a pop-from-the-end walk.
fn reversed_components(path: &Path) -> Vec<PathBuf> {
    path.components()
        .rev()
        .map(|component| PathBuf::from(component.as_os_str()))
        .collect()
}

/// A copy of `env` with sensitive variables removed, in input order.
///
/// Mirrors `_filter_env` (`renderer.py:76-98`). With `allowed_keys`, only those exact names
/// are kept, and the database credential names (compared upper-cased) stay excluded. Without
/// it, the sensitive names and any name with a sensitive underscore-delimited segment are
/// excluded case-insensitively.
pub fn filter_env(
    env: impl IntoIterator<Item = (String, String)>,
    allowed_keys: Option<&BTreeSet<String>>,
) -> Vec<(String, String)> {
    env.into_iter()
        .filter(|(name, _)| {
            let normalized = name.to_uppercase();
            let credential = DATABASE_CREDENTIAL_NAMES.contains(&normalized.as_str());
            match allowed_keys {
                Some(allowed) => allowed.contains(name) && !credential,
                None => {
                    !credential
                        && !SENSITIVE_NAMES.contains(&normalized.as_str())
                        && !normalized
                            .split('_')
                            .any(|segment| SENSITIVE_SEGMENTS.contains(&segment))
                }
            }
        })
        .collect()
}

/// The process environment, skipping names or values that are not UTF-8.
pub(super) fn process_env() -> Vec<(String, String)> {
    std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}
