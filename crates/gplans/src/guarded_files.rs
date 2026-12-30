//! Read and publish plan files beneath a held, metadata-guarded checkout.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::path::{Component, Path, PathBuf};

use gobby_core::checkout_paths::{PathError, Target};
use gobby_core::git_checkout::CheckoutIdentity;
use gobby_core::held_directory;
use gobby_core::project_metadata::{self, MAX_LOCK_WAIT, MetadataGuard, MetadataRefusal};
use rustix::fs::{self, AtFlags, Mode, OFlags, RenameFlags};
use rustix::io::Errno;

const PLAN_FOLDER: &str = ".gobby/plans";
/// Byte ceiling for reading checkout metadata and source files.
pub const MAX_CHECKOUT_SOURCE_BYTES: u64 = 8 * 1024 * 1024;
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[derive(Debug, thiserror::Error)]
pub enum FileError {
    #[error("Plan file is outside the project plan folder")]
    Outside,
    #[error("Plan file path contains a symlink")]
    Symlink,
    #[error("plan file not found: {0}")]
    Missing(PathBuf),
    #[error("Plan file exceeds the configured byte limit")]
    Limit,
    #[error("plan or coverage file changed before publication")]
    Changed,
    #[error("archive destination already exists: {0}")]
    ArchiveExists(PathBuf),
    #[error("coverage manifest path collides with another spelling")]
    CaseCollision,
    #[error("project metadata refused: {0:?}")]
    Metadata(MetadataRefusal),
    #[error("the registered project metadata does not own this checkout")]
    WrongProject,
    #[error("could not access the project plan folder: {0}")]
    Io(#[from] io::Error),
}

pub struct PlanFolder {
    root: PathBuf,
    project_id: String,
    checkout: File,
    plans: OwnedFd,
    metadata: MetadataGuard,
    max_plan_bytes: u64,
}

/// A held, verified checkout for reading plan sources without following links.
pub struct PlanCheckout {
    root: PathBuf,
    project_id: String,
    checkout: File,
    metadata: MetadataGuard,
    max_plan_bytes: u64,
}

impl PlanCheckout {
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn open(root: PathBuf, project_id: &str) -> Result<Self, FileError> {
        Self::open_with_limit(
            root,
            project_id,
            gobby_core::config::plan_file_limit::effective(None),
        )
    }

    pub fn open_with_limit(
        root: PathBuf,
        project_id: &str,
        max_plan_bytes: u64,
    ) -> Result<Self, FileError> {
        let checkout = held_directory::open(&root)?;
        let root = root.canonicalize()?;
        if !held_directory::still_names(&root, &checkout) {
            return Err(FileError::Changed);
        }
        let metadata = project_metadata::lock_in(&checkout, &root, MAX_LOCK_WAIT)
            .map_err(FileError::Metadata)?;
        let marker = metadata
            .read_bounded(MAX_CHECKOUT_SOURCE_BYTES)
            .map_err(FileError::Metadata)?;
        if !marker.as_ref().is_some_and(|object| {
            object
                .get("id")
                .or_else(|| object.get("project_id"))
                .and_then(serde_json::Value::as_str)
                == Some(project_id)
        }) {
            return Err(FileError::WrongProject);
        }
        Ok(Self {
            root,
            project_id: project_id.to_owned(),
            checkout,
            metadata,
            max_plan_bytes,
        })
    }

    pub fn relative(&self, input: &Path) -> Result<PathBuf, FileError> {
        relative_to_checkout(&self.root, input)
    }

    pub fn read(&self, relative: &Path) -> Result<Vec<u8>, FileError> {
        self.verify()?;
        read_checkout_source(&self.checkout, &self.root, relative, self.max_plan_bytes)
    }

    fn verify(&self) -> Result<(), FileError> {
        if !held_directory::still_names(&self.root, &self.checkout)
            || !self
                .metadata
                .is_current_in(&self.checkout)
                .map_err(FileError::Metadata)?
        {
            return Err(FileError::Changed);
        }
        Ok(())
    }

