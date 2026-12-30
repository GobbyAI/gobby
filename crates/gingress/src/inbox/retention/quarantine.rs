//! Descriptor-relative quarantine retention for the node spool.

use super::{DirectoryPrune, META_SUFFIX, parse_quarantined_at, quarantine_payload_name};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, openat, statat, unlinkat};
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read};
#[cfg(target_os = "macos")]
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, SystemTime};

const MAX_SIDECAR_BYTES: u64 = 64 * 1024;
const DIRECTORY_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// A quarantine directory proven to be owner-controlled and held open for a prune pass.
pub struct QuarantineDirectory(File);

impl QuarantineDirectory {
    /// Open the spool and its quarantine without following either component as a link.
    pub fn open(path: &Path) -> io::Result<Self> {
        let parent = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
        let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let parent = gobby_core::held_directory::open(parent)?;
        let directory = File::from(openat(&parent, name, DIRECTORY_FLAGS, Mode::empty())?);
        let metadata = directory.metadata()?;
        if metadata.uid() != rustix::process::geteuid().as_raw() || metadata.mode() & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "quarantine directory must be owner-controlled",
            ));
        }
        #[cfg(target_os = "macos")]
        if gobby_core::held_directory::acl_allows_write(directory.as_fd())? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "quarantine directory allows mutation by ACL",
            ));
        }
        Ok(Self(directory))
    }

    /// Retire expired pairs and orphans under the held descriptor. Cancellation stops between pairs.
    pub fn prune(
        &self,
        now: SystemTime,
        retention: Duration,
        limit: usize,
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
                result.deleted += self.prune_pair(&payload, cutoff);
            }
        }
        Ok(result)
    }

    fn prune_pair(&self, payload: &str, cutoff: SystemTime) -> usize {
        let meta = format!("{payload}{META_SUFFIX}");
        // Both sidecar spellings can survive a restart. The old Rust writer omitted .json.
        let stem = payload.strip_suffix(".json").unwrap_or(payload);
        let legacy = format!("{stem}{META_SUFFIX}");
        let payload_time = self.regular_mtime(payload);
        let meta_time = self.regular_mtime(&meta);
        let legacy_time = self.regular_mtime(&legacy);
        let timestamp = meta_time
            .and_then(|_| self.sidecar_time(&meta))
            .or_else(|| legacy_time.and_then(|_| self.sidecar_time(&legacy)))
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

    fn sidecar_time(&self, name: &str) -> Option<SystemTime> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = File::from(openat(&self.0, name, flags, Mode::empty()).ok()?);
        let metadata = file.metadata().ok()?;
        if !metadata.is_file()
            || metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.nlink() != 1
            || metadata.len() > MAX_SIDECAR_BYTES
        {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(MAX_SIDECAR_BYTES + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 > MAX_SIDECAR_BYTES {
            return None;
        }
        let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        parse_quarantined_at(value.get("quarantined_at")?.as_str()?)
    }
}

fn payload_name(name: &str) -> Option<Cow<'_, str>> {
    quarantine_payload_name(name)
        .map(Cow::Borrowed)
        .or_else(|| {
            name.strip_suffix(META_SUFFIX)
                .map(|stem| format!("{stem}.json").into())
        })
}
