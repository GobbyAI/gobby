//! Path text helpers: POSIX path arithmetic, cwd rebasing and apply_patch headers.

use super::env::UNRESOLVED_DIRECTORY;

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

/// Append a stripped, non-empty path once, keeping order.
pub(crate) fn append_unique_path(_paths: &mut Vec<String>, _path: &str) {}

/// Touched paths named by apply_patch `*** ... File:` and `*** Move to:` headers.
pub(crate) fn parse_apply_patch_paths(_patch_text: &str) -> Vec<String> {
    Vec::new()
}