    pub fn checkout_identity(&self) -> Option<CheckoutIdentity> {
        CheckoutIdentity::observe(&self.root, &self.checkout).ok()
    }

    pub fn into_plan_folder(self, create: bool) -> Result<PlanFolder, FileError> {
        self.verify()?;
        let held = OwnedFd::from(self.checkout.try_clone()?);
        let open_plans = || {
            Target::below(&held, Path::new(PLAN_FOLDER))
                .and_then(Target::directory)
                .map_err(|error| path_error(error, &self.root.join(PLAN_FOLDER)))
        };
        let plans = match open_plans() {
            Err(FileError::Missing(_)) if create => {
                let gobby = Target::below(&held, Path::new(".gobby"))
                    .and_then(Target::directory)
                    .map_err(|error| path_error(error, &self.root.join(".gobby")))?;
                match fs::mkdirat(&gobby, "plans", Mode::from_raw_mode(0o700)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => return Err(io::Error::from(error).into()),
                }
                open_plans()?
            }
            result => result?,
        };
        Ok(PlanFolder {
            root: self.root,
            project_id: self.project_id,
            checkout: self.checkout,
            plans,
            metadata: self.metadata,
            max_plan_bytes: self.max_plan_bytes,
        })
    }
}

impl PlanFolder {
    /// Hold the project's metadata guard and open its plan folder without following links.
    pub fn open(root: PathBuf, project_id: &str) -> Result<Self, FileError> {
        PlanCheckout::open(root, project_id)?.into_plan_folder(false)
    }

    pub fn open_with_limit(
        root: PathBuf,
        project_id: &str,
        max_plan_bytes: u64,
    ) -> Result<Self, FileError> {
        PlanCheckout::open_with_limit(root, project_id, max_plan_bytes)?.into_plan_folder(false)
    }

    pub fn verify_project(&self, project_id: &str) -> Result<(), FileError> {
        if self.project_id != project_id {
            return Err(FileError::WrongProject);
        }
        self.verify_folder()
    }

    /// Return the canonical root if the registry name still denotes this held checkout.
    pub fn verify_checkout_root(&self, registered: &Path) -> Result<&Path, FileError> {
        if !held_directory::still_names(registered, &self.checkout) {
            return Err(FileError::Changed);
        }
        Ok(&self.root)
    }

    pub fn relative(&self, input: &Path) -> Result<PathBuf, FileError> {
        let full = self.root.join(input);
        let tail = full
            .strip_prefix(self.root.join(PLAN_FOLDER))
            .map_err(|_| FileError::Outside)?;
        if tail.as_os_str().is_empty()
            || tail
                .components()
                .any(|part| !matches!(part, Component::Normal(_)))
        {
            return Err(FileError::Outside);
        }
        Ok(tail.to_owned())
    }

    pub fn absolute(&self, relative: &Path) -> PathBuf {
        self.root.join(Self::stored_path(relative))
    }

    pub fn stored_path(relative: &Path) -> PathBuf {
        Path::new(PLAN_FOLDER).join(relative)
    }

    pub fn checkout_relative(&self, path: &Path) -> Result<PathBuf, FileError> {
        relative_to_checkout(&self.root, path)
    }

    pub fn archive_destination(source: &Path) -> PathBuf {
        Path::new("completed").join(source.strip_prefix(PLAN_FOLDER).unwrap_or(source))
    }

    /// Git identity from the same checkout descriptor as the metadata and plan file reads.
    pub fn checkout_identity(&self) -> Option<CheckoutIdentity> {
        self.verify_folder().ok()?;
        CheckoutIdentity::observe(&self.root, &self.checkout)
            .ok()
            .filter(CheckoutIdentity::is_current)
    }

