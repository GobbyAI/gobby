//! The agent build root's validation, as Python's `validate_build_root` performs it
//! (`src/gobby/config/agent_build.py:26-48`), with its four messages.

use std::path::{Path, PathBuf};

use crate::deployment::resolve_lenient;

/// The configuration key of the agent build root.
pub const AGENT_BUILD_ROOT_KEY: &str = "agent_build.build_root";

/// Returns the canonical build root, or `None` when the setting is unset or empty.
///
/// The root must be an existing absolute directory spelled canonically, so a symlink never
/// redirects a sandbox write grant, and it must not be a filesystem root, `$HOME` or the
/// account's passwd home, which a grant would then cover wholesale.
pub fn validate_build_root(value: Option<&str>) -> Result<Option<PathBuf>, String> {
    validate_against(value, &[dirs::home_dir(), account_home()])
}

/// [`validate_build_root`] against the given account homes, in Python's check order.
fn validate_against(
    value: Option<&str>,
    homes: &[Option<PathBuf>],
) -> Result<Option<PathBuf>, String> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let path = Path::new(value);
    if !path.is_absolute() {
        return Err(format!("agent build root must be absolute: {value}"));
    }
    // `Path` equality compares components, so a trailing separator or a `.` is the same path,
    // as pathlib reads it, while a `..` or a symlink is not.
    if resolve_lenient(path) != path {
        return Err(format!(
            "agent build root must be canonical, with no symlink components: {value}"
        ));
    }
    if !path.is_dir() {
        return Err(format!(
            "agent build root does not exist or is not a directory: {value}"
        ));
    }
    let is_root = path.parent().is_none();
    if is_root || homes.iter().flatten().any(|home| home == path) {
        return Err(format!("agent build root is too broad: {value}"));
    }
    Ok(Some(path.components().collect()))
}

/// The account's home from the passwd entry for this uid, which no environment variable
/// selects (Python's `account_home`).
#[cfg(unix)]
fn account_home() -> Option<PathBuf> {
    use std::ffi::{CStr, OsStr};
    use std::os::unix::ffi::OsStrExt as _;

    let mut buffer: Vec<libc::c_char> = vec![0; 1024];
    loop {
        // SAFETY: `passwd` holds only integers and pointers, for which all-zero is valid.
        let mut entry: libc::passwd = unsafe { std::mem::zeroed() };
        let mut found: *mut libc::passwd = std::ptr::null_mut();
        // SAFETY: getuid cannot fail; `entry`, `buffer` and `found` are live and writable for
        // the call, and `buffer.len()` is the buffer's true length.
        let status = unsafe {
            libc::getpwuid_r(
                libc::getuid(),
                &mut entry,
                buffer.as_mut_ptr(),
                buffer.len(),
                &mut found,
            )
        };
        if status == libc::ERANGE && buffer.len() < 1 << 20 {
            buffer.resize(buffer.len() * 2, 0);
            continue;
        }
        if status != 0 || found.is_null() || entry.pw_dir.is_null() {
            return None;
        }
        // SAFETY: on success `pw_dir` points at a NUL-terminated string inside `buffer`,
        // which is alive and unchanged here.
        let dir = unsafe { CStr::from_ptr(entry.pw_dir) };
        return Some(PathBuf::from(OsStr::from_bytes(dir.to_bytes())));
    }
}

/// Windows has no passwd entry; the profile comes from the known-folder API, which is what
/// Python's Windows `account_home` reads too.
#[cfg(not(unix))]
fn account_home() -> Option<PathBuf> {
    dirs::home_dir()
}

#[cfg(test)]
#[path = "agent_build/tests.rs"]
mod tests;
