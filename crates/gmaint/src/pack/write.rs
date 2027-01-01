use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io::{self, Read, Write},
    os::unix::{ffi::OsStringExt, fs::PermissionsExt},
    path::{Component, Path, PathBuf},
};

use flate2::{Compression, write::GzEncoder};
use gobby_core::bootstrap::{
    bootstrap_path_in, parse_files_home_view, parse_hub_database_bootstrap,
    postgres_database_url_from_bootstrap,
};
use gobby_core::child::CancelSignal;
use rustix::{
    fd::OwnedFd,
    fs::{self, AtFlags, FileType, Mode, OFlags, Stat},
};
use tar::{Builder, EntryType, Header};

use crate::files_archive::{
    FilesArchiveError, HomeClaim, OperatorPath, SpecialKind,
    write::{StagedArchive, append_pack_files, open_pack_project, state},
};
use crate::hub_backup::integrity::open_regular_binary;
use crate::postgres_backup::{DUMP_NAME, Database, METADATA_NAME, PostgresBackup, SUMS_NAME};

use super::{ArchiveError, Locations, VolumeRole, require_claim};

type Writer = Builder<GzEncoder<File>>;

/// The file contents used for both the dump destination and the packaged bootstrap.
pub struct PackBootstrap {
    contents: Option<String>,
    files_home: Option<PathBuf>,
    database_url: Option<String>,
}

impl PackBootstrap {
    pub fn capture(home: &Path, selected: Option<&Path>) -> Result<Self, ArchiveError> {
        let default;
        let path = if let Some(path) = selected {
            path
        } else {
            default = bootstrap_path_in(home);
            &default
        };
        let contents = match read_bootstrap(path) {
            Ok((contents, bad_mode)) => {
                if let Some(mode) = bad_mode {
                    // Python checks for dump configuration before loading its credentials.
                    // An insecure file contributes neither a files root nor archive data.
                    if database_url(&contents)?.is_some() {
                        return Err(io::Error::new(io::ErrorKind::PermissionDenied,
                            format!("bootstrap.yaml permissions must be 0600 (owner read/write only): file has {mode:#04o}")).into());
                    }
                    return Ok(Self {
                        contents: None,
                        files_home: None,
                        database_url: None,
                    });
                }
                Some(contents)
            }
            Err(ArchiveError::Io(error))
                if selected.is_none() && error.kind() == io::ErrorKind::NotFound =>
            {
                None
            }
            Err(error) => return Err(error),
        };
        let (files_home, database_url) = match &contents {
            Some(contents) => {
                let files = parse_files_home_view(contents).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid bootstrap files configuration",
                    )
                })?;
                (files.files_home, database_url(contents)?)
            }
            None => (None, None),
        };
        Ok(Self {
            contents,
            files_home: Some(files_home.unwrap_or_else(|| home.join("files"))),
            database_url,
        })
    }

    pub fn files_home(&self) -> Option<&Path> {
        self.files_home.as_deref()
    }

    pub fn database_url(&self) -> Option<&str> {
        self.database_url.as_deref()
    }

    pub fn archived_size(&self) -> Option<u64> {
        self.contents.as_ref().map(|contents| contents.len() as u64)
    }
}

fn database_url(contents: &str) -> io::Result<Option<String>> {
    let bootstrap = parse_hub_database_bootstrap(contents).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid bootstrap database configuration",
        )
    })?;
    Ok(bootstrap
        .as_ref()
        .and_then(postgres_database_url_from_bootstrap))
}

fn read_bootstrap(path: &Path) -> Result<(String, Option<u32>), ArchiveError> {
    let (parent, name) = path
        .parent()
        .zip(path.file_name())
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let directory: OwnedFd = gobby_core::held_directory::open(parent)?.into();
    let status =
        fs::statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW).map_err(io::Error::from)?;
    if FileType::from_raw_mode(status.st_mode) != FileType::RegularFile {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "bootstrap must be a regular file",
        )
        .into());
    }
    let file = open_unchanged(&directory, name, &status)?;
    let mode = file.metadata()?.permissions().mode() & 0o777;
    let bad_mode = (name == OsStr::new("bootstrap.yaml") && mode != 0o600).then_some(mode);
    let mut contents = String::new();
    (&file)
        .take((status.st_size as u64).saturating_add(1))
        .read_to_string(&mut contents)?;
    if state(&fs::fstat(&file)?) != state(&status) || contents.len() as u64 != status.st_size as u64
    {
        return Err(FilesArchiveError::Changed.into());
    }
    Ok((contents, bad_mode))
}

