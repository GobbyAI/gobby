//! A daemon-owned run record can retain the identity of a temporary directory.

use super::monitor::current_uid;
#[cfg(target_os = "macos")]
use gobby_core::held_directory;
use rustix::fs::{Mode, OFlags, openat};
use serde::{Deserialize, Serialize};
use std::fs::{File, Metadata};
use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt;
use std::time::{Duration, UNIX_EPOCH};
use uuid::Uuid;

/// Persist this only in the daemon's trusted run state. A decoded record does not
/// confer startup authority or establish that the run has stopped.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RunTempBinding {
    run_id: Uuid,
    leaf: String,
    parent: DirectoryIdentity,
    temp: DirectoryIdentity,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct DirectoryIdentity {
    device: u64,
    inode: u64,
    created: Duration,
}

impl RunTempBinding {
    /// Bind a freshly allocated directory held by its launcher to its name in the
    /// admitted temporary parent. Neither descriptor is opened from recorded text.
    pub fn capture(run_id: Uuid, parent: &File, leaf: &str, temp: &File) -> io::Result<Self> {
        let binding = Self {
            run_id,
            leaf: leaf.to_owned(),
            parent: DirectoryIdentity::read(&parent.metadata()?)?,
            temp: temp_identity(temp)?,
        };
        binding.reopen(run_id, parent)?;
        Ok(binding)
    }

    /// Recover a held descriptor after the caller admits the parent and run. This
    /// opens the directory for verification and performs no cleanup.
    pub fn reopen(&self, expected_run: Uuid, parent: &File) -> io::Result<File> {
        if self.run_id != expected_run
            || self.parent != DirectoryIdentity::read(&parent.metadata()?)?
        {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "unbound run or temp parent",
            ));
        }
        let leaf = self.leaf.as_str();
        if leaf.is_empty() || leaf == "." || leaf == ".." || leaf.contains(['/', '\0']) {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "invalid run temp leaf",
            ));
        }
        let temp = File::from(openat(
            parent,
            leaf,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        if self.temp != temp_identity(&temp)? {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "run temp identity changed",
            ));
        }
        Ok(temp)
    }
}

impl DirectoryIdentity {
    fn read(meta: &Metadata) -> io::Result<Self> {
        if !meta.is_dir() {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "run temp identity requires a directory",
            ));
        }
        // Refuse recovery when the filesystem cannot distinguish inode generations.
        let created = meta
            .created()?
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?;
        Ok(Self {
            device: meta.dev(),
            inode: meta.ino(),
            created,
        })
    }
}

fn temp_identity(temp: &File) -> io::Result<DirectoryIdentity> {
    let meta = temp.metadata()?;
    if meta.uid() != current_uid() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "untrusted run temp directory",
        ));
    }
    #[cfg(target_os = "macos")]
    if held_directory::has_extended_acl(temp)? {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "run temp directory has an extended ACL",
        ));
    }
    DirectoryIdentity::read(&meta)
}

#[cfg(test)]
mod tests;
