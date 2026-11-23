//! The guard's Unix opens, flock attempt, recovery scan and stale-temp sweep.

use std::fs::File;
use std::io;
use std::os::fd::BorrowedFd;

use super::MetadataRefusal;

/// Removes `.project.json.*.tmp` links to the open project.json `metadata` from the held
/// `.gobby` directory `dir`, after `sync_dir` makes the surviving entry durable, and succeeds
/// only if project.json is then singly linked.
pub(super) fn sweep(
    dir: BorrowedFd<'_>,
    metadata: &File,
    sync_dir: impl FnOnce() -> io::Result<()>,
) -> Result<(), MetadataRefusal> {
    let _ = (dir, metadata, sync_dir);
    unimplemented!("PROJ-1 red")
}
