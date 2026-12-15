//! Pool-free transcript restore: decompress a session's archive beside its destination and
//! publish it without replacing anything already there.
//!
//! The order is fixed: destination folder lookup and confinement, destination refusals,
//! archive lookup, missing parent directories, staging, publication. Owner and caller
//! authority are checked by the transport before this module touches a path. The
//! destination's folder is held before anything is written, and every write names an entry
//! in it. Publication renames the staged file to the destination, which fails when the
//! destination exists, and falls back to an exclusive copy only when the filesystem does not
//! support that rename.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};

use gobby_core::files_home::held_folder::HeldFolder;
use uuid::Uuid;

use crate::transcripts::archive::decompress_archive;
use crate::transcripts::gzip_seek::{DEFAULT_BLOCK_SIZE, StagedGzip, stage_blocked_gzip};
use crate::transcripts::raw_read::{
    ConfinedPrimary, TranscriptReferenceError, archive_file_name, held_error, open_regular_io,
    resolve_root,
};

/// The two filesystem calls publication makes, so a test can inject a filesystem without
/// a no-replace rename, a racing writer or a failing copy.
pub trait PublishOps {
    /// Rename `staged` to `destination` in `folder`; fails when `destination` exists.
    fn rename_new(
        &self,
        folder: &HeldFolder,
        staged: &OsStr,
        destination: &OsStr,
    ) -> io::Result<()>;
    /// Create `destination` in `folder` exclusively and copy `staged` into it, returning the
    /// bytes written. On an error after creation it removes the destination it created.
    fn copy_new(&self, folder: &HeldFolder, staged: &OsStr, destination: &OsStr)
    -> io::Result<u64>;
}

/// The publication used in production.
pub struct StdPublishOps;

impl PublishOps for StdPublishOps {
    fn rename_new(
        &self,
        folder: &HeldFolder,
        staged: &OsStr,
        destination: &OsStr,
    ) -> io::Result<()> {
        folder.rename_new(staged, destination).map_err(held_error)
    }

