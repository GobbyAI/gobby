//! Writes the files home into a private archive.

use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
};

use gobby_core::child::CancelSignal;
use gobby_core::files_home::{FilesHome, FilesHomeError, RelPath};
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, Mode, OFlags, RenameFlags, Stat},
};
use sha2::{Digest, Sha256};
use tar::EntryType;
use tempfile::TempDir;

use super::{
    DIRECTORY, Exact, FilesArchiveError, HomeClaim, MemberGraph, OperatorPath, SpecialKind,
    identity, is_within, open_directory, open_root,
};
use crate::hub_backup::integrity::hex_digest;

/// What an archive holds, for the backup manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveSummary {
    pub members: usize,
    pub sha256: String,
    pub size_bytes: u64,
}

/// An archive that is still being written, in a private directory beside its final name.
/// Dropping it unpublished removes both.
#[derive(Debug)]
pub struct StagedArchive {
    file: File,
    staging: OwnedFd,
    parent: OwnedFd,
    name: OsString,
    _directory: TempDir,
}

/// The archive's name in its staging directory.
const STAGED: &str = "archive";

impl StagedArchive {
    /// Creates the staging directory 0700 and the archive in it 0600.
    pub fn create(output: &Path) -> Result<Self, FilesArchiveError> {
        Self::stage(output, None)
    }

    pub(crate) fn create_for_pack(
        output: &Path,
        claim: &HomeClaim,
        files_home: &Path,
        project: Option<&OwnedFd>,
    ) -> Result<Self, FilesArchiveError> {
        Self::stage(output, Some((claim, files_home, project)))
    }

    fn stage(
        output: &Path,
        pack: Option<(&HomeClaim, &Path, Option<&OwnedFd>)>,
    ) -> Result<Self, FilesArchiveError> {
        let output = std::path::absolute(output)?;
        let (Some(parent), Some(name)) = (output.parent(), output.file_name()) else {
            return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
        };
        let held_parent = open_directory(parent)?;
        if let Some((claim, files_home, project)) = pack {
            check_pack_parent(&held_parent, claim, files_home, project)?;
            check_pack_target(&held_parent, name)?;
        } else if output.symlink_metadata().is_ok() {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists).into());
        }
        let directory = tempfile::Builder::new()
            .prefix(".files-archive.")
            .suffix(".tmp")
            // Without this, the directory follows the umask.
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        let staging = open_root(directory.path())?;
        if identity(&open_directory(parent)?)? != identity(&held_parent)? {
            return Err(FilesArchiveError::Changed);
        }
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let file = fs::openat(&staging, STAGED, flags, Mode::RUSR | Mode::WUSR)
            .map_err(io::Error::from)?;
        Ok(Self {
            file: file.into(),
            staging,
            parent: held_parent,
            name: name.to_owned(),
            _directory: directory,
        })
    }

    pub fn file(&mut self) -> &mut File {
        &mut self.file
    }

    /// Syncs the archive and moves it to its final name. An existing file is not replaced.
    pub fn publish(self) -> Result<(), FilesArchiveError> {
        self.file.sync_all()?;
        fs::renameat_with(
            &self.staging,
            STAGED,
            &self.parent,
            &self.name,
            RenameFlags::NOREPLACE,
        )
        .map_err(io::Error::from)?;
        fs::fsync(&self.parent).map_err(io::Error::from)?;
        Ok(())
    }

    pub(crate) fn publish_replacing(
        self,
        claim: &HomeClaim,
        files_home: &Path,
        project: Option<&OwnedFd>,
        cancel: &CancelSignal,
    ) -> Result<(), FilesArchiveError> {
        self.file.sync_all()?;
        check_pack_parent(&self.parent, claim, files_home, project)?;
        check_pack_target(&self.parent, &self.name)?;
        if cancel.is_cancelled() {
            return Err(FilesArchiveError::Io(io::ErrorKind::Interrupted));
        }
        fs::renameat(&self.staging, STAGED, &self.parent, &self.name).map_err(io::Error::from)?;
        fs::fsync(&self.parent).map_err(io::Error::from)?;
        Ok(())
    }
}

fn check_pack_target(parent: &OwnedFd, name: &OsStr) -> Result<(), FilesArchiveError> {
    match fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile => Ok(()),
        Ok(_) => Err(FilesArchiveError::Io(io::ErrorKind::InvalidInput)),
        Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(error) => Err(io::Error::from(error).into()),
    }
}

