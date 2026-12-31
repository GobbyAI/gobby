//! `AttachmentManager.cleanup_old` (`src/gobby/communications/attachments.py`) for hosts
//! without the Unix descriptor calls: the storage directory alone, and a failed removal ends
//! the pass. The directory is held open and refused when it is a link, and files are listed,
//! judged and removed through it. Windows refuses to remove a read-only file this way, as it
//! refuses `Path.unlink`.
//!
//! The oracle is Python 3.14: Gobby requires 3.13 or later and runs 3.14.3 in its main
//! checkout. `Path.is_file` is false there for an entry that cannot be read, so the pass skips
//! it; 3.13 can raise and end the pass.
//!
//! Named differences: a file that a row still names is kept, a missing or linked directory
//! is neither created nor swept, and linked entries stay, as on Unix. A file with more than
//! one hard link stays too, and so does one that cannot be opened for reading, by its access
//! rights or because another process holds it.

use std::io;
use std::path::Path;
use std::time::SystemTime;

use chrono::{DateTime, Utc};
use gobby_core::files_home::FilesHomeError;
use gobby_core::files_home::held_folder::HeldFolder;

use super::References;

/// Sweep against a fresh snapshot from [`crate::retention::referenced_attachment_paths`].
/// A row that arrives after the snapshot names a file written just before it, which is
/// younger than the cutoff.
pub fn sweep_orphan_files(
    storage: &Path,
    cutoff: DateTime<Utc>,
    limit: usize,
    paths: Vec<String>,
) -> io::Result<usize> {
    let (Some(home), Some(name)) = (storage.parent(), storage.file_name()) else {
        return Ok(0);
    };
    let root = match std::fs::canonicalize(home) {
        Ok(home) => home.join(name),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let folder = match HeldFolder::hold(&root) {
        Ok(folder) => folder,
        Err(FilesHomeError::Symlink) => return Ok(0),
        Err(FilesHomeError::Io(error))
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(0);
        }
        Err(error) => return Err(into_io(error)),
    };
    let canonical_root = std::fs::canonicalize(&root)?;
    let references = References::collect(paths, storage, &canonical_root);
    let cutoff = SystemTime::from(cutoff);
    let mut files = 0;
    for name in folder.names().map_err(into_io)? {
        if files >= limit {
            break;
        }
        if references.contains(&canonical_root.join(&name)) {
            continue;
        }
        // A link, a directory, a file with several hard links or an unreadable entry stays.
        let Ok(file) = folder.open(&name) else {
            continue;
        };
        let modified = file.metadata()?.modified()?;
        drop(file);
        if modified < cutoff {
            folder.remove(&name).map_err(into_io)?;
            files += 1;
        }
    }
    Ok(files)
}

fn into_io(error: FilesHomeError) -> io::Error {
    match error {
        FilesHomeError::Io(error) => error,
        other => io::Error::other(other),
    }
}