    pub fn read(&self, relative: &Path) -> Result<Vec<u8>, FileError> {
        let file = self.open_plan(relative)?;
        let mut bytes = Vec::new();
        file.take(self.max_plan_bytes.saturating_add(1))
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > self.max_plan_bytes {
            return Err(FileError::Limit);
        }
        Ok(bytes)
    }

    pub fn checkout_root(&self) -> &Path {
        &self.root
    }

    /// Read a review citation beneath the held checkout with its fixed size limit.
    pub fn read_review_source(&self, relative: &Path) -> Result<Vec<u8>, FileError> {
        self.verify_folder()?;
        read_checkout_source(
            &self.checkout,
            &self.root,
            relative,
            MAX_CHECKOUT_SOURCE_BYTES,
        )
    }

    pub fn read_plan_source(&self, relative: &Path) -> Result<Vec<u8>, FileError> {
        self.verify_folder()?;
        read_checkout_source(&self.checkout, &self.root, relative, self.max_plan_bytes)
    }

    /// Verify that a plan can be opened through the guard without reading its contents.
    pub fn check_readable(&self, relative: &Path) -> Result<(), FileError> {
        if self.open_plan(relative)?.metadata()?.len() > self.max_plan_bytes {
            return Err(FileError::Limit);
        }
        Ok(())
    }

    fn open_plan(&self, relative: &Path) -> Result<File, FileError> {
        self.verify_folder()?;
        Target::below(&self.plans, relative)
            .and_then(Target::open_file)
            .map_err(|error| path_error(error, &self.absolute(relative)))
    }

