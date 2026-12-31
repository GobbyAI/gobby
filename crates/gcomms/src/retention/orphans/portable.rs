//! `AttachmentManager.cleanup_old` (`src/gobby/communications/attachments.py`) for hosts
//! without the Unix descriptor calls: the storage directory alone, its files judged through
//! links, and any failed removal ending the pass. Named differences: a file that a row still
//! names is kept, as on Unix, and a missing directory is not created.

use std::io;
use std::path::Path;
use std::time::SystemTime;

use chrono::{DateTime, Utc};

use super::References;

/// Sweep against a fresh snapshot from [`crate::retention::referenced_attachment_paths`].
pub fn sweep_orphan_files(
    storage: &Path,
    cutoff: DateTime<Utc>,
    limit: usize,
    paths: Vec<String>,
) -> io::Result<usize> {
    let canonical_root = match std::fs::canonicalize(storage) {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let references = References::collect(paths, storage, &canonical_root);
    let cutoff = SystemTime::from(cutoff);
    let mut files = 0;
    for entry in std::fs::read_dir(&canonical_root)? {
        if files >= limit {
            break;
        }
        let path = entry?.path();
        // `Path.is_file` is false for an entry that cannot be read.
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if metadata.is_file() && metadata.modified()? < cutoff && !references.contains(&path) {
            std::fs::remove_file(&path)?;
            files += 1;
        }
    }
    Ok(files)
}
