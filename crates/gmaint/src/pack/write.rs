use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Write},
    os::unix::ffi::OsStringExt,
    path::{Component, Path, PathBuf},
};

use flate2::{Compression, write::GzEncoder};
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, Mode, OFlags},
};
use tar::{Builder, EntryType, Header};

use crate::files_archive::{
    FilesArchiveError, HomeClaim, OperatorPath, SpecialKind,
    write::{StagedArchive, append_pack_files, state},
};

use super::{ArchiveError, Locations, require_claim};

type Writer = Builder<GzEncoder<File>>;

/// A private archive staged beside the output. Publishing consumes the writer.
pub struct PackArchive<'a> {
    writer: Option<Writer>,
    staged: StagedArchive,
    claim: &'a HomeClaim,
    files_home: PathBuf,
}

impl<'a> PackArchive<'a> {
    pub fn create(
        locations: &Locations<'_>,
        output: &Path,
        claim: &'a HomeClaim,
    ) -> Result<Self, ArchiveError> {
        require_claim(locations.home, claim)?;
        let mut staged = StagedArchive::create_for_pack(output, claim, locations.files_home)?;
        let gzip = GzEncoder::new(staged.file().try_clone()?, Compression::default());
        let mut writer = Builder::new(gzip);
        writer.sparse(false);
        Ok(Self {
            writer: Some(writer),
            staged,
            claim,
            files_home: locations.files_home.to_owned(),
        })
    }

    pub fn append_home(&mut self, path: &Path) -> Result<(), ArchiveError> {
        let writer = self.writer.as_mut().ok_or(ArchiveError::FailedStage)?;
        let result = require_claim(self.claim.gobby_home(), self.claim)
            .and_then(|()| append_home_path(writer, self.claim.directory(), path));
        if result.is_err() {
            self.writer = None;
        }
        result
    }

    pub fn append_files_home(&mut self) -> Result<(), ArchiveError> {
        let writer = self.writer.as_mut().ok_or(ArchiveError::FailedStage)?;
        let result = require_claim(self.claim.gobby_home(), self.claim).and_then(|()| {
            append_pack_files(writer, &self.files_home, self.claim).map_err(|error| match error {
                FilesArchiveError::Special { kind, path } => {
                    ArchiveError::UnsafeSource { kind, path }
                }
                error => error.into(),
            })
        });
        if result.is_err() {
            self.writer = None;
        }
        result
    }

    pub fn publish(self) -> Result<(), ArchiveError> {
        require_claim(self.claim.gobby_home(), self.claim)?;
        self.writer
            .ok_or(ArchiveError::FailedStage)?
            .into_inner()?
            .finish()?;
        self.staged
            .publish_replacing(self.claim, &self.files_home)?;
        Ok(())
    }
}

fn append_home_path(writer: &mut Writer, root: &OwnedFd, path: &Path) -> Result<(), ArchiveError> {
    let mut components = path.components();
    let leaf = match components.next_back() {
        Some(Component::Normal(leaf)) => leaf,
        _ => return Err(io::Error::from(io::ErrorKind::InvalidInput).into()),
    };
    let mut directory = root.try_clone()?;
    let mut relative = PathBuf::from("gobby");
    for component in components {
        let Component::Normal(name) = component else {
            return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
        };
        relative.push(name);
        directory = open_directory(&directory, name).map_err(|error| {
            if fs::statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW)
                .is_ok_and(|status| FileType::from_raw_mode(status.st_mode) == FileType::Symlink)
            {
                special_source(SpecialKind::Symlink, &relative)
            } else {
                error
            }
        })?;
    }
    append_source(writer, &directory, leaf, &Path::new("gobby").join(path))
}

fn open_directory(directory: &OwnedFd, name: &OsStr) -> Result<OwnedFd, ArchiveError> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::DIRECTORY;
    Ok(fs::openat(directory, name, flags, Mode::empty())?)
}

fn append_source(
    writer: &mut Builder<impl Write>,
    directory: &OwnedFd,
    name: &OsStr,
    archive_name: &Path,
) -> Result<(), ArchiveError> {
    let status = fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW)?;
    let mut header = Header::new_gnu();
    header.set_mode((status.st_mode as u64 & 0o777) as u32);
    match FileType::from_raw_mode(status.st_mode) {
        FileType::Directory => {
            let child = open_directory(directory, name)?;
            if state(&fs::fstat(&child)?) != state(&status) {
                return Err(FilesArchiveError::Changed.into());
            }
            header.set_entry_type(EntryType::Directory);
            header.set_size(0);
            writer.append_data(&mut header, archive_name, io::empty())?;
            let names = directory_names(&child)?;
            for name in names {
                append_source(writer, &child, &name, &archive_name.join(&name))?;
            }
            if state(&fs::fstat(&child)?) != state(&status) {
                return Err(FilesArchiveError::Changed.into());
            }
        }
        FileType::RegularFile => {
            let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
            let fd = fs::openat(directory, name, flags, Mode::empty())?;
            let opened = fs::fstat(&fd)?;
            if FileType::from_raw_mode(opened.st_mode) != FileType::RegularFile
                || state(&opened) != state(&status)
            {
                return Err(FilesArchiveError::Changed.into());
            }
            // Each name gets regular file data even when two source names share an inode.
            let mut file = File::from(fd);
            writer.append_file(archive_name, &mut file)?;
            if state(&fs::fstat(&file)?) != state(&status) {
                return Err(FilesArchiveError::Changed.into());
            }
        }
        kind => {
            let kind = match kind {
                FileType::Symlink => SpecialKind::Symlink,
                FileType::Fifo => SpecialKind::Fifo,
                FileType::Socket => SpecialKind::Socket,
                FileType::CharacterDevice | FileType::BlockDevice => SpecialKind::Device,
                _ => SpecialKind::Other,
            };
            return Err(special_source(kind, archive_name));
        }
    }
    Ok(())
}

fn special_source(kind: SpecialKind, name: &Path) -> ArchiveError {
    ArchiveError::UnsafeSource {
        kind,
        path: OperatorPath::new(name.to_string_lossy()),
    }
}

fn directory_names(directory: &OwnedFd) -> Result<Vec<OsString>, ArchiveError> {
    let mut names = Vec::new();
    for entry in fs::Dir::read_from(directory)? {
        let name = entry?.file_name().to_owned();
        if !matches!(name.to_bytes(), b"." | b"..") {
            names.push(OsString::from_vec(name.into_bytes()));
        }
    }
    names.sort();
    Ok(names)
}
