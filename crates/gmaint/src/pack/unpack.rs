use std::{
    fs::File,
    io::{self, Read},
    os::unix::fs::{FileExt, PermissionsExt},
    path::{Path, PathBuf},
    time::Duration,
};

use flate2::read::MultiGzDecoder;
use gobby_core::{
    child::CancelSignal,
    files_home::{Cancel, FilesHome, FilesHomeError, Identity, RelPath},
};
use rustix::fs::{self, Mode, OFlags};

use crate::{
    files_archive::{
        HomeClaim, OperatorPath, check_pack_restore_root,
        restore::{Placed, refuse_link},
    },
    postgres_backup::{Database, PostgresBackup, RestoreOptions},
};

use super::{
    ArchiveError, Locations,
    members::{Area, Member, member_name, read_members},
    require_claim,
};

/// Validated member locations in a private, anonymous decoded copy of the input.
#[derive(Debug)]
pub struct UnpackPlan {
    archive: File,
    members: Vec<Member>,
    home: PathBuf,
    home_identity: Identity,
    files_home: PathBuf,
    files_identity: Option<Identity>,
    project_gobby: PathBuf,
    project_identity: Option<Identity>,
}

impl UnpackPlan {
    /// Reads and validates the archive without writing any destination.
    pub fn prepare(
        locations: &Locations<'_>,
        input: &Path,
        restore_identity: bool,
    ) -> Result<Self, ArchiveError> {
        let source = File::from(fs::open(
            input,
            OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )?);
        if !source.metadata()?.is_file() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
        }
        let mut archive = tempfile::tempfile()?;
        io::copy(&mut MultiGzDecoder::new(source), &mut archive)?;
        let members = read_members(&mut archive, restore_identity)?;
        let home = locations.home.canonicalize()?;
        let held_home = FilesHome::hold(&home)?;
        let mut plan = Self {
            archive,
            members,
            home,
            home_identity: held_home.root_identity(),
            files_home: std::path::absolute(locations.files_home)?,
            files_identity: None,
            project_gobby: std::path::absolute(locations.project_gobby)?,
            project_identity: None,
        };
        plan.verify_destinations(Area::Home, &plan.home, &held_home)?;
        if plan.has_area(Area::Files) {
            let files = FilesHome::hold(&plan.files_home)?;
            plan.verify_destinations(Area::Files, &plan.files_home, &files)?;
            plan.files_identity = Some(files.root_identity());
        }
        if plan.has_area(Area::Project) {
            match FilesHome::hold(&plan.project_gobby) {
                Ok(project) => {
                    plan.verify_destinations(Area::Project, &plan.project_gobby, &project)?;
                    plan.project_identity = Some(project.root_identity());
                }
                Err(FilesHomeError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(plan)
    }

    /// Restores the archive's PostgreSQL members using the caller's maintenance claim.
    pub async fn restore_postgres(
        &self,
        claim: &HomeClaim,
        postgres: &PostgresBackup,
        database: &impl Database,
        options: RestoreOptions,
        cancel: &CancelSignal,
    ) -> Result<bool, ArchiveError> {
        self.claimed_home(claim)?;
        if !self.has_area(Area::Postgres) {
            return Ok(false);
        }
        let stage = tempfile::Builder::new()
            .prefix("gobby-pack-postgres-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let files = FilesHome::hold(stage.path())?;
        self.write_area(Area::Postgres, &files)?;
        postgres
            .restore_with_claim(database, stage.path(), options, cancel, Some(claim))
            .await
            .map_err(ArchiveError::Postgres)?;
        Ok(true)
    }

    /// Publishes the archived bootstrap while the caller owns the maintenance claim.
    pub async fn restore_bootstrap(
        &self,
        _claim: &HomeClaim,
        _lock_timeout: Duration,
        _cancel: &CancelSignal,
    ) -> Result<bool, ArchiveError> {
        Err(ArchiveError::FailedStage)
    }

    /// Applies the validated local files while the caller still owns the claim.
    pub fn apply(self, claim: &HomeClaim) -> Result<(), ArchiveError> {
        let home = self.claimed_home(claim)?;
        let files = self
            .has_area(Area::Files)
            .then(|| FilesHome::hold(&self.files_home))
            .transpose()?;
        if let Some(files) = &files {
            if self.files_identity != Some(files.root_identity()) {
                return Err(FilesHomeError::IdentityChanged.into());
            }
            let needed = self
                .members
                .iter()
                .filter(|m| m.area == Area::Files)
                .map(|m| m.size)
                .sum();
            check_pack_restore_root(&self.files_home, claim, files, needed)?;
            self.verify_destinations(Area::Files, &self.files_home, files)?;
        }
        self.verify_destinations(Area::Home, &self.home, &home)?;
        let project = self
            .has_area(Area::Project)
            .then(|| self.open_project())
            .transpose()?;
        if let Some(project) = &project {
            self.verify_destinations(Area::Project, &self.project_gobby, project)?;
        }
        self.write_area(Area::Home, &home)?;
        if let Some(project) = project {
            self.write_area(Area::Project, &project)?;
        }
        if let Some(files) = files {
            self.write_area(Area::Files, &files)?;
        }
        Ok(())
    }

    fn has_area(&self, area: Area) -> bool {
        self.members.iter().any(|member| member.area == area)
    }

    fn claimed_home(&self, claim: &HomeClaim) -> Result<FilesHome, ArchiveError> {
        require_claim(&self.home, claim)?;
        let home = FilesHome::hold(claim.gobby_home())?;
        if !claim.holds_files(&home)? || home.root_identity() != self.home_identity {
            return Err(ArchiveError::Claim);
        }
        Ok(home)
    }

    fn open_project(&self) -> Result<FilesHome, ArchiveError> {
        let parent = self
            .project_gobby
            .parent()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let name = self
            .project_gobby
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let container = FilesHome::hold(parent)?;
        let name = RelPath::new(name)?;
        container.ensure_dir(&name)?;
        let project = FilesHome::hold(&self.project_gobby)?;
        let identity = project.root_identity();
        if container.dir_identity(&name)? != identity
            || self
                .project_identity
                .is_some_and(|expected| expected != identity)
        {
            return Err(FilesHomeError::IdentityChanged.into());
        }
        Ok(project)
    }

    fn verify_destinations(
        &self,
        area: Area,
        base: &Path,
        files: &FilesHome,
    ) -> Result<(), ArchiveError> {
        for member in self.members.iter().filter(|member| member.area == area) {
            if let Err(error) = refuse_link(files, &member.relative, member.directory) {
                let resolved_base = base.canonicalize()?;
                let target = base.join(member.relative.as_str());
                if target
                    .ancestors()
                    .find_map(|path| path.canonicalize().ok())
                    .is_some_and(|path| !path.starts_with(&resolved_base))
                {
                    return Err(ArchiveError::Escapes {
                        name: member_name(&member.name),
                        base: OperatorPath::new(resolved_base.to_string_lossy()),
                    });
                }
                return Err(error.into());
            }
        }
        Ok(())
    }

    fn write_area(&self, area: Area, files: &FilesHome) -> Result<(), ArchiveError> {
        let members = || self.members.iter().filter(|member| member.area == area);
        let mut placed = Placed::default();
        let mut directories = Vec::new();
        let mut directory_members: Vec<_> = members().filter(|member| member.directory).collect();
        directory_members.sort_by_key(|member| member.relative.as_str().len());
        let result = (|| {
            for member in directory_members {
                let relative = &member.relative;
                if area == Area::Files {
                    placed.directory(files, relative)?;
                    continue;
                }
                let mode = match files.archive_directory_mode(relative) {
                    Ok(mode) => mode,
                    Err(FilesHomeError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                        member.mode & 0o755
                    }
                    Err(error) => return Err(error.into()),
                };
                placed.directory(files, relative)?;
                directories.push((relative, mode));
                files.finish_archive_directory(relative, mode | 0o700)?;
            }
            self.write_files(area, files, &mut placed, members().filter(|m| !m.directory))
        })();
        // Children must remain reachable until their writes and chmods have completed.
        let mut finalized = Ok(());
        for (relative, mode) in directories.into_iter().rev() {
            finalized = finalized.and(files.finish_archive_directory(relative, mode));
        }
        result?;
        finalized?;
        Ok(())
    }

    fn write_files<'a>(
        &self,
        area: Area,
        files: &FilesHome,
        placed: &mut Placed,
        members: impl Iterator<Item = &'a Member>,
    ) -> Result<(), ArchiveError> {
        let cancel = Cancel::new();
        for member in members {
            let relative = &member.relative;
            if area == Area::Home && relative.as_str() == "bootstrap.yaml" {
                // Bootstraps are published separately under their credential lock.
                continue;
            }
            if let Some((parent, _)) = relative.as_str().rsplit_once('/') {
                placed.directory(files, &RelPath::new(parent)?)?;
            }
            placed.check_file(files, relative)?;
            let data = MemberReader {
                file: &self.archive,
                offset: member.offset,
                remaining: member.size,
            };
            let written = if area == Area::Files {
                files.write_stream(relative, data, member.size, &cancel)?
            } else {
                let mode = if area == Area::Postgres {
                    0o600
                } else {
                    member.mode
                };
                files.write_archive_stream(relative, data, member.size, &cancel, mode)?
            };
            placed.file(relative, written.identity);
        }
        Ok(())
    }
}

struct MemberReader<'a> {
    file: &'a File,
    offset: u64,
    remaining: u64,
}

impl Read for MemberReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let limit = buffer
            .len()
            .min(usize::try_from(self.remaining).unwrap_or(usize::MAX));
        if limit == 0 {
            return Ok(0);
        }
        let read = self.file.read_at(&mut buffer[..limit], self.offset)?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.offset += read as u64;
        self.remaining -= read as u64;
        Ok(read)
    }
}
