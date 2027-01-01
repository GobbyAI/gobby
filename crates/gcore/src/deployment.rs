//! The deployment identity Python derives from the resolved Gobby data root
//! (`src/gobby/deployment.py:10-30`), byte for byte, and the keys the successor fence uses.

use std::path::{Component, Path, PathBuf};

use sha2::{Digest as _, Sha256};

/// The advisory-key purpose of the agent-terminal transition fence (`runner_gate.py:44`).
pub const TERMINAL_FENCE_PURPOSE: &str = "agent-terminal-transition";

/// The first 16 hex characters of the SHA-256 of the resolved home's text, as Python's
/// `hashlib.sha256(str(home.expanduser().resolve())).hexdigest()[:16]`.
pub fn deployment_token(home: &Path) -> String {
    let resolved = resolve_lenient(&expand_user(home));
    let digest = Sha256::digest(resolved.to_string_lossy().as_bytes());
    digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The signed PostgreSQL advisory-lock key for one deployment purpose: the first eight bytes,
/// big-endian and signed, of the SHA-256 of `gobby:{token}:{purpose}`.
pub fn deployment_advisory_key(purpose: &str, token: &str) -> i64 {
    let digest = Sha256::digest(format!("gobby:{token}:{purpose}").as_bytes());
    let mut head = [0_u8; 8];
    head.copy_from_slice(&digest[..8]);
    i64::from_be_bytes(head)
}

/// The deployment's agent-terminal transition fence key.
pub fn terminal_fence_key(token: &str) -> i64 {
    deployment_advisory_key(TERMINAL_FENCE_PURPOSE, token)
}

/// The `application_name` prefix of the deployment's hub connections (`runner_gate.py:153`).
pub fn hub_application_prefix(token: &str) -> String {
    format!("gobby-hub-{token}-")
}

/// Mirror Python `Path(p).expanduser().resolve()`.
pub fn resolve_user_path(path: &Path) -> PathBuf {
    resolve_lenient(&expand_user(path))
}

/// Python's `expanduser`: a leading `~` names the user's home.
fn expand_user(path: &Path) -> PathBuf {
    let mut components = path.components();
    match components.next() {
        Some(Component::Normal(first)) if first == "~" => match dirs::home_dir() {
            Some(home) => home.join(components.as_path()),
            None => path.to_path_buf(),
        },
        _ => path.to_path_buf(),
    }
}

/// Python's non-strict `Path.resolve()`, which is `posixpath.realpath(strict=False)` on unix:
/// the path is walked one component at a time from `/` or the working directory. A `..` pops
/// the path resolved so far; a symlink (`lstat`) is replaced by its `readlink` target, an
/// absolute one restarting at `/`; anything else, a missing component included, is kept as
/// spelled. A link met again before its target is resolved is a loop and is kept as a path.
///
/// `fs::canonicalize` is not used: `realpath(3)` answers the on-disk case of a
/// case-insensitive volume, where Python keeps the spelling it was given.
#[cfg(unix)]
pub(crate) fn resolve_lenient(path: &Path) -> PathBuf {
    walk_links(path, |_| {}).0
}

/// Why [`resolve_links`] left a path unresolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkUnresolved {
    /// A link was met again before its target was resolved.
    Loop,
    /// A component could not be inspected (its directory denies search, so it may be a link),
    /// or a link's target could not be read.
    Unreadable,
}

/// [`resolve_lenient`]'s walk, refusing where Python keeps a link unresolved: a loop, a
/// component whose `lstat` is denied, or a link whose `readlink` fails. A missing component
/// is kept as spelled, as Python keeps it, and a chain of any length is followed to its end.
#[cfg(unix)]
pub fn resolve_links(path: &Path) -> Result<PathBuf, LinkUnresolved> {
    resolve_links_observing(path, |_| {})
}

/// Resolve a path while reporting each symlink encountered, including linked directories.
#[cfg(unix)]
pub(crate) fn resolve_links_observing(
    path: &Path,
    observe_link: impl FnMut(&Path),
) -> Result<PathBuf, LinkUnresolved> {
    match walk_links(path, observe_link) {
        (resolved, None) => Ok(resolved),
        (_, Some(unresolved)) => Err(unresolved),
    }
}

