//! Path text helpers: POSIX path arithmetic, cwd rebasing and apply_patch headers.

use super::env::UNRESOLVED_DIRECTORY;
use super::pyre::{py_splitlines, py_strip};
use regex::Regex;
use std::sync::LazyLock;

pub(crate) static APPLY_PATCH_FILE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\A\*\*\* (?:Update|Add|Delete) File: (?P<path>.+)\n?\z")
        .expect("apply_patch file pattern")
});
pub(crate) static APPLY_PATCH_MOVE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\A\*\*\* Move to: (.+)\n?\z").expect("apply_patch move pattern"));

/// Python `posixpath.normpath`.
pub(crate) fn normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".into();
    }
    let slashes = path.len() - path.trim_start_matches('/').len();
    let initial = match slashes {
        0 => "",
        2 => "//",
        _ => "/",
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => {
                parts.pop();
            }
            ".." if !initial.is_empty() => {}
            _ => parts.push(part),
        }
    }
    let joined = format!("{initial}{}", parts.join("/"));
    if joined.is_empty() {
        ".".into()
    } else {
        joined
    }
}

/// `str(pathlib.PurePosixPath(path))`: empty and `.` parts dropped, `..` kept.
pub(crate) fn pure_path(path: &str) -> String {
    let initial = if path.starts_with("//") && !path.starts_with("///") {
        "//"
    } else if path.starts_with('/') {
        "/"
    } else {
        ""
    };
    let parts: Vec<&str> = path
        .split('/')
        .filter(|part| !matches!(*part, "" | "."))
        .collect();
    let joined = format!("{initial}{}", parts.join("/"));
    if joined.is_empty() {
        ".".into()
    } else {
        joined
    }
}

/// Python `posixpath.join` for two components.
pub(crate) fn join(base: &str, path: &str) -> String {
    if path.starts_with('/') || base.is_empty() || base.ends_with('/') {
        if path.starts_with('/') {
            return path.to_owned();
        }
        return format!("{base}{path}");
    }
    format!("{base}/{path}")
}

/// Python `posixpath.basename`.
pub(crate) fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub(crate) fn join_cwd(cwd: &str, path: &str) -> String {
    let joined = normpath(&join(cwd, path));
    if cwd.starts_with(UNRESOLVED_DIRECTORY) && !joined.starts_with(UNRESOLVED_DIRECTORY) {
        return UNRESOLVED_DIRECTORY.into();
    }
    joined
}

pub(crate) fn rebase_shell_path(path: &str, cwd: Option<&str>) -> String {
    match cwd {
        Some(cwd) if !cwd.is_empty() && !path.starts_with(['/', '~']) && !path.contains("://") => {
            join_cwd(cwd, path)
        }
        _ => path.to_owned(),
    }
}

pub(crate) fn rebase_shell_paths<S: AsRef<str>>(paths: &[S], cwd: Option<&str>) -> Vec<String> {
    paths
        .iter()
        .map(|path| rebase_shell_path(path.as_ref(), cwd))
        .collect()
}

/// Keep the first occurrence of each item, in order (Python `dict.fromkeys`).
pub(crate) fn unique(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = Vec::new();
    for item in items {
        if !seen.contains(&item) {
            seen.push(item);
        }
    }
    seen
}

/// Append a stripped, non-empty path once, keeping order.
pub(crate) fn append_unique_path(paths: &mut Vec<String>, path: &str) {
    let normalized = py_strip(path);
    if !normalized.is_empty() && !paths.iter().any(|known| known == normalized) {
        paths.push(normalized.to_owned());
    }
}

/// Touched paths named by apply_patch `*** ... File:` and `*** Move to:` headers.
pub(crate) fn parse_apply_patch_paths(patch_text: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for raw in py_splitlines(patch_text) {
        let line = py_strip(raw);
        if let Some(found) = APPLY_PATCH_FILE.captures(line) {
            append_unique_path(&mut paths, &found["path"]);
        } else if let Some(found) = APPLY_PATCH_MOVE.captures(line) {
            append_unique_path(&mut paths, &found[1]);
        }
    }
    paths
}
