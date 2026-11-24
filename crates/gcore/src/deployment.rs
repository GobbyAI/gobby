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

/// Python's non-strict `Path.resolve()` (`os.path.realpath(strict=False)`): the path is made
/// absolute, then walked one component at a time. A `..` pops the prefix resolved so far, an
/// existing prefix has its symlinks resolved, and a component that does not exist stays
/// lexical.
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

#[cfg(not(windows))]
fn strip_verbatim(path: PathBuf) -> PathBuf {
    path
}

#[cfg(test)]
#[path = "deployment/tests.rs"]
mod tests;
