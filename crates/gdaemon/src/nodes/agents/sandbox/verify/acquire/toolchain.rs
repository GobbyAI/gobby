//! Find the Node.js and npm that install SRT, and warn when another account can change them.
//!
//! Like Python, the installer runs the tools the operator's `PATH` names. A warning is no
//! refusal: on a shared machine, whoever can change these tools can run code as the operator.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Where Python's `shutil.which` looks when `PATH` is unset.
#[cfg(target_os = "macos")]
pub(super) const DEFAULT_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
#[cfg(not(target_os = "macos"))]
pub(super) const DEFAULT_PATH: &str = "/bin:/usr/bin";

const MAX_LINKS: usize = 40;
#[cfg(target_os = "macos")]
const MACOS_ADMIN_GROUP: u32 = 80;

/// The first `name` on `search` that the operator can execute, as Python's `shutil.which` finds
/// it: relative entries count, and an empty `search` finds nothing.
pub(super) fn find_tool(search: &OsStr, name: &str) -> Option<PathBuf> {
    if search.is_empty() {
        return None;
    }
    std::env::split_paths(search)
        .map(|directory| directory.join(name))
        .find(|candidate| {
            fs::metadata(candidate).is_ok_and(|metadata| !metadata.is_dir())
                && rustix::fs::access(candidate, rustix::fs::Access::EXEC_OK).is_ok()
        })
}

/// Warn once per path when an account other than the operator or root can change `tool`, or any
/// folder or link on the way to it.
pub(super) fn warn_if_shared(tool: &Path, checked: &mut HashSet<PathBuf>) {
    for warning in shared_write_warnings(tool, checked) {
        crate::logging::raw_stderr(&warning);
    }
}

fn shared_write_warnings(tool: &Path, checked: &mut HashSet<PathBuf>) -> Vec<String> {
    // SAFETY: geteuid has no arguments or caller obligations.
    let operator = unsafe { libc::geteuid() };
    let mut warnings = Vec::new();
    // Walk as the kernel does, one part at a time: resolving a whole path first would skip the
    // folders that hold its links.
    let tool = std::path::absolute(tool).unwrap_or_else(|_| tool.to_path_buf());
    let mut pending = parts_last_first(&tool);
    let mut reached = PathBuf::new();
    let mut links = 0;
    while let Some(part) = pending.pop() {
        if part == "." {
            continue;
        }
        if part == ".." {
            reached.pop();
            continue;
        }
        reached.push(part);
        if checked.insert(reached.clone()) {
            warnings.extend(shared_write_warning(&reached, operator));
        }
        if let Ok(target) = fs::read_link(&reached) {
            links += 1;
            if links > MAX_LINKS {
                break;
            }
            reached.pop();
            pending.extend(parts_last_first(&target));
        }
    }
    warnings
}

fn parts_last_first(path: &Path) -> Vec<OsString> {
    path.components()
        .rev()
        .map(|part| part.as_os_str().to_owned())
        .collect()
}

fn shared_write_warning(path: &Path, operator: u32) -> Option<String> {
    let reason = match other_writer(path, operator) {
        Ok(reason) => reason?.to_owned(),
        Err(error) => format!("its permissions could not be read ({error})"),
    };
    Some(format!(
        "Warning: {}: {reason}. An account that can change it can run code as you. \
         The installation continues.",
        path.display()
    ))
}

/// Why an account other than `operator` or root can change `path`.
fn other_writer(path: &Path, operator: u32) -> io::Result<Option<&'static str>> {
    let metadata = fs::symlink_metadata(path)?;
    let reason = mode_writer(
        metadata.uid(),
        metadata.gid(),
        effective_mode(&metadata),
        operator,
    );
    #[cfg(target_os = "macos")]
    if reason.is_none() && !metadata.is_symlink() && acl_allows_write(path)? {
        return Ok(Some("its access control list lets an account write to it"));
    }
    Ok(reason)
}

/// The mode bits that let an account change what `metadata` names.
fn effective_mode(metadata: &Metadata) -> u32 {
    // A link's own bits mean nothing, and nobody can replace another account's entry in a
    // root-owned sticky folder such as /tmp.
    let sticky = metadata.is_dir() && metadata.uid() == 0 && metadata.mode() & 0o1000 != 0;
    if metadata.is_symlink() || sticky {
        0
    } else {
        metadata.mode()
    }
}

fn mode_writer(owner: u32, group: u32, mode: u32, operator: u32) -> Option<&'static str> {
    if owner != 0 && owner != operator {
        Some("another account owns it")
    } else if mode & 0o002 != 0 {
        Some("every account can write to it")
    } else if mode & 0o020 != 0 && !is_administrator_group(group) {
        Some("the accounts in its group can write to it")
    } else {
        None
    }
}

/// Homebrew's folders are writable by the macOS admin group, whose members can already act as
/// root.
#[cfg(target_os = "macos")]
fn is_administrator_group(group: u32) -> bool {
    group == 0 || group == MACOS_ADMIN_GROUP
}

/// A group with the operator's own number is no exception: its number does not prove that it has
/// no other members.
#[cfg(not(target_os = "macos"))]
fn is_administrator_group(group: u32) -> bool {
    group == 0
}

