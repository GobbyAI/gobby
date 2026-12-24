//! Reads of one file below a held root that refuse links, shared files and changing files.

use std::fs::Metadata;
use std::path::Path;

use gobby_core::files_home::{FilesHomeError, ReadOnlyFilesHome, RelPath, Untrusted};

pub(crate) enum ReadWindow {
    Complete(u64),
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
    use HeldRead::{Changing, Refused};
    let (home, relative) = if readable {
        let home = ReadOnlyFilesHome::hold_readable(root).map_err(|_| Refused)?;
        (home, relative)
    } else {
        hold_rollout_root(root, relative).ok_or(Refused)?
    };
    let file = home.open_read(&relative).map_err(|_| Refused)?;
    let before = file.get().metadata().map_err(|_| Refused)?;
    let length = file.len();
    if before.len() != length {
        return Err(Changing);
    }
    let offset = match window {
        ReadWindow::Complete(limit) if length <= limit => 0,
        ReadWindow::Complete(_) => return Err(Refused),
        ReadWindow::Tail(limit) => length.saturating_sub(limit),
    };
    let mut bytes = Vec::new();
    home.read_range(&file, offset..length, &mut bytes)
        .map_err(|_| Refused)?;
    let after = home.open_read(&relative).map_err(|_| Refused)?;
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