/// The non-unix walk canonicalizes each existing prefix and cannot tell a loop from a missing
/// name, so it never refuses. Compile-checked only (ruling 31).
#[cfg(not(unix))]
pub fn resolve_links(path: &Path) -> Result<PathBuf, LinkUnresolved> {
    Ok(resolve_lenient(path))
}

/// The resolved path and the first link the walk left unresolved, if any.
#[cfg(unix)]
fn walk_links(
    path: &Path,
    mut observe_link: impl FnMut(&Path),
) -> (PathBuf, Option<LinkUnresolved>) {
    use std::collections::HashMap;
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::OsStrExt as _;

    /// A component still to walk, or the marker that the link before it is fully resolved.
    enum Part {
        Name(OsString),
        Resolved(PathBuf),
    }
    fn parts(path: &OsStr) -> impl DoubleEndedIterator<Item = Part> + '_ {
        path.as_bytes()
            .split(|byte| *byte == b'/')
            .map(|name| Part::Name(OsStr::from_bytes(name).to_owned()))
    }

    let mut rest: Vec<Part> = parts(path.as_os_str()).rev().collect();
    let mut resolved = if path.has_root() {
        PathBuf::from("/")
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
    };
    // A link's resolved target, or `None` while its target is still being walked.
    let mut seen: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
    let mut unresolved = None;
    while let Some(part) = rest.pop() {
        let name = match part {
            Part::Resolved(link) => {
                seen.insert(link, Some(resolved.clone()));
                continue;
            }
            Part::Name(name) => name,
        };
        if name.is_empty() || name == "." {
            continue;
        }
        if name == ".." {
            resolved.pop();
            continue;
        }
        let candidate = resolved.join(&name);
        let is_link = match std::fs::symlink_metadata(&candidate) {
            Ok(metadata) => metadata.file_type().is_symlink(),
            Err(error) => {
                if error.kind() == std::io::ErrorKind::PermissionDenied {
                    unresolved.get_or_insert(LinkUnresolved::Unreadable);
                }
                false
            }
        };
        if !is_link {
            resolved = candidate;
            continue;
        }
        observe_link(&candidate);
        if let Some(known) = seen.get(&candidate) {
            if known.is_none() {
                unresolved.get_or_insert(LinkUnresolved::Loop);
            }
            resolved = known.clone().unwrap_or(candidate);
            continue;
        }
        let Ok(target) = std::fs::read_link(&candidate) else {
            unresolved.get_or_insert(LinkUnresolved::Unreadable);
            resolved = candidate;
            continue;
        };
        if target.has_root() {
            resolved = PathBuf::from("/");
        }
        seen.insert(candidate.clone(), None);
        rest.push(Part::Resolved(candidate));
        rest.extend(parts(target.as_os_str()).rev());
    }
    (resolved, unresolved)
}

/// Python's `ntpath.realpath(strict=False)` resolves through the final-path API, which does
/// answer the on-disk spelling, so each existing prefix is canonicalized and a missing tail is
/// kept as spelled. Compile-checked only (ruling 31).
#[cfg(not(unix))]
pub(crate) fn resolve_lenient(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => resolved.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                resolved.push(name);
                if let Ok(canonical) = resolved.canonicalize() {
                    resolved = strip_verbatim(canonical);
                }
            }
        }
    }
    resolved
}

/// Windows `canonicalize` answers `\\?\C:\..`; Python's `resolve` answers `C:\..`.
#[cfg(windows)]
fn strip_verbatim(path: PathBuf) -> PathBuf {
    let disk = path
        .to_str()
        .and_then(|text| text.strip_prefix(r"\\?\"))
        .filter(|rest| rest.as_bytes().get(1) == Some(&b':'))
        .map(PathBuf::from);
    disk.unwrap_or(path)
}

#[cfg(not(any(unix, windows)))]
fn strip_verbatim(path: PathBuf) -> PathBuf {
    path
}

#[cfg(test)]
#[path = "deployment/tests.rs"]
mod tests;
