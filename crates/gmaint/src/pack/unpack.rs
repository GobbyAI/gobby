use std::{
    fs::File,
    io::{self, Read},
    os::unix::fs::{FileExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

use flate2::read::MultiGzDecoder;
use gobby_core::{
    child::CancelSignal,
    files_home::{Cancel, FilesHome, FilesHomeError, Identity, RelPath},
    local_api_key::{
        AdoptionError, read_regular_bootstrap, update_bootstrap_locked, validate_bootstrap_update,
    },
};
use rustix::fs::{self, Mode, OFlags};
use serde_yaml::Mapping;

use crate::{
    bootstrap_file,
    files_archive::{
        HomeClaim, OperatorPath,
        bootstrap::{archived_bootstrap, require_archived_machine_id},
        check_pack_restore_root,
        restore::{Placed, refuse_link},
    },
    hub_backup::{
        integrity::open_exclusive_binary,
        inventory::check_volume_archive,
        volumes::{BYTES_LIMIT, restore::RECOVERY},
    },
    postgres_backup::{Database, PostgresBackup, RestoreOptions},
};

use super::{
    ArchiveError, Locations, VolumeRole,
    members::{
        Area, CONTROL_NAMES, Member, control_name, member_name, read_members, unsafe_member,
    },
    require_claim,
};

/// The most that is read into memory of a configuration file, archived or installed.
pub(super) const METADATA_LIMIT: u64 = 1024 * 1024;

/// Validated member locations in a private, anonymous decoded copy of the input.
#[derive(Debug)]
pub struct UnpackPlan {
    archive: File,
    members: Vec<Member>,
    restore_identity: bool,
    home: PathBuf,
    home_identity: Identity,
    files_home: PathBuf,
    files_identity: Option<Identity>,
    project_gobby: PathBuf,
    project_identity: Option<Identity>,
    applied_under: Mutex<Option<uuid::Uuid>>,
}

impl UnpackPlan {
    /// Lists the members in archive order from the same checked bytes used for restoration.
    pub fn summary(&self) -> Result<super::ArchiveSummary, ArchiveError> {
        let mut archive = tar::Archive::new(MemberReader {
            file: &self.archive,
            offset: 0,
            remaining: self.archive.metadata()?.len(),
        });
        let mut summary = super::ArchiveSummary::default();
        for entry in archive.entries()? {
            let mut entry = entry?;
            let name = entry.path()?.to_string_lossy().into_owned();
            let size = entry.size();
            if name == "gobby/manifest.json" && entry.header().entry_type().is_file() {
                let mut contents = Vec::new();
                (&mut entry).take(65_537).read_to_end(&mut contents)?;
                if contents.len() > 65_536 || summary.manifest.is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid archive manifest",
                    )
                    .into());
                }
                summary.manifest = Some(serde_json::from_slice(&contents).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "invalid archive manifest")
                })?);
            }
            summary.members.push((
                name,
                (!entry.header().entry_type().is_dir()).then_some(size),
            ));
        }
        Ok(summary)
    }

    pub fn has_docker_volumes(&self) -> bool {
        self.has_area(Area::Docker)
    }

    /// Reads every Docker volume of the archive to its end. Refuses a volume that Gobby does not
    /// have and content that a restore must not extract.
    pub fn check_docker_volumes(&self) -> Result<Vec<VolumeRole>, ArchiveError> {
        let mut roles = Vec::new();
        for member in self.docker_volumes() {
            let role = VolumeRole::ALL
                .into_iter()
                .find(|role| !member.directory && member.relative.as_str() == role.file_name())
                .ok_or_else(|| unsafe_member(&member.name, "it is not a Docker volume of Gobby"))?;
            let label = format!("Docker volume member {}", member_name(&member.name));
            check_volume_archive(self.reader(member), &label, RECOVERY, BYTES_LIMIT)?;
            roles.push(role);
        }
        Ok(roles)
    }

    /// Writes the checked archive of one volume to a new private file.
    pub(super) fn stage_docker_volume(&self, role: VolumeRole, path: &Path) -> io::Result<()> {
        let member = self
            .docker_volumes()
            .find(|member| member.relative.as_str() == role.file_name())
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let mut file = open_exclusive_binary(path)?;
        io::copy(&mut self.reader(member), &mut file)?;
        file.sync_all()
    }

    fn docker_volumes(&self) -> impl Iterator<Item = &Member> {
        self.members
            .iter()
            .filter(|member| member.area == Area::Docker)
    }

    fn reader(&self, member: &Member) -> MemberReader<'_> {
        MemberReader {
            file: &self.archive,
            offset: member.offset,
            remaining: member.size,
        }
    }

    /// A full dry preflight of destinations already validated by the archive plan.
    pub fn would_overwrite(&self) -> Result<bool, ArchiveError> {
        for member in &self.members {
            if member.directory {
                continue;
            }
            let base = match member.area {
                Area::Home => &self.home,
                Area::Files => &self.files_home,
                Area::Project => &self.project_gobby,
                Area::Docker | Area::Postgres => continue,
            };
            match std::fs::symlink_metadata(base.join(member.relative.as_str())) {
                Ok(_) => return Ok(true),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(false)
    }

    pub fn restored_home_files(&self) -> impl Iterator<Item = &str> {
        self.members.iter().filter_map(|member| {
            (member.area == Area::Home
                && !member.directory
                && member.relative.as_str() != "bootstrap.yaml")
                .then_some(member.relative.as_str())
        })
    }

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
            restore_identity,
            home,
            home_identity: held_home.root_identity(),
            files_home: std::path::absolute(locations.files_home)?,
            files_identity: None,
            project_gobby: std::path::absolute(locations.project_gobby)?,
            project_identity: None,
            applied_under: Mutex::new(None),
        };
        plan.verify_destinations(Area::Home, &plan.home, &held_home, &held_home)?;
        if plan.has_area(Area::Files) {
            let files = FilesHome::hold(&plan.files_home)?;
            plan.verify_destinations(Area::Files, &plan.files_home, &files, &held_home)?;
            plan.files_identity = Some(files.root_identity());
        }
        if plan.has_area(Area::Project) {
            match FilesHome::hold_archive_project(&plan.project_gobby) {
                Ok(project) => {
                    plan.verify_destinations(
                        Area::Project,
                        &plan.project_gobby,
                        &project,
                        &held_home,
                    )?;
                    plan.project_identity = Some(project.root_identity());
                }
                Err(FilesHomeError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        plan.preview_bootstrap()?;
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
        claim: &HomeClaim,
        lock_timeout: Duration,
        cancel: &CancelSignal,
    ) -> Result<bool, ArchiveError> {
        let _home = self.claimed_home(claim)?;
        // Use the same checked member range in the private decoded archive as the preview.
        let Some(archived) = self.metadata_bytes("bootstrap.yaml")? else {
            return Ok(false);
        };
        check_bootstrap_cancel(cancel)?;
        let path = self.home.join("bootstrap.yaml");
        let lock = bootstrap_file::lock(&path, lock_timeout, cancel)
            .await
            .map_err(ArchiveError::BootstrapLock)?;
        self.check_bootstrap_home(claim)?;
        let applied_under = self
            .applied_under
            .lock()
            .map_err(|_| io::Error::other("archive restore state is unavailable"))?;
        let merged = update_bootstrap_locked(
            &lock,
            &path,
            |existing| {
                let merged = self.merge_bootstrap(existing, &archived)?;
                if has_api_key(&merged) {
                    if *applied_under != Some(claim.acquisition) {
                        return Err(AdoptionError::Refused(
                            "restore ordinary archive files before publishing the archived API key"
                                .into(),
                        ));
                    }
                    self.check_restored_machine_id(claim)?;
                }
                Ok(merged)
            },
            || {
                check_bootstrap_cancel(cancel)?;
                self.check_bootstrap_home(claim)
            },
        )?;
        Ok(merged
            .get("datastore_mode")
            .and_then(serde_yaml::Value::as_str)
            == Some("remote")
            && !has_api_key(&merged))
    }

    fn check_bootstrap_home(&self, claim: &HomeClaim) -> Result<(), AdoptionError> {
        self.claimed_home(claim).map(drop).map_err(|_| {
            AdoptionError::Refused("Gobby home changed before publishing bootstrap.yaml".into())
        })
    }

    fn check_restored_machine_id(&self, claim: &HomeClaim) -> Result<(), AdoptionError> {
        fn parsed(bytes: &[u8]) -> Option<uuid::Uuid> {
            uuid::Uuid::parse_str(std::str::from_utf8(bytes).ok()?.trim()).ok()
        }

        let mismatch =
            || AdoptionError::Refused("restored machine ID does not match the archive".into());
        let archived = self.metadata_bytes("machine_id")?;
        let expected = archived.as_deref().and_then(parsed).ok_or_else(mismatch)?;
        let file = fs::openat(
            claim.directory(),
            "machine_id",
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map(File::from)
        .map_err(|_| mismatch())?;
        let metadata = file.metadata().map_err(|_| mismatch())?;
        if !metadata.is_file() || metadata.len() > 128 {
            return Err(mismatch());
        }
        let mut bytes = Vec::new();
        file.take(129)
            .read_to_end(&mut bytes)
            .map_err(|_| mismatch())?;
        if bytes.len() > 128 || parsed(&bytes) != Some(expected) {
            return Err(mismatch());
        }
        Ok(())
    }

    fn preview_bootstrap(&self) -> Result<(), ArchiveError> {
        let Some(archived) = self.metadata_bytes("bootstrap.yaml")? else {
            return Ok(());
        };
        let existing = read_regular_bootstrap(&self.home.join("bootstrap.yaml"))?;
        let merged = self.merge_bootstrap(&existing, &archived)?;
        validate_bootstrap_update(&existing, &merged)?;
        Ok(())
    }

    fn merge_bootstrap(
        &self,
        existing: &Mapping,
        archived: &[u8],
    ) -> Result<Mapping, AdoptionError> {
        let merged =
            archived_bootstrap(existing, archived, &self.files_home, self.restore_identity)
                .map_err(|_| AdoptionError::InvalidBootstrap)?;
        if has_api_key(&merged) {
            let machine_id = self.metadata_bytes("machine_id")?;
            require_archived_machine_id(machine_id.as_deref())
                .map_err(|error| AdoptionError::Refused(error.to_string()))?;
        }
        Ok(merged)
    }

    pub(super) fn metadata_bytes(&self, name: &str) -> io::Result<Option<Vec<u8>>> {
        let Some(member) = self
            .members
            .iter()
            .find(|member| member.area == Area::Home && member.relative.as_str() == name)
        else {
            return Ok(None);
        };
        if member.size > METADATA_LIMIT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("the archived {name} is too large"),
            ));
        }
        let mut bytes = Vec::new();
        self.reader(member).read_to_end(&mut bytes)?;
        Ok(Some(bytes))
    }

    /// Applies the validated local files while the caller still owns the claim.
    pub fn apply(&self, claim: &HomeClaim) -> Result<(), ArchiveError> {
        let home = self.claimed_home(claim)?;
        let mut applied_under = self
            .applied_under
            .lock()
            .map_err(|_| io::Error::other("archive restore state is unavailable"))?;
        *applied_under = None;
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
            self.verify_destinations(Area::Files, &self.files_home, files, &home)?;
        }
        self.verify_destinations(Area::Home, &self.home, &home, &home)?;
        let project = self
            .has_area(Area::Project)
            .then(|| self.open_project())
            .transpose()?;
        if let Some(project) = &project {
            self.verify_destinations(Area::Project, &self.project_gobby, project, &home)?;
        }
        self.write_area(Area::Home, &home)?;
        if let Some(project) = project {
            self.write_area(Area::Project, &project)?;
        }
        if let Some(files) = files {
            self.write_area(Area::Files, &files)?;
        }
        *applied_under = Some(claim.acquisition);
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
        if let Some(expected) = self.project_identity {
            let project = match FilesHome::hold_archive_project(&self.project_gobby) {
                Ok(project) => project,
                Err(FilesHomeError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                    return Err(FilesHomeError::IdentityChanged.into());
                }
                Err(error) => return Err(error.into()),
            };
            if project.root_identity() != expected {
                return Err(FilesHomeError::IdentityChanged.into());
            }
            return Ok(project);
        }

        let parent = self
            .project_gobby
            .parent()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let name = self
            .project_gobby
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        let container = FilesHome::hold_archive_project(parent)?;
        let name = RelPath::new(name)?;
        container.ensure_dir(&name)?;
        let project = FilesHome::hold_archive_project(&self.project_gobby)?;
        if container.dir_identity(&name)? != project.root_identity() {
            return Err(FilesHomeError::IdentityChanged.into());
        }
        Ok(project)
    }

    fn verify_destinations(
        &self,
        area: Area,
        base: &Path,
        files: &FilesHome,
        home: &FilesHome,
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
            refuse_control_destination(files, home, member)?;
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
            let data = self.reader(member);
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

fn check_bootstrap_cancel(cancel: &CancelSignal) -> Result<(), AdoptionError> {
    if cancel.is_cancelled() {
        return Err(AdoptionError::Refused(
            "Interrupted while restoring bootstrap.yaml".into(),
        ));
    }
    Ok(())
}

fn has_api_key(bootstrap: &Mapping) -> bool {
    bootstrap
        .get("api_key")
        .and_then(serde_yaml::Value::as_str)
        .is_some_and(|key| !key.is_empty())
}

fn refuse_control_destination(
    files: &FilesHome,
    home: &FilesHome,
    member: &Member,
) -> Result<(), ArchiveError> {
    let relative = member.relative.as_str();
    if member.area == Area::Home && matches!(relative, "bootstrap.yaml" | "machine_id") {
        // read_members already admitted these exact top-level regular members.
        return Ok(());
    }
    let mut offset = 0;
    for segment in relative.split_inclusive('/') {
        let start = offset;
        offset += segment.len();
        let name = segment.trim_end_matches('/');
        let named_control = control_name(name).is_some();
        if !named_control && name.is_ascii() {
            continue;
        }
        let parent = if start == 0 {
            files.root_identity()
        } else {
            let parent = RelPath::new(&relative[..start - 1])?;
            match files.dir_identity(&parent) {
                Ok(identity) => identity,
                Err(FilesHomeError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            }
        };
        if parent != home.root_identity() {
            continue;
        }
        if named_control || same_control_inode(home, name)? {
            let reason = if member.area == Area::Project {
                "maintenance control path resolves inside the Gobby home; run unpack from another directory"
            } else {
                "maintenance control path"
            };
            return Err(unsafe_member(&member.name, reason));
        }
    }
    Ok(())
}

fn same_control_inode(home: &FilesHome, name: &str) -> Result<bool, ArchiveError> {
    let Ok(candidate) = home.open_read(&RelPath::new(name)?) else {
        return Ok(false);
    };
    for control in CONTROL_NAMES {
        if let Ok(file) = home.open_read(&RelPath::new(control)?)
            && candidate.identity() == file.identity()
        {
            return Ok(true);
        }
    }
    Ok(false)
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