fn check_pack_parent(
    parent: &OwnedFd,
    claim: &HomeClaim,
    files_home: &Path,
    project: Option<&OwnedFd>,
) -> Result<(), FilesArchiveError> {
    let home = identity(&claim.directory)?;
    let files = identity(&open_root(files_home)?)?;
    if is_within(claim.directory.try_clone()?, files)? {
        return Err(FilesArchiveError::GobbyHomeInside);
    }
    if is_within(parent.try_clone()?, home)? || is_within(parent.try_clone()?, files)? {
        return Err(FilesArchiveError::OutputInsideSource);
    }
    if let Some(project) = project
        && is_within(parent.try_clone()?, identity(project)?)?
    {
        return Err(FilesArchiveError::OutputInsideSource);
    }
    Ok(())
}

pub(crate) fn open_pack_project(path: &Path) -> Result<Option<OwnedFd>, FilesArchiveError> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let held = FilesHome::hold_archive_project(path)?;
    let project = open_directory(path)?;
    if identity(&project)? != held.root_identity() {
        return Err(FilesArchiveError::Changed);
    }
    Ok(Some(project))
}

/// Archives `files_home` into `output`. Every refusal comes before any file is opened.
pub fn archive_files_home(
    files_home: &Path,
    gobby_home: &Path,
    output: &Path,
) -> Result<ArchiveSummary, FilesArchiveError> {
    let root = open_root(files_home)?;
    let root_identity = identity(&root)?;
    if is_within(open_directory(gobby_home)?, root_identity)? {
        return Err(FilesArchiveError::GobbyHomeInside);
    }
    let output = std::path::absolute(output)?;
    let parent = output
        .parent()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    if is_within(open_directory(parent)?, root_identity)? {
        return Err(FilesArchiveError::OutputInsideSource);
    }
    let entries = walk(&root)?;

    let files = FilesHome::hold(files_home)?;
    // The walked directory must be the held one.
    if files.root_identity() != root_identity {
        return Err(FilesArchiveError::Changed);
    }
    let mut staged = StagedArchive::create(&output)?;
    let mut writer = tar::Builder::new(Hashing {
        file: staged.file(),
        digest: Sha256::new(),
        size: 0,
    });
    for entry in &entries {
        append(&mut writer, &files, entry, "")?;
    }
    let Hashing { digest, size, .. } = writer.into_inner()?;
    let summary = ArchiveSummary {
        members: entries.len(),
        sha256: hex_digest(&digest.finalize()),
        size_bytes: size,
    };
    staged.publish()?;
    Ok(summary)
}

pub(crate) fn append_pack_files(
    writer: &mut tar::Builder<impl Write>,
    files_home: &Path,
    claim: &HomeClaim,
) -> Result<(), FilesArchiveError> {
    let root = open_root(files_home)?;
    let root_identity = identity(&root)?;
    if is_within(claim.directory.try_clone()?, root_identity)? {
        return Err(FilesArchiveError::GobbyHomeInside);
    }
    let entries = walk(&root)?;
    let files = FilesHome::hold(files_home)?;
    if files.root_identity() != root_identity {
        return Err(FilesArchiveError::Changed);
    }
    for entry in &entries {
        append(writer, &files, entry, "gobby/files/")?;
    }
    Ok(())
}

/// Hashes and counts what goes into the archive.
struct Hashing<'a> {
    file: &'a mut File,
    digest: Sha256,
    size: u64,
}

impl Write for Hashing<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.file.write(bytes)?;
        self.digest.update(&bytes[..written]);
        self.size += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// One entry of the files home as the walk found it.
struct Entry {
    /// The path as it is on disk, where a backslash is an ordinary character.
    path: String,
    /// `None` for a directory.
    file: Option<Stat>,
}

/// Lists the whole tree through held directories, parents first, and opens no file.
fn walk(root: &OwnedFd) -> Result<Vec<Entry>, FilesArchiveError> {
    let mut graph = MemberGraph::default();
    let mut entries = Vec::new();
    walk_directory(root, "", &mut graph, &mut entries)?;
    graph.finish()?;
    Ok(entries)
}