    fn copy_new(
        &self,
        folder: &HeldFolder,
        staged: &OsStr,
        destination: &OsStr,
    ) -> io::Result<u64> {
        let mut input = folder.open(staged).map_err(held_error)?;
        let mut output = folder.create(destination).map_err(held_error)?;
        let copied = io::copy(&mut input, &mut output).and_then(|bytes| {
            output.sync_all()?;
            Ok(bytes)
        });
        if copied.is_err() {
            drop(output);
            let _ = folder.remove(destination);
        }
        copied
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct RestoreOutcome {
    pub bytes: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    #[error("transcript archive not found")]
    ArchiveMissing,
    #[error("destination already exists")]
    DestinationExists,
    #[error("destination is a symbolic link or not a regular file")]
    UnsafeDestination,
    #[error("corrupt transcript archive")]
    CorruptArchive,
    #[error("transcript restore failed")]
    Io(#[source] io::Error),
}

/// Publish a blocked gzip archive and its seek index for a regular transcript.
/// Returns the archive path on success and `None` when the backup is skipped or fails.
pub fn backup_transcript(
    external_id: &str,
    transcript_path: &Path,
    archive_dir: &Path,
) -> Option<PathBuf> {
    stage_backup(external_id, transcript_path, archive_dir, || {
        open_regular_io(transcript_path)
    })?
    .publish()
}

/// As [`backup_transcript`], for a transcript that must lie inside `roots`: the source is
/// opened through its held folder, so no component of its path can be swapped for a link
/// between the check and the open. A transcript outside every root is not backed up.
pub fn backup_confined_transcript(
    external_id: &str,
    transcript_path: &Path,
    roots: &[PathBuf],
    archive_dir: &Path,
) -> Option<PathBuf> {
    stage_confined_backup(external_id, transcript_path, roots, archive_dir)?.publish()
}

/// A backup archive written to a hidden file in the archive folder and not yet published.
/// Dropped unpublished, as a cancelled caller drops it, it removes that file.
pub struct StagedBackup {
    archive: StagedGzip,
    destination: PathBuf,
}

impl StagedBackup {
    /// Renames the staged archive into place with its seek index and answers its path, or
    /// None when publication fails.
    pub fn publish(self) -> Option<PathBuf> {
        if let Err(error) = self.archive.publish() {
            tracing::warn!(%error, path = %self.destination.display(), "Could not publish transcript backup");
            return None;
        }
        tracing::debug!(path = %self.destination.display(), "Published transcript backup");
        Some(self.destination)
    }
}

/// As [`backup_confined_transcript`], up to the publication: the archive is written but only
/// [`StagedBackup::publish`] puts it in place.
pub fn stage_confined_backup(
    external_id: &str,
    transcript_path: &Path,
    roots: &[PathBuf],
    archive_dir: &Path,
) -> Option<StagedBackup> {
    stage_backup(external_id, transcript_path, archive_dir, || {
        ConfinedPrimary::new(transcript_path.to_path_buf(), roots)
            .and_then(|primary| primary.open())
            .map_err(|error| match error {
                TranscriptReferenceError::Unreadable(error) => error,
                TranscriptReferenceError::Missing | TranscriptReferenceError::NoTranscript => {
                    io::ErrorKind::NotFound.into()
                }
                TranscriptReferenceError::OutsideRoots
                | TranscriptReferenceError::ForeignMachine => io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "transcript is outside the transcript folders",
                ),
            })
    })
}

fn stage_backup(
    external_id: &str,
    transcript_path: &Path,
    archive_dir: &Path,
    open: impl FnOnce() -> io::Result<File>,
) -> Option<StagedBackup> {
    let Some(name) = archive_file_name(external_id) else {
        tracing::warn!("Transcript backup refused an invalid archive ID");
        return None;
    };
    let source = match open() {
        Ok(source) => source,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            tracing::debug!(path = %transcript_path.display(), "Transcript backup source is missing");
            return None;
        }
        Err(error) => {
            tracing::warn!(%error, path = %transcript_path.display(), "Could not open transcript backup source");
            return None;
        }
    };
    let destination = archive_dir.join(name);
    match stage_blocked_gzip(
        &mut BufReader::new(source),
        &destination,
        DEFAULT_BLOCK_SIZE,
    ) {
        Ok(archive) => Some(StagedBackup {
            archive,
            destination,
        }),
        Err(error) => {
            tracing::warn!(%error, path = %destination.display(), "Could not publish transcript backup");
            None
        }
    }
}

/// Restore `archive` to `destination`, leaving no partial or staged file on any failure.
pub fn restore_transcript(
    archive: &Path,
    destination: &Path,
    ops: &impl PublishOps,
) -> Result<RestoreOutcome, RestoreError> {
    Target::locate(destination, None)?.restore(archive, ops)
}

/// Where a restore writes: the deepest folder that exists, held, and what is missing below it.
pub(crate) struct Target {
    path: PathBuf,
    existing: HeldFolder,
    missing: Vec<OsString>,
    name: OsString,
}

impl Target {
    /// Finds `destination` without creating anything. With `roots`, one outside them all is
    /// refused.
    pub(crate) fn locate(
        destination: &Path,
        roots: Option<&[PathBuf]>,
    ) -> Result<Self, RestoreError> {
        let path = std::path::absolute(destination).map_err(RestoreError::Io)?;
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(RestoreError::Io(io::ErrorKind::InvalidInput.into()));
        };
        let (existing, missing) = resolve_existing(parent).map_err(RestoreError::Io)?;
        let resolved = existing.join(missing.iter().collect::<PathBuf>());
        if roots.is_some_and(|roots| !roots.iter().any(|root| is_inside(&resolved, root))) {
            return Err(RestoreError::UnsafeDestination);
        }
        let existing =
            HeldFolder::hold(&existing).map_err(|error| RestoreError::Io(held_error(error)))?;
        let name = name.to_os_string();
        Ok(Self {
            path,
            existing,
            missing,
            name,
        })
    }

    pub(crate) fn restore(
        self,
        archive: &Path,
        ops: &impl PublishOps,
    ) -> Result<RestoreOutcome, RestoreError> {
        refuse_destination(&self.path)?;
        let source = open_regular_io(archive).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::InvalidInput => RestoreError::ArchiveMissing,
            _ => RestoreError::Io(error),
        })?;
        let folder = self
            .missing
            .iter()
            .try_fold(self.existing, |folder, name| folder.create_folder(name))
            .map_err(|error| RestoreError::Io(held_error(error)))?;
        let staged = Staged::create(&folder, &self.name)?;
        let bytes = staged.fill(source)?;
        staged.publish(&self.name, ops)?;
        Ok(RestoreOutcome { bytes })
    }
}

/// The deepest folder of the absolute path `path` that exists, its links followed, and the
/// names missing below it. The names are created one by one, so a `..` there is refused.
fn resolve_existing(path: &Path) -> io::Result<(PathBuf, Vec<OsString>)> {
    let mut existing = path;
    let mut missing = Vec::new();
    let resolved = loop {
        match existing.canonicalize() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let (Some(above), Some(name)) = (existing.parent(), existing.file_name()) else {
                    return Err(io::ErrorKind::InvalidInput.into());
                };
                missing.push(name.to_os_string());
                existing = above;
            }
            resolved => break resolved?,
        }
    };
    missing.reverse();
    Ok((resolved, missing))
}