#[cfg(target_os = "macos")]
fn acl_allows_write(path: &Path) -> io::Result<bool> {
    use std::os::fd::AsFd;
    use std::os::unix::fs::OpenOptionsExt;

    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    gobby_core::held_directory::acl_allows_write(file.as_fd())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const OPERATOR: u32 = 501;
    const DEVELOPERS: u32 = 700;

    #[test]
    fn accounts_that_can_change_a_tool_are_named() {
        let warns = |owner, group, mode| mode_writer(owner, group, mode, OPERATOR).is_some();

        assert!(warns(502, DEVELOPERS, 0o755), "another owner");
        assert!(warns(OPERATOR, DEVELOPERS, 0o757), "every account");
        assert!(warns(OPERATOR, DEVELOPERS, 0o775), "a developer group");
        assert!(
            warns(OPERATOR, OPERATOR, 0o775),
            "a group with the operator's number can have other members"
        );
        assert!(!warns(OPERATOR, DEVELOPERS, 0o755), "a private folder");
        assert!(!warns(0, 0, 0o775), "root's folder");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn homebrew_folder_writable_by_the_admin_group_gives_no_warning() {
        assert_eq!(
            mode_writer(OPERATOR, MACOS_ADMIN_GROUP, 0o775, OPERATOR),
            None
        );
    }

    #[test]
    fn a_shared_folder_behind_a_link_is_named_once() -> Result<()> {
        let home = tempfile::tempdir()?;
        let home = fs::canonicalize(home.path())?;
        let (bin, shared) = (home.join("bin"), home.join("shared"));
        fs::create_dir(&bin)?;
        fs::create_dir(&shared)?;
        fs::write(shared.join("node"), [])?;
        symlink("../shared/node", bin.join("node"))?;
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o777))?;
        let mut checked = HashSet::new();
        let naming = |warnings: Vec<String>| {
            let prefix = format!("Warning: {}: ", shared.display());
            warnings
                .iter()
                .filter(|line| line.starts_with(&prefix))
                .count()
        };

        assert_eq!(
            naming(shared_write_warnings(&bin.join("node"), &mut checked)),
            1
        );
        assert_eq!(
            naming(shared_write_warnings(&bin.join("node"), &mut checked)),
            0
        );
        Ok(())
    }

    /// Whoever can write to `shared` can point `bin` at other tools.
    #[test]
    fn a_shared_folder_that_holds_a_linked_folder_is_named() -> Result<()> {
        let home = tempfile::tempdir()?;
        let home = fs::canonicalize(home.path())?;
        let (shared, private) = (home.join("shared"), home.join("private"));
        fs::create_dir(&shared)?;
        fs::create_dir(&private)?;
        fs::write(private.join("node"), [])?;
        symlink("../private", shared.join("bin"))?;
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o777))?;

        let warnings = shared_write_warnings(&shared.join("bin/node"), &mut HashSet::new());

        let prefix = format!("Warning: {}: ", shared.display());
        assert!(
            warnings.iter().any(|line| line.starts_with(&prefix)),
            "{warnings:?}"
        );
        Ok(())
    }

    #[test]
    fn a_tool_the_operator_cannot_execute_does_not_hide_a_later_tool() -> Result<()> {
        let home = tempfile::tempdir()?;
        let (first, second) = (home.path().join("first"), home.path().join("second"));
        for (folder, mode) in [(&first, 0o611), (&second, 0o755)] {
            fs::create_dir(folder)?;
            fs::write(folder.join("node"), [])?;
            fs::set_permissions(folder.join("node"), fs::Permissions::from_mode(mode))?;
        }

        let search = std::env::join_paths([&first, &second])?;

        assert_eq!(find_tool(&search, "node"), Some(second.join("node")));
        Ok(())
    }

    #[test]
    fn a_relative_path_entry_is_searched() -> Result<()> {
        let home = tempfile::tempdir()?;
        let home = fs::canonicalize(home.path())?;
        fs::write(home.join("node"), [])?;
        fs::set_permissions(home.join("node"), fs::Permissions::from_mode(0o755))?;
        let to_root: PathBuf = std::env::current_dir()?
            .components()
            .skip(1)
            .map(|_| "..")
            .collect();
        let relative = to_root.join(home.strip_prefix("/")?);

        assert_eq!(
            find_tool(relative.as_os_str(), "node"),
            Some(relative.join("node"))
        );
        Ok(())
    }

    #[test]
    fn a_dangling_link_does_not_hide_a_later_tool() -> Result<()> {
        let home = tempfile::tempdir()?;
        let (first, second) = (home.path().join("first"), home.path().join("second"));
        fs::create_dir(&first)?;
        fs::create_dir(&second)?;
        symlink("missing", first.join("node"))?;
        let node = second.join("node");
        fs::write(&node, [])?;
        fs::set_permissions(&node, fs::Permissions::from_mode(0o755))?;

        let search = std::env::join_paths([&first, &second])?;

        assert_eq!(find_tool(&search, "node"), Some(node));
        Ok(())
    }
}
