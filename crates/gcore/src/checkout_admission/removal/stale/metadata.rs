//! Bind a stale worktree to its Git administration entry before touching it.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::files_home::sys;
use crate::{deployment::resolve_links, git_child::GitExit, held_directory};

use super::{StaleWorktreeError, git, missing};
use StaleWorktreeError::{Changed, RegistrationMismatch, RegistrationParked, Unavailable};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Registration {
    entry: String,
    identity: (u64, u64),
    parent: (u64, u64),
    quarantine: Uuid,
    #[serde(default)]
    birth_times: Option<BirthTimes>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct BirthTimes {
    registration: SystemTime,
    parent: SystemTime,
    common: SystemTime,
}

impl Registration {
    pub(super) fn quarantine_name(&self) -> String {
        format!(".gobby-worktree-removal-{}", self.quarantine.simple())
    }
}

pub(super) struct Common {
    path: PathBuf,
    directory: File,
}

impl Common {
    pub(super) fn hold(source: &Path, expected: (u64, u64)) -> Result<Self, StaleWorktreeError> {
        let output = git(
            source,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            None,
        )?;
        if output.status != GitExit::Code(0) {
            return Err(Unavailable);
        }
        let path = std::str::from_utf8(&output.stdout)
            .ok()
            .and_then(|value| value.strip_suffix('\n'))
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .ok_or(Unavailable)?;
        let directory = held_directory::open(&path)?;
        if identity(&directory)? != expected {
            return Err(Changed);
        }
        Ok(Self { path, directory })
    }

    pub(super) fn registration(
        &self,
        path: &Path,
        branch: &str,
    ) -> Result<Registration, StaleWorktreeError> {
        let parent = directory(self.directory.as_raw_fd(), c"worktrees")?;
        let mut selected = None;
        for entry in sys::list_directory(&parent)? {
            let name = sys::c_name(entry.as_bytes())?;
            let Ok(admin) = directory(parent.as_raw_fd(), &name) else {
                continue;
            };
            if !backlink_matches(&admin, path).unwrap_or(false) {
                continue;
            }
            if selected.is_some() || !unlocked_branch(&admin, branch)? {
                return Err(RegistrationMismatch);
            }
            selected = Some(Registration {
                entry,
                identity: identity(&admin)?,
                parent: identity(&parent)?,
                quarantine: Uuid::new_v4(),
                birth_times: Some(BirthTimes {
                    registration: birth_time(&File::from(admin))?,
                    parent: birth_time(&File::from(parent.try_clone()?))?,
                    common: birth_time(&self.directory)?,
                }),
            });
        }
        selected.ok_or(RegistrationMismatch)
    }

    pub(super) fn clear(
        &self,
        record: &Registration,
        path: &Path,
        branch: &str,
        listed: bool,
        before_write: impl FnOnce() -> bool,
    ) -> Result<(), StaleWorktreeError> {
        let birth_times = record.birth_times.ok_or(Changed)?;
        if birth_time(&self.directory)? != birth_times.common {
            return Err(Changed);
        }
        let common = self.directory.as_raw_fd();
        let quarantine_name = record.quarantine_name();
        let quarantine_name = sys::c_name(quarantine_name.as_bytes())?;
        let mut quarantine = optional_directory(common, &quarantine_name)?;
        if !listed && quarantine.is_none() {
            return Ok(());
        }
        let parent = directory(common, c"worktrees")?;
        let parent_fd = parent.as_raw_fd();
        if !same_generation(&parent, record.parent, birth_times.parent)? {
            return Err(Changed);
        }
        let entry = entry_name(&record.entry)?;
        if !before_write()
            || !missing(path)
            || !held_directory::still_names(&self.path, &self.directory)
        {
            return Err(Changed);
        }
        if quarantine.is_none() {
            let admin = directory(parent_fd, &entry)?;
            if !matches_record(&admin, record, path, branch)? {
                return Err(Changed);
            }
            sys::mkdir_at(common, &quarantine_name)?;
            quarantine = Some(directory(common, &quarantine_name)?);
        }
        let quarantine = quarantine.ok_or(Unavailable)?;
        let private = sys::fstat(quarantine.as_fd())?;
        let owner = sys::fstat(self.directory.as_fd())?;
        if private.st_uid != owner.st_uid || private.st_mode & 0o077 != 0 {
            return Err(Changed);
        }
        #[cfg(target_os = "macos")]
        if held_directory::acl_allows_access(quarantine.as_fd())? {
            return Err(Changed);
        }
        // Publish the private directory before moving anything into it. Recovery
        // must distinguish a missing registration from a captured one.
        self.directory.sync_all()?;
        let custody = quarantine.as_raw_fd();
        let candidate = entry_exists(custody, c"candidate")?;
        let verified = optional_directory(custody, c"verified")?;
        match (candidate, verified) {
            (true, None) if !listed => {
                verify_capture(record, path, branch, &parent, &quarantine, &entry)?;
            }
            (false, None) if listed => {
                let admin = directory(parent_fd, &entry)?;
                if !matches_record(&admin, record, path, branch)? || !missing(path) {
                    return Err(Changed);
                }
                match_directory(common, c"worktrees", &parent)?;
                sys::rename_no_replace(parent_fd, &entry, custody, c"candidate")?;
                verify_capture(record, path, branch, &parent, &quarantine, &entry)?;
            }
            (false, Some(_)) if !listed => {}
            (false, None) => {}
            _ => return Err(RegistrationParked(record.quarantine)),
        }
        if let Some(verified) = optional_directory(custody, c"verified")? {
            if !missing(path)
                || !same_generation(&verified, record.identity, birth_times.registration)?
            {
                return Err(RegistrationParked(record.quarantine));
            }
            sys::sync_directory(&parent)
                .and_then(|()| sys::sync_directory(&quarantine))
                .and_then(|()| empty_private_tree(&verified, record.identity.0))
                .and_then(|()| unlink_directory(custody, c"verified", &verified))
                .map_err(|_| RegistrationParked(record.quarantine))?;
        }
        unlink_directory(common, &quarantine_name, &quarantine)?;
        self.directory.sync_all()?;
        Ok(())
    }
}

fn verify_capture(
    record: &Registration,
    path: &Path,
    branch: &str,
    parent: &OwnedFd,
    quarantine: &OwnedFd,
    entry: &CStr,
) -> Result<(), StaleWorktreeError> {
    let custody = quarantine.as_raw_fd();
    let matches = directory(custody, c"candidate")
        .and_then(|candidate| matches_record(&candidate, record, path, branch));
    if matches!(matches, Ok(true)) && missing(path) {
        return sys::rename_no_replace(custody, c"candidate", custody, c"verified")
            .and_then(|()| sys::sync_directory(parent))
            .map_err(|_| RegistrationParked(record.quarantine));
    }
    match sys::rename_no_replace(custody, c"candidate", parent.as_raw_fd(), entry) {
        Ok(()) => Err(Changed),
        Err(_) => Err(RegistrationParked(record.quarantine)),
    }
}

fn entry_name(entry: &str) -> Result<CString, StaleWorktreeError> {
    if entry.is_empty() || matches!(entry, "." | "..") || entry.contains('/') {
        return Err(RegistrationMismatch);
    }
    Ok(sys::c_name(entry.as_bytes())?)
}

fn directory(parent: libc::c_int, name: &CStr) -> io::Result<OwnedFd> {
    sys::open_at(parent, name, sys::DIRECTORY_FLAGS, 0)
}

fn optional_directory(parent: libc::c_int, name: &CStr) -> io::Result<Option<OwnedFd>> {
    match directory(parent, name) {
        Ok(directory) => Ok(Some(directory)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn identity(directory: &impl AsFd) -> io::Result<(u64, u64)> {
    let id = sys::identity(&sys::fstat(directory.as_fd())?);
    Ok((id.dev, id.ino))
}

fn birth_time(file: &File) -> io::Result<SystemTime> {
    let created = file.metadata()?.created()?;
    if created <= SystemTime::UNIX_EPOCH {
        return Err(io::Error::other(
            "the administration directory has no usable birth time",
        ));
    }
    Ok(created)
}

fn same_generation(directory: &OwnedFd, id: (u64, u64), created: SystemTime) -> io::Result<bool> {
    Ok(identity(directory)? == id && birth_time(&File::from(directory.try_clone()?))? == created)
}

fn entry_exists(parent: libc::c_int, name: &CStr) -> io::Result<bool> {
    match sys::stat_at(parent, name) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn match_directory(parent: libc::c_int, name: &CStr, held: &OwnedFd) -> io::Result<()> {
    let current = sys::identity(&sys::stat_at(parent, name)?);
    if (current.dev, current.ino) != identity(held)? {
        return Err(io::Error::other("the quarantined directory changed"));
    }
    Ok(())
}

fn unlink_directory(parent: libc::c_int, name: &CStr, held: &OwnedFd) -> io::Result<()> {
    match_directory(parent, name, held)?;
    sys::unlink_at(parent, name, libc::AT_REMOVEDIR)
}

// Git no longer reaches this administration tree. Keep every unlink relative
// to the held private directory and refuse symlink traversal and mount crossings.
fn empty_private_tree(root: &OwnedFd, device: u64) -> io::Result<()> {
    let mut stack = vec![(root.try_clone()?, sys::list_directory(root)?, None)];
    while let Some((held, pending, _)) = stack.last_mut() {
        if let Some(entry) = pending.pop() {
            let parent = held.as_raw_fd();
            let name = sys::c_name(entry.as_bytes())?;
            let status = sys::stat_at(parent, &name)?;
            let id = sys::identity(&status);
            if id.dev != device {
                return Err(io::Error::other("the quarantined tree crosses a mount"));
            }
            if sys::kind(&status) == libc::S_IFDIR {
                let child = directory(parent, &name)?;
                if identity(&child)? != (id.dev, id.ino) {
                    return Err(io::Error::other("a quarantined directory changed"));
                }
                let pending = sys::list_directory(&child)?;
                stack.push((child, pending, Some(name)));
            } else {
                sys::unlink_at(parent, &name, 0)?;
            }
        } else if let Some((child, _, Some(name))) = stack.pop()
            && let Some((parent, _, _)) = stack.last()
        {
            unlink_directory(parent.as_raw_fd(), &name, &child)?;
        }
    }
    Ok(())
}

fn small_record(directory: &OwnedFd, name: &CStr) -> io::Result<String> {
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    let file = sys::open_at(directory.as_raw_fd(), name, flags, 0)?;
    if sys::kind(&sys::fstat(file.as_fd())?) != libc::S_IFREG {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut value = String::new();
    let cap = libc::PATH_MAX as usize + 1;
    File::from(file)
        .take(cap as u64 + 1)
        .read_to_string(&mut value)?;
    if value.len() > cap {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(value)
}

fn backlink_matches(admin: &OwnedFd, path: &Path) -> io::Result<bool> {
    let value = small_record(admin, c"gitdir")?;
    let backlink = Path::new(value.strip_suffix('\n').unwrap_or(&value));
    if !backlink.is_absolute() {
        return Ok(false);
    }
    let resolve = |path: &Path| resolve_links(path).map_err(|_| io::ErrorKind::InvalidData);
    Ok(resolve(backlink)? == resolve(&path.join(".git"))?)
}

fn unlocked_branch(admin: &OwnedFd, branch: &str) -> io::Result<bool> {
    match sys::stat_at(admin.as_raw_fd(), c"locked") {
        Ok(_) => return Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    Ok(small_record(admin, c"HEAD")? == format!("ref: {branch}\n"))
}

fn matches_record(
    admin: &OwnedFd,
    record: &Registration,
    path: &Path,
    branch: &str,
) -> io::Result<bool> {
    let Some(birth_times) = record.birth_times else {
        return Ok(false);
    };
    Ok(
        same_generation(admin, record.identity, birth_times.registration)?
            && backlink_matches(admin, path)?
            && unlocked_branch(admin, branch)?,
    )
}