/// Whether `resolved` is inside the transcript folder `root`. A root that is a link holds
/// nothing, even when its target is missing. One that does not exist holds what a restore
/// would create in it.
fn is_inside(resolved: &Path, root: &Path) -> bool {
    // Rebuilt from its components, since a trailing separator makes the check follow a link.
    let linked = root.components().collect::<PathBuf>().is_symlink();
    let root = match resolve_root(root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound && !linked => {
            std::path::absolute(root)
                .and_then(|root| resolve_existing(&root))
                .map(|(existing, missing)| Some(existing.join(missing.iter().collect::<PathBuf>())))
        }
        root => root,
    };
    matches!(root, Ok(Some(root)) if resolved.starts_with(&root))
}

/// Refuse an existing, symbolic-link or non-regular destination. A dangling symbolic link
/// is refused too; following it would write outside the recorded path.
fn refuse_destination(destination: &Path) -> Result<(), RestoreError> {
    match fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            Err(RestoreError::UnsafeDestination)
        }
        Ok(_) => Err(RestoreError::DestinationExists),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(RestoreError::Io(error)),
    }
}

/// A private file in the destination's folder, removed when dropped.
struct Staged<'a> {
    folder: &'a HeldFolder,
    name: OsString,
    file: Option<File>,
}

impl<'a> Staged<'a> {
    fn create(folder: &'a HeldFolder, destination: &OsStr) -> Result<Self, RestoreError> {
        let stem = destination.to_string_lossy();
        let name = OsString::from(format!(".{stem}.restore-{}", Uuid::new_v4().simple()));
        let file = folder
            .create(&name)
            .map_err(|error| RestoreError::Io(held_error(error)))?;
        Ok(Self {
            folder,
            name,
            file: Some(file),
        })
    }

    /// Decompress the whole archive into the staged file before anything is published.
    fn fill(&self, mut source: File) -> Result<u64, RestoreError> {
        let Some(mut file) = self.file.as_ref() else {
            return Err(RestoreError::Io(io::Error::other("staged file closed")));
        };
        // flate2 reports a bad header as InvalidInput and a bad body or trailer as
        // InvalidData; a truncated stream ends in UnexpectedEof.
        let bytes =
            decompress_archive(&mut source, &mut file).map_err(|error| match error.kind() {
                io::ErrorKind::InvalidInput
                | io::ErrorKind::InvalidData
                | io::ErrorKind::UnexpectedEof => RestoreError::CorruptArchive,
                _ => RestoreError::Io(error),
            })?;
        file.sync_all().map_err(RestoreError::Io)?;
        Ok(bytes)
    }

    fn publish(mut self, destination: &OsStr, ops: &impl PublishOps) -> Result<(), RestoreError> {
        drop(self.file.take());
        match ops.rename_new(self.folder, &self.name, destination) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                Err(RestoreError::DestinationExists)
            }
            Err(error) if rename_unsupported(&error) => {
                match ops.copy_new(self.folder, &self.name, destination) {
                    Ok(_) => Ok(()),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        Err(RestoreError::DestinationExists)
                    }
                    Err(error) => Err(RestoreError::Io(error)),
                }
            }
            Err(error) => Err(RestoreError::Io(error)),
        }
    }
}

impl Drop for Staged<'_> {
    fn drop(&mut self) {
        drop(self.file.take());
        let _ = self.folder.remove(&self.name);
    }
}

/// Whether a rename failure means the filesystem has no no-replace rename, the one case that
/// takes the copy fallback. Every other rename error fails the restore.
fn rename_unsupported(error: &io::Error) -> bool {
    match error.raw_os_error() {
        #[cfg(target_os = "macos")]
        Some(code) => code == libc::ENOTSUP || code == libc::EOPNOTSUPP,
        #[cfg(target_os = "linux")]
        Some(code) => code == libc::EINVAL || code == libc::EOPNOTSUPP || code == libc::ENOSYS,
        // ERROR_INVALID_FUNCTION and ERROR_NOT_SUPPORTED.
        #[cfg(windows)]
        Some(code) => code == 1 || code == 50,
        #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
        Some(_) => false,
        None => error.kind() == io::ErrorKind::Unsupported,
    }
}

#[cfg(test)]
#[path = "transcript_restore/tests.rs"]
mod tests;