    pub(crate) fn optional(&self, path: &Path) -> Result<Option<Vec<u8>>, FileError> {
        match self.read(path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(FileError::Missing(_)) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn verify_source(&self, path: &Path, expected: &[u8]) -> Result<(), FileError> {
        if self.optional(path)?.as_deref() != Some(expected) {
            return Err(FileError::Changed);
        }
        Ok(())
    }

    pub(crate) fn refuse_case_aliases(&self, path: &Path) -> Result<(), FileError> {
        let mut directory = self.plans.try_clone()?;
        let mut components = path.components().peekable();
        while let Some(Component::Normal(part)) = components.next() {
            let spelling = part.to_string_lossy();
            for entry in fs::Dir::read_from(&directory).map_err(io::Error::from)? {
                let entry = entry.map_err(io::Error::from)?;
                let name = entry.file_name().to_string_lossy();
                if name != spelling && name.eq_ignore_ascii_case(&spelling) {
                    return Err(FileError::CaseCollision);
                }
            }
            if components.peek().is_none() {
                break;
            }
            directory = match fs::openat(&directory, part, DIR_FLAGS, Mode::empty()) {
                Ok(child) => child,
                Err(Errno::NOENT) => return Ok(()),
                Err(error) => {
                    return Err(path_error(PathError::Unopened(error), &self.absolute(path)));
                }
            };
        }
        Ok(())
    }

    /// Place an exclusive archive link while keeping the registered source readable until commit.
    /// An identical pair of links can be left by an interrupted attempt and reused on retry.
    pub fn stage_archive(
        &self,
        source: &Path,
        completed: &Path,
        bytes: &[u8],
    ) -> Result<ArchiveMove, FileError> {
        self.verify_checkout_source(source, bytes)?;
        let (from, name) = self.checkout_parent(source)?;
        let (to, destination) = self.parent(completed, true)?;
        self.verify_checkout_source(source, bytes)?;
        let original =
            fs::statat(&from, &name, AtFlags::SYMLINK_NOFOLLOW).map_err(io::Error::from)?;
        if fs::FileType::from_raw_mode(original.st_mode) != fs::FileType::RegularFile {
            return Err(FileError::Changed);
        }
        match fs::linkat(&from, &name, &to, &destination, AtFlags::empty()) {
            Ok(()) => {}
            Err(Errno::EXIST) => {
                let existing = fs::statat(&to, &destination, AtFlags::SYMLINK_NOFOLLOW)
                    .map_err(io::Error::from)?;
                if !same_file(&existing, &original) {
                    return Err(FileError::ArchiveExists(self.absolute(completed)));
                }
            }
            Err(error) => return Err(io::Error::from(error).into()),
        }
        let archive = ArchiveMove {
            from,
            name,
            to,
            destination,
            original,
        };
        archive.verify()?;
        Ok(archive)
    }

    /// Report candidate source aliases whose inode matches the completed file.
    pub fn retained_archive_links(&self, completed: &Path) -> Result<Vec<PathBuf>, FileError> {
        let suffix = completed
            .strip_prefix("completed")
            .map_err(|_| FileError::Outside)?;
        if suffix.as_os_str().is_empty() {
            return Err(FileError::Outside);
        }
        let (to, destination) = match self.parent(completed, false) {
            Ok(opened) => opened,
            Err(FileError::Missing(_)) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let current = match fs::statat(&to, &destination, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => return Ok(Vec::new()),
            Err(error) => return Err(io::Error::from(error).into()),
        };
        if fs::FileType::from_raw_mode(current.st_mode) != fs::FileType::RegularFile {
            return Ok(Vec::new());
        }
        // The archived row has no original source path. A matching inode does not prove which
        // path was the registered source, so an archived retry leaves both candidates alone.
        let managed = Self::stored_path(suffix);
        let mut retained = Vec::new();
        for candidate in [managed.as_path(), suffix] {
            if candidate == suffix && suffix.starts_with(PLAN_FOLDER) {
                continue;
            }
            let (from, name) = match self.checkout_parent(candidate) {
                Ok(opened) => opened,
                Err(FileError::Missing(_) | FileError::Symlink) => continue,
                Err(error) => return Err(error),
            };
            let original = match fs::statat(&from, &name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(Errno::NOENT) => continue,
                Err(error) => return Err(io::Error::from(error).into()),
            };
            if same_file(&original, &current) {
                retained.push(candidate.to_path_buf());
            }
        }
        Ok(retained)
    }

    pub(crate) fn remove_coverage(&self, path: &Path, previous: &[u8]) -> Result<(), FileError> {
        let (parent, name) = self.parent(path, false)?;
        self.verify_source(path, previous)?;
        fs::unlinkat(&parent, &name, AtFlags::empty()).map_err(io::Error::from)?;
        Ok(())
    }

    /// Atomically replace a plan, preserving ordinary permission bits, after rechecking its bytes.
    pub fn replace_plan(
        &self,
        path: &Path,
        expected: &[u8],
        replacement: &[u8],
    ) -> Result<(), FileError> {
        let staged = self.stage_plan(path, expected, replacement)?;
        self.publish_staged_plan(staged, expected)
    }

    /// Write and sync a replacement beside the original before a database row is locked.
    pub fn stage_plan(
        &self,
        path: &Path,
        expected: &[u8],
        replacement: &[u8],
    ) -> Result<StagedPlan, FileError> {
        self.verify_source(path, expected)?;
        let (parent, name) = self.parent(path, false)?;
        let stat =
            fs::statat(&parent, &name, AtFlags::SYMLINK_NOFOLLOW).map_err(io::Error::from)?;
        let staged = StagedFile::new(
            parent,
            replacement,
            Mode::from_raw_mode(stat.st_mode & 0o777),
        )?;
        Ok(StagedPlan {
            path: path.to_owned(),
            staged,
        })
    }

    pub fn publish_staged_plan(&self, plan: StagedPlan, expected: &[u8]) -> Result<(), FileError> {
        self.verify_source(&plan.path, expected)?;
        let (parent, name) = self.parent(&plan.path, false)?;
        let current_parent = fs::fstat(&parent).map_err(io::Error::from)?;
        let staged_parent = fs::fstat(&plan.staged.parent).map_err(io::Error::from)?;
        if current_parent.st_dev != staged_parent.st_dev
            || current_parent.st_ino != staged_parent.st_ino
        {
            return Err(FileError::Changed);
        }
        plan.staged.publish(&name, true)?;
        File::from(parent).sync_all()?;
        Ok(())
    }

    pub fn sync_plan_parent(&self, path: &Path) -> Result<(), FileError> {
        let (parent, _) = self.parent(path, false)?;
        File::from(parent).sync_all()?;
        Ok(())
    }

    pub(crate) fn publish_coverage(
        &self,
        path: &Path,
        previous: Option<&[u8]>,
        bytes: &[u8],
        plan: &Path,
        plan_bytes: &[u8],
    ) -> Result<(), FileError> {
        self.verify_checkout_source(plan, plan_bytes)?;
        let (parent, name) = self.parent(path, true)?;
        let staged = StagedFile::new(parent, bytes, Mode::from_raw_mode(0o600))?;
        self.verify_checkout_source(plan, plan_bytes)?;
        if self.optional(path)?.as_deref() != previous {
            return Err(FileError::Changed);
        }
        staged.publish(&name, previous.is_some())
    }

    fn parent(&self, path: &Path, create: bool) -> Result<(OwnedFd, OsString), FileError> {
        self.verify_folder()?;
        let mut directory = self.plans.try_clone()?;
        let parent = path.parent().ok_or(FileError::Outside)?;
        for part in parent.components() {
            let Component::Normal(part) = part else {
                return Err(FileError::Outside);
            };
            if create {
                match fs::mkdirat(&directory, part, Mode::from_raw_mode(0o700)) {
                    Ok(()) | Err(Errno::EXIST) => {}
                    Err(error) => return Err(io::Error::from(error).into()),
                }
            }
            directory = fs::openat(&directory, part, DIR_FLAGS, Mode::empty())
                .map_err(|error| path_error(PathError::Unopened(error), &self.absolute(path)))?;
        }
        let name = path.file_name().ok_or(FileError::Outside)?.to_owned();
        Ok((directory, name))
    }

    fn checkout_parent(&self, path: &Path) -> Result<(OwnedFd, OsString), FileError> {
        self.verify_folder()?;
        let checkout = OwnedFd::from(self.checkout.try_clone()?);
        Target::below(&checkout, path)
            .and_then(Target::parent)
            .map_err(|error| path_error(error, &self.root.join(path)))
    }

    pub fn verify_checkout_source(&self, path: &Path, bytes: &[u8]) -> Result<(), FileError> {
        if self.read_plan_source(path)?.as_slice() != bytes {
            return Err(FileError::Changed);
        }
        Ok(())
    }

    fn verify_folder(&self) -> Result<(), FileError> {
        let checkout = held_directory::still_names(&self.root, &self.checkout);
        let metadata = self
            .metadata
            .is_current_in(&self.checkout)
            .map_err(FileError::Metadata)?;
        let root = OwnedFd::from(self.checkout.try_clone()?);
        let current = Target::below(&root, Path::new(PLAN_FOLDER))
            .and_then(Target::directory)
            .map_err(|error| path_error(error, &self.root.join(PLAN_FOLDER)))?;
        let current = fs::fstat(&current).map_err(io::Error::from)?;
        let held = fs::fstat(&self.plans).map_err(io::Error::from)?;
        if !checkout || !metadata || current.st_ino != held.st_ino || current.st_dev != held.st_dev
        {
            return Err(FileError::Changed);
        }
        Ok(())
    }
}

fn relative_to_checkout(root: &Path, input: &Path) -> Result<PathBuf, FileError> {
    let relative = if input.is_absolute() {
        input.strip_prefix(root).map_err(|_| FileError::Outside)?
    } else {
        input
    };
    let mut normalized = PathBuf::new();
    for part in relative.components() {
        match part {
            Component::Normal(name) => normalized.push(name),
            Component::CurDir => {}
            _ => return Err(FileError::Outside),
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(FileError::Outside);
    }
    Ok(normalized)
}

fn read_checkout_source(
    checkout: &File,
    root: &Path,
    path: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, FileError> {
    let checkout = OwnedFd::from(checkout.try_clone()?);
    let file = Target::below(&checkout, path)
        .and_then(Target::open_file)
        .map_err(|error| path_error(error, &root.join(path)))?;
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max_bytes {
        return Err(FileError::Limit);
    }
    Ok(bytes)
}

pub struct StagedPlan {
    path: PathBuf,
    staged: StagedFile,
}

struct StagedFile {
    parent: OwnedFd,
    name: Option<String>,
}

impl StagedFile {
    fn new(parent: OwnedFd, bytes: &[u8], mode: Mode) -> Result<Self, FileError> {
        let name = format!(".plan-{}.tmp", uuid::Uuid::new_v4());
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let mut file = File::from(
            fs::openat(&parent, name.as_str(), flags, Mode::from_raw_mode(0o600))
                .map_err(io::Error::from)?,
        );
        let staged = Self {
            parent,
            name: Some(name),
        };
        file.write_all(bytes)?;
        fs::fchmod(&file, mode).map_err(io::Error::from)?;
        file.sync_all()?;
        Ok(staged)
    }

    fn publish(mut self, name: &std::ffi::OsStr, replace: bool) -> Result<(), FileError> {
        let stage = self.name.as_deref().expect("unpublished staging file");
        if replace {
            fs::renameat(&self.parent, stage, &self.parent, name).map_err(io::Error::from)?;
        } else {
            fs::renameat_with(
                &self.parent,
                stage,
                &self.parent,
                name,
                RenameFlags::NOREPLACE,
            )
            .map_err(io::Error::from)?;
        }
        self.name = None;
        Ok(())
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if let Some(name) = &self.name {
            let _ = fs::unlinkat(&self.parent, name.as_str(), AtFlags::empty());
        }
    }
}

fn path_error(error: PathError, path: &Path) -> FileError {
    match error {
        PathError::Outside | PathError::Unopened(Errno::LOOP) => FileError::Symlink,
        PathError::Missing | PathError::Unopened(Errno::NOENT) => {
            FileError::Missing(path.to_owned())
        }
        PathError::Denied => FileError::Io(io::ErrorKind::PermissionDenied.into()),
        PathError::Unopened(error) => FileError::Io(error.into()),
    }
}

pub struct ArchiveMove {
    from: OwnedFd,
    name: OsString,
    to: OwnedFd,
    destination: OsString,
    original: fs::Stat,
}

impl ArchiveMove {
    fn verify(&self) -> Result<(), FileError> {
        let source = fs::statat(&self.from, &self.name, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(io::Error::from)?;
        let destination = fs::statat(&self.to, &self.destination, AtFlags::SYMLINK_NOFOLLOW)
            .map_err(io::Error::from)?;
        if !same_file(&source, &self.original) || !same_file(&destination, &self.original) {
            return Err(FileError::Changed);
        }
        Ok(())
    }

    /// After rollback the source is still present. Remove only the link staged by the archive.
    pub fn rollback(self) -> Result<(), FileError> {
        self.verify()?;
        fs::unlinkat(&self.to, &self.destination, AtFlags::empty()).map_err(io::Error::from)?;
        Ok(())
    }

    /// After commit the destination owns the content. Remove the old source link.
    pub fn finish(self) -> Result<(), FileError> {
        self.verify()?;
        fs::unlinkat(&self.from, &self.name, AtFlags::empty()).map_err(io::Error::from)?;
        Ok(())
    }
}

fn same_file(left: &fs::Stat, right: &fs::Stat) -> bool {
    fs::FileType::from_raw_mode(left.st_mode) == fs::FileType::RegularFile
        && fs::FileType::from_raw_mode(right.st_mode) == fs::FileType::RegularFile
        && left.st_dev == right.st_dev
        && left.st_ino == right.st_ino
}
