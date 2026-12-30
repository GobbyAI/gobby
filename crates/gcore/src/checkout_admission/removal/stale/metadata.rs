//! Bind a stale worktree to its Git administration entry before touching it.

use std::ffi::{CStr, CString};
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};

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
            let admin = directory(parent.as_raw_fd(), &name)?;
            if !backlink_matches(&admin, path)? {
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
        let common = self.directory.as_raw_fd();
        let quarantine_name = format!(".gobby-worktree-removal-{}", record.quarantine.simple());
        let quarantine_path = self.path.join(&quarantine_name);
        let quarantine_name = sys::c_name(quarantine_name.as_bytes())?;
        let mut quarantine = optional_directory(common, &quarantine_name)?;
        if !listed && quarantine.is_none() {
            return Ok(());
        }
        let parent = directory(common, c"worktrees")?;
        let parent_fd = parent.as_raw_fd();
        if identity(&parent)? != record.parent {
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
        let custody = quarantine.as_raw_fd();
        let candidate = optional_directory(custody, c"candidate")?;
        let verified = optional_directory(custody, c"verified")?;
        match (candidate, verified) {
            (Some(candidate), None) => {
                self.verify_capture(
                    &candidate,
                    record,
                    path,
                    branch,
                    &parent,
                    &quarantine,
                    &entry,
                )?;
            }
            (None, None) if listed => {
                let admin = directory(parent_fd, &entry)?;
                if !matches_record(&admin, record, path, branch)? || !missing(path) {
                    return Err(Changed);
                }
                sys::rename_no_replace(parent_fd, &entry, custody, c"candidate")?;
                let candidate = directory(custody, c"candidate")
                    .map_err(|_| RegistrationParked(record.quarantine))?;
                self.verify_capture(
                    &candidate,
                    record,
                    path,
                    branch,
                    &parent,
                    &quarantine,
                    &entry,
                )?;
            }
            (None, Some(verified)) if identity(&verified)? == record.identity => {}
            (None, None) => {}
            _ => return Err(RegistrationParked(record.quarantine)),
        }
        if let Some(verified) = optional_directory(custody, c"verified")? {
            if !missing(path)
                || identity(&verified)? != record.identity
                || !directory_names(&quarantine_path, &quarantine)
                || !directory_names(&quarantine_path.join("verified"), &verified)
            {
                return Err(RegistrationParked(record.quarantine));
            }
            fs::remove_dir_all(quarantine_path.join("verified"))
                .map_err(|_| RegistrationParked(record.quarantine))?;
        }
        if directory_names(&quarantine_path, &quarantine) {
            sys::unlink_at(common, &quarantine_name, libc::AT_REMOVEDIR)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn verify_capture(
        &self,
        candidate: &OwnedFd,
        record: &Registration,
        path: &Path,
        branch: &str,
        parent: &OwnedFd,
        quarantine: &OwnedFd,
        entry: &CStr,
    ) -> Result<(), StaleWorktreeError> {
        let custody = quarantine.as_raw_fd();
        if matches_record(candidate, record, path, branch).unwrap_or(false) && missing(path) {
            return sys::rename_no_replace(custody, c"candidate", custody, c"verified")
                .map_err(|_| RegistrationParked(record.quarantine));
        }
        match sys::rename_no_replace(custody, c"candidate", parent.as_raw_fd(), entry) {
            Ok(()) => Err(Changed),
            Err(_) => Err(RegistrationParked(record.quarantine)),
        }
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

fn directory_names(path: &Path, directory: &OwnedFd) -> bool {
    use std::os::unix::fs::MetadataExt;

    match (path.symlink_metadata(), identity(directory)) {
        (Ok(metadata), Ok(id)) => metadata.is_dir() && (metadata.dev(), metadata.ino()) == id,
        _ => false,
    }
}

fn small_record(directory: &OwnedFd, name: &CStr) -> io::Result<String> {
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    let file = sys::open_at(directory.as_raw_fd(), name, flags, 0)?;
    if sys::kind(&sys::fstat(file.as_fd())?) != libc::S_IFREG {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut value = String::new();
    File::from(file).take(4097).read_to_string(&mut value)?;
    if value.len() > 4096 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(value)
}

fn backlink_matches(admin: &OwnedFd, path: &Path) -> io::Result<bool> {
    let value = small_record(admin, c"gitdir")?;
    let backlink = Path::new(value.strip_suffix('\n').unwrap_or(&value));
    Ok(backlink.is_absolute() && resolve_links(backlink)? == resolve_links(&path.join(".git"))?)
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
    Ok(identity(admin)? == record.identity
        && backlink_matches(admin, path)?
        && unlocked_branch(admin, branch)?)
}
