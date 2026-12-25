//! Reads of one file below a held root that refuse links, shared files and changing files.

use std::fs::{File, Metadata};
use std::path::Path;

use gobby_core::files_home::{Admitted, FilesHomeError, ReadOnlyFilesHome, RelPath, Untrusted};
use gobby_sessions::execution_chain::rollout_prefix::RolloutPrefix;
use sha2::Sha256;

pub(crate) enum ReadWindow {
    /// At most this many bytes from the end of the file.
    Tail(u64),
}

/// Why a held read returned nothing.
pub(crate) enum HeldRead {
    /// The file changed during the read.
    Changing,
    /// Outside the window, a link, not one regular file, or unreadable.
    Refused,
}

/// The `window` of the file at `relative` below the held `root`, and its start offset in the
/// file. No part may be a link; the file must be regular with one link and must not change
/// during the read. A `readable` root may be open to group and other reads and is held in
/// place; a private one may climb to its private parent.
pub(crate) fn read_held(
    root: &Path,
    relative: RelPath,
    window: ReadWindow,
    readable: bool,
) -> Option<(Vec<u8>, u64)> {
    read_snapshot(root, relative, window, readable).ok()
}

/// [`read_held`], naming why a read returned nothing.
pub(crate) fn read_snapshot(
    root: &Path,
    relative: RelPath,
    window: ReadWindow,
    readable: bool,
) -> Result<(Vec<u8>, u64), HeldRead> {
    let (home, relative) = if readable {
        let home = ReadOnlyFilesHome::hold_readable(root).map_err(|_| HeldRead::Refused)?;
        (home, relative)
    } else {
        hold_rollout_root(root, relative).ok_or(HeldRead::Refused)?
    };
    read_from(&home, &relative, |_, length| match window {
        ReadWindow::Tail(limit) => Ok(length.saturating_sub(limit)),
    })
}

/// The bytes of a rollout read past its saved prefix.
pub(crate) struct Appended {
    /// The running hash of the verified prefix, or `None` when `bytes` start at byte 0.
    pub(crate) hash: Option<Sha256>,
    pub(crate) bytes: Vec<u8>,
}

/// The rollout at `relative` below the private `root` past the part of `prefix` it still
/// verifies: when its length and SHA-256 match the file's first bytes, the bytes after it;
/// otherwise the whole file. The same holds and snapshot checks as [`read_snapshot`] apply.
pub(crate) fn read_appended(
    root: &Path,
    relative: RelPath,
    prefix: Option<&RolloutPrefix>,
) -> Result<Appended, HeldRead> {
    let (home, relative) = hold_rollout_root(root, relative).ok_or(HeldRead::Refused)?;
    let mut hash = None;
    let (bytes, _) = read_from(&home, &relative, |file, length| {
        let Some(prefix) = prefix.filter(|prefix| prefix.size <= length) else {
            return Ok(0);
        };
        let mut handle: &File = file.get();
        hash = prefix.verified_hash(&mut handle);
        Ok(if hash.is_some() { prefix.size } else { 0 })
    })?;
    Ok(Appended { hash, bytes })
}

/// Read the file at `relative` from the offset `start` picks for its length to its end,
/// refusing a file that changes during the read.
fn read_from(
    home: &ReadOnlyFilesHome,
    relative: &RelPath,
    start: impl FnOnce(&Admitted<File>, u64) -> Result<u64, HeldRead>,
) -> Result<(Vec<u8>, u64), HeldRead> {
    use HeldRead::{Changing, Refused};
    let file = home.open_read(relative).map_err(|_| Refused)?;
    let before = file.get().metadata().map_err(|_| Refused)?;
    let length = file.len();
    if before.len() != length {
        return Err(Changing);
    }
    let offset = start(&file, length)?;
    let mut bytes = Vec::new();
    home.read_range(&file, offset..length, &mut bytes)
        .map_err(|_| Refused)?;
    let after = home.open_read(relative).map_err(|_| Refused)?;
    if file.identity() != after.identity() {
        return Err(Changing);
    }
    if !same_snapshot(&before, &after.get().metadata().map_err(|_| Refused)?) {
        return Err(Changing);
    }
    Ok((bytes, offset))
}

fn hold_rollout_root(root: &Path, relative: RelPath) -> Option<(ReadOnlyFilesHome, RelPath)> {
    match ReadOnlyFilesHome::hold(root) {
        Ok(home) => Some((home, relative)),
        // Codex can make its sessions directory readable inside a private home.
        // Keep that directory as the first component of every admitted read.
        Err(FilesHomeError::Untrusted(Untrusted::RootMode)) => {
            let name = root.file_name()?.to_str()?;
            let relative = RelPath::new(&format!("{name}/{}", relative.as_str())).ok()?;
            Some((ReadOnlyFilesHome::hold(root.parent()?).ok()?, relative))
        }
        Err(_) => None,
    }
}

fn same_snapshot(before: &Metadata, after: &Metadata) -> bool {
    if before.len() != after.len()
        || before
            .modified()
            .ok()
            .zip(after.modified().ok())
            .is_none_or(|(left, right)| left != right)
    {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (
            before.dev(),
            before.ino(),
            before.ctime(),
            before.ctime_nsec(),
        ) == (after.dev(), after.ino(), after.ctime(), after.ctime_nsec())
    }
    #[cfg(not(unix))]
    {
        before
            .created()
            .ok()
            .zip(after.created().ok())
            .is_some_and(|(left, right)| left == right)
    }
}