fn walk_directory(
    directory: &OwnedFd,
    prefix: &str,
    graph: &mut MemberGraph,
    entries: &mut Vec<Entry>,
) -> Result<(), FilesArchiveError> {
    let mut names = Vec::new();
    for entry in fs::Dir::read_from(directory).map_err(io::Error::from)? {
        let name = entry.map_err(io::Error::from)?.file_name().to_owned();
        if !matches!(name.to_bytes(), b"." | b"..") {
            names.push(name);
        }
    }
    names.sort();
    for name in names {
        let special = |kind, name: &str| FilesArchiveError::Special {
            kind,
            path: OperatorPath::new(format!("{prefix}{name}")),
        };
        let Ok(text) = name.to_str() else {
            return Err(special(SpecialKind::Other, &name.to_string_lossy()));
        };
        let path = format!("{prefix}{text}");
        let found =
            fs::statat(directory, &name, AtFlags::SYMLINK_NOFOLLOW).map_err(io::Error::from)?;
        let kind = FileType::from_raw_mode(found.st_mode);
        let is_dir = kind == FileType::Directory;
        // The key names come first: they refuse whatever kind of entry carries them.
        graph.add(&path, is_dir, if is_dir { 0 } else { found.st_size as u64 })?;
        match kind {
            FileType::Directory => {
                let child = fs::openat(
                    directory,
                    &name,
                    DIRECTORY | OFlags::NOFOLLOW,
                    Mode::empty(),
                )
                .map_err(io::Error::from)?;
                let prefix = format!("{path}/");
                entries.push(Entry { path, file: None });
                walk_directory(&child, &prefix, graph, entries)?;
            }
            FileType::RegularFile if found.st_nlink == 1 => entries.push(Entry {
                path,
                file: Some(found),
            }),
            FileType::RegularFile => return Err(special(SpecialKind::HardLink, text)),
            FileType::Symlink => return Err(special(SpecialKind::Symlink, text)),
            FileType::Fifo => return Err(special(SpecialKind::Fifo, text)),
            FileType::Socket => return Err(special(SpecialKind::Socket, text)),
            FileType::CharacterDevice | FileType::BlockDevice => {
                return Err(special(SpecialKind::Device, text));
            }
            _ => return Err(special(SpecialKind::Other, text)),
        }
    }
    Ok(())
}

/// What must stay the same from the walk until the last byte is read.
pub(crate) fn state(stat: &Stat) -> impl PartialEq + use<> {
    (
        (stat.st_dev, stat.st_ino, stat.st_mode, stat.st_nlink),
        (stat.st_size, stat.st_mtime, stat.st_mtime_nsec),
        (stat.st_ctime, stat.st_ctime_nsec),
    )
}

fn append(
    writer: &mut tar::Builder<impl Write>,
    files: &FilesHome,
    entry: &Entry,
    prefix: &str,
) -> Result<(), FilesArchiveError> {
    // Python's members have no owner and no time, and these fixed modes.
    let mut header = tar::Header::new_gnu();
    header.set_uid(0);
    header.set_gid(0);
    let Some(found) = &entry.file else {
        header.set_entry_type(EntryType::Directory);
        header.set_mode(0o755);
        header.set_size(0);
        let name = format!("{prefix}{}/", entry.path);
        return Ok(writer.append_data(&mut header, name, io::empty())?);
    };
    let opened = files
        .open_read(&RelPath::new(&entry.path)?)
        .map_err(|error| match error {
            // The walk saw one plain file here.
            FilesHomeError::Symlink | FilesHomeError::NotRegular | FilesHomeError::HardLinked => {
                FilesArchiveError::Changed
            }
            error => error.into(),
        })?;
    let file = opened.get();
    let unchanged = || -> Result<(), FilesArchiveError> {
        let now = fs::fstat(file).map_err(io::Error::from)?;
        if state(&now) == state(found) {
            Ok(())
        } else {
            Err(FilesArchiveError::Changed)
        }
    };
    unchanged()?;
    let size = found.st_size as u64;
    header.set_entry_type(EntryType::Regular);
    header.set_mode(0o644);
    header.set_size(size);
    writer
        .append_data(
            &mut header,
            format!("{prefix}{}", entry.path),
            Exact::new(file, size),
        )
        .map_err(|error| match error.kind() {
            io::ErrorKind::UnexpectedEof => FilesArchiveError::Changed,
            _ => error.into(),
        })?;
    unchanged()
}