/// A private archive staged beside the output. Publishing consumes the writer.
pub struct PackArchive<'a> {
    writer: Option<Writer>,
    staged: StagedArchive,
    claim: &'a HomeClaim,
    files_home: PathBuf,
    project: Option<OwnedFd>,
}

impl<'a> PackArchive<'a> {
    pub fn create(
        locations: &Locations<'_>,
        output: &Path,
        claim: &'a HomeClaim,
    ) -> Result<Self, ArchiveError> {
        require_claim(locations.home, claim)?;
        let project = open_pack_project(locations.project_gobby)?;
        let mut staged =
            StagedArchive::create_for_pack(output, claim, locations.files_home, project.as_ref())?;
        let gzip = GzEncoder::new(staged.file().try_clone()?, Compression::default());
        let mut writer = Builder::new(gzip);
        writer.sparse(false);
        Ok(Self {
            writer: Some(writer),
            staged,
            claim,
            files_home: locations.files_home.to_owned(),
            project,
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

    /// Archive the selected runtime file under the portable bootstrap entry.
    pub fn append_bootstrap(&mut self, bootstrap: &PackBootstrap) -> Result<bool, ArchiveError> {
        require_claim(self.claim.gobby_home(), self.claim)?;
        let Some(contents) = &bootstrap.contents else {
            return Ok(false);
        };
        let mut writer = self.writer.take().ok_or(ArchiveError::FailedStage)?;
        append_private(
            &mut writer,
            Path::new("gobby/bootstrap.yaml"),
            contents.len() as u64,
            contents.as_bytes(),
        )?;
        self.writer = Some(writer);
        Ok(true)
    }

    /// Add the held project state, if present when the pack was staged.
    pub fn append_project(&mut self) -> Result<bool, ArchiveError> {
        require_claim(self.claim.gobby_home(), self.claim)?;
        let Some(project) = &self.project else {
            return Ok(false);
        };
        let mut writer = self.writer.take().ok_or(ArchiveError::FailedStage)?;
        let status = fs::fstat(project)?;
        append_directory(&mut writer, project, Path::new("project-gobby"), &status)?;
        self.writer = Some(writer);
        Ok(true)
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

    /// Takes and stores a logical database backup while this archive's home claim is held.
    pub async fn append_postgres(
        &mut self,
        postgres: &PostgresBackup,
        bootstrap: &PackBootstrap,
        database: &impl Database,
        cancel: &CancelSignal,
    ) -> Result<(), ArchiveError> {
        require_claim(self.claim.gobby_home(), self.claim)?;
        let database_url = bootstrap.database_url().ok_or_else(|| {
            ArchiveError::Postgres("PostgreSQL bootstrap DSN is not configured".into())
        })?;
        let mut writer = self.writer.take().ok_or(ArchiveError::FailedStage)?;
        let stage = tempfile::Builder::new()
            .prefix("gobby-pack-backup-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let backup = postgres
            .backup_with_claim(
                database,
                Some(&stage.path().join("postgres")),
                cancel,
                Some(self.claim),
                Some(database_url),
            )
            .await
            .map_err(ArchiveError::Postgres)?;
        for name in [DUMP_NAME, METADATA_NAME, SUMS_NAME] {
            let file = File::from(fs::open(
                backup.directory.join(name),
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )?);
            let metadata = file.metadata()?;
            if !metadata.is_file() {
                return Err(io::Error::from(io::ErrorKind::InvalidData).into());
            }
            append_private(
                &mut writer,
                &Path::new("gobby/postgres").join(name),
                metadata.len(),
                file,
            )?;
        }
        self.writer = Some(writer);
        Ok(())
    }

    /// Stores the exported archive of one Docker volume.
    pub fn append_docker_volume(
        &mut self,
        role: VolumeRole,
        exported: &Path,
    ) -> Result<(), ArchiveError> {
        require_claim(self.claim.gobby_home(), self.claim)?;
        let mut writer = self.writer.take().ok_or(ArchiveError::FailedStage)?;
        let file = open_regular_binary(exported)?;
        let size = file.metadata()?.len();
        append_private(&mut writer, Path::new(&role.member()), size, file)?;
        self.writer = Some(writer);
        Ok(())
    }

    pub fn append_manifest(&mut self, bytes: &[u8]) -> Result<(), ArchiveError> {
        require_claim(self.claim.gobby_home(), self.claim)?;
        let mut writer = self.writer.take().ok_or(ArchiveError::FailedStage)?;
        append_private(
            &mut writer,
            Path::new("gobby/manifest.json"),
            bytes.len() as u64,
            bytes,
        )?;
        self.writer = Some(writer);
        Ok(())
    }

    pub fn publish(self) -> Result<(), ArchiveError> {
        self.publish_with_cancel(&CancelSignal::new())
    }

    /// Finish the archive and replace the destination unless cancellation was requested.
    pub fn publish_with_cancel(self, cancel: &CancelSignal) -> Result<(), ArchiveError> {
        require_claim(self.claim.gobby_home(), self.claim)?;
        self.writer
            .ok_or(ArchiveError::FailedStage)?
            .into_inner()?
            .finish()?;
        self.staged.publish_replacing(
            self.claim,
            &self.files_home,
            self.project.as_ref(),
            cancel,
        )?;
        Ok(())
    }
}

fn append_private(
    writer: &mut Writer,
    path: &Path,
    size: u64,
    contents: impl io::Read,
) -> io::Result<()> {
    let mut header = Header::new_gnu();
    header.set_entry_type(EntryType::Regular);
    header.set_mode(0o600);
    header.set_size(size);
    writer.append_data(&mut header, path, contents)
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
    match FileType::from_raw_mode(status.st_mode) {
        FileType::Directory => {
            let child = open_directory(directory, name)?;
            if state(&fs::fstat(&child)?) != state(&status) {
                return Err(FilesArchiveError::Changed.into());
            }
            append_directory(writer, &child, archive_name, &status)?;
        }
        FileType::RegularFile => append_regular(writer, directory, name, archive_name, &status)?,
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

fn append_regular(
    writer: &mut Builder<impl Write>,
    directory: &OwnedFd,
    name: &OsStr,
    archive_name: &Path,
    status: &Stat,
) -> Result<(), ArchiveError> {
    // Each name gets regular file data even when two source names share an inode.
    let mut file = open_unchanged(directory, name, status)?;
    writer.append_file(archive_name, &mut file)?;
    if state(&fs::fstat(&file)?) != state(status) {
        return Err(FilesArchiveError::Changed.into());
    }
    Ok(())
}

fn open_unchanged(directory: &OwnedFd, name: &OsStr, status: &Stat) -> Result<File, ArchiveError> {
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK;
    let fd = fs::openat(directory, name, flags, Mode::empty())?;
    let opened = fs::fstat(&fd)?;
    if FileType::from_raw_mode(opened.st_mode) != FileType::RegularFile
        || state(&opened) != state(status)
    {
        return Err(FilesArchiveError::Changed.into());
    }
    Ok(File::from(fd))
}

fn append_directory(
    writer: &mut Builder<impl Write>,
    directory: &OwnedFd,
    archive_name: &Path,
    status: &Stat,
) -> Result<(), ArchiveError> {
    let mut header = Header::new_gnu();
    header.set_mode((status.st_mode as u64 & 0o777) as u32);
    header.set_entry_type(EntryType::Directory);
    header.set_size(0);
    writer.append_data(&mut header, archive_name, io::empty())?;
    for name in directory_names(directory)? {
        append_source(writer, directory, &name, &archive_name.join(&name))?;
    }
    if state(&fs::fstat(directory)?) != state(status) {
        return Err(FilesArchiveError::Changed.into());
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
