//! Descriptor-relative quarantine retention for the node spool.

use super::{DirectoryPrune, META_SUFFIX, parse_quarantined_at, quarantine_payload_name};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, mkdirat, openat, statat, unlinkat};
use rustix::io::Errno;
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, SystemTime};

const QUARANTINE: &str = "quarantine";
const DIRECTORY_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// A node hook spool held below the owner-controlled Gobby home.
pub struct NodeHookInbox(File);

impl NodeHookInbox {
    /// Open `hooks/inbox` component by component beneath its Gobby home.
    pub fn open(path: &Path) -> io::Result<Self> {
        let hooks = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        if path.file_name() != Some(OsStr::new("inbox"))
            || hooks.file_name() != Some(OsStr::new("hooks"))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "expected node hooks/inbox",
            ));
        }
        let home = hooks.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let home = owner_controlled(gobby_core::held_directory::open(home)?)?;
        let hooks = open_owned_child(&home, "hooks")?;
        Ok(Self(open_owned_child(&hooks, "inbox")?))
    }

    /// Create and hold a private spool subdirectory, or hold its existing owner-controlled inode.
    pub fn create_child(&self, name: &str) -> io::Result<File> {
        if Path::new(name).file_name() != Some(OsStr::new(name)) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        match mkdirat(&self.0, name, Mode::RWXU) {
            Ok(()) => self.0.sync_all()?,
            Err(Errno::EXIST) => (),
            Err(error) => return Err(error.into()),
        }
        open_owned_child(&self.0, name)
    }

    /// Make changes to the inbox directory durable.
    pub fn sync_all(&self) -> io::Result<()> {
        self.0.sync_all()
    }
}

impl AsFd for NodeHookInbox {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

/// An owner-controlled quarantine directory held open for a write or prune pass.
pub struct QuarantineDirectory(File);

impl QuarantineDirectory {
    /// Open the quarantine beneath the trusted node spool without following links.
    pub fn open(path: &Path) -> io::Result<Self> {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        if path.file_name() != Some(OsStr::new(QUARANTINE)) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let inbox = NodeHookInbox::open(parent)?;
        Ok(Self(open_owned_child(&inbox.0, QUARANTINE)?))
    }

    /// Create or open quarantine beneath the already verified spool.
    pub fn create(inbox: &NodeHookInbox) -> io::Result<Self> {
        Ok(Self(inbox.create_child(QUARANTINE)?))
    }

    /// Make staged changes to the quarantine directory durable.
    pub fn sync_all(&self) -> io::Result<()> {
        self.0.sync_all()
    }

    /// Retire expired pairs and orphans under the held descriptor. Cancellation stops between pairs.
    pub fn prune(
        &self,
        now: SystemTime,
        retention: Duration,
        limit: usize,
        sidecar_bytes: u64,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<DirectoryPrune> {
        let mut result = DirectoryPrune::default();
        let Some(cutoff) = now.checked_sub(retention) else {
            return Ok(result);
        };
        let mut seen = BTreeSet::new();
        for entry in Dir::read_from(&self.0)? {
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if matches!(name, b"." | b"..") {
                continue;
            }
            if cancelled() || result.examined >= limit {
                result.truncated = true;
                break;
            }
            result.examined += 1;
            let Ok(name) = std::str::from_utf8(name) else {
                continue;
            };
            let Some(payload) = payload_name(name) else {
                continue;
            };
            if seen.insert(payload.as_ref().to_owned()) {
                result.deleted += self.prune_pair(&payload, cutoff, sidecar_bytes);
            }
        }
        Ok(result)
    }

    fn prune_pair(&self, payload: &str, cutoff: SystemTime, sidecar_bytes: u64) -> usize {
        let meta = format!("{payload}{META_SUFFIX}");
        // Both sidecar spellings can survive a restart. The old Rust writer omitted .json.
        let stem = payload.strip_suffix(".json").unwrap_or(payload);
        let legacy = format!("{stem}{META_SUFFIX}");
        let payload_time = self.regular_mtime(payload);
        let meta_time = self.regular_mtime(&meta);
        let legacy_time = self.regular_mtime(&legacy);
        let timestamp = meta_time
            .and_then(|_| self.sidecar_time(&meta, sidecar_bytes))
            .or_else(|| legacy_time.and_then(|_| self.sidecar_time(&legacy, sidecar_bytes)))
            .or(payload_time)
            .or(meta_time)
            .or(legacy_time);
        if timestamp.is_none_or(|time| time >= cutoff) {
            return 0;
        }
        [
            (payload, payload_time),
            (meta.as_str(), meta_time),
            (legacy.as_str(), legacy_time),
        ]
        .into_iter()
        .filter(|(name, mtime)| {
            mtime.is_some() && unlinkat(&self.0, *name, AtFlags::empty()).is_ok()
        })
        .count()
    }

    fn regular_mtime(&self, name: &str) -> Option<SystemTime> {
        let stat = statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW).ok()?;
        if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
            return None;
        }
        chrono::DateTime::from_timestamp(stat.st_mtime, stat.st_mtime_nsec.try_into().ok()?)
            .map(Into::into)
    }

    fn sidecar_time(&self, name: &str, limit: u64) -> Option<SystemTime> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = File::from(openat(&self.0, name, flags, Mode::empty()).ok()?);
        let metadata = file.metadata().ok()?;
        if !metadata.is_file()
            || metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.nlink() != 1
            || metadata.len() > limit
        {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(limit.checked_add(1)?)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 > limit {
            return None;
        }
        let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        parse_quarantined_at(value.get("quarantined_at")?.as_str()?)
    }
}

impl AsFd for QuarantineDirectory {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

fn open_owned_child(parent: &File, name: &str) -> io::Result<File> {
    owner_controlled(File::from(openat(
        parent,
        name,
        DIRECTORY_FLAGS,
        Mode::empty(),
    )?))
}

fn owner_controlled(directory: File) -> io::Result<File> {
    let metadata = directory.metadata()?;
    if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "node spool directories must be owner-controlled",
        ));
    }
    #[cfg(target_os = "macos")]
    if gobby_core::held_directory::acl_allows_write(directory.as_fd())? {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "node spool directory allows mutation by ACL",
        ));
    }
    Ok(directory)
}

fn payload_name(name: &str) -> Option<Cow<'_, str>> {
    quarantine_payload_name(name)
        .map(Cow::Borrowed)
        .or_else(|| {
            name.strip_suffix(META_SUFFIX)
                .map(|stem| format!("{stem}.json").into())
        })
}
