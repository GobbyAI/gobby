use std::{
    fs::File,
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

use sha2::{Digest, Sha256};

use super::manifest::ArtifactRecord;

#[cfg(unix)]
use {
    gobby_core::checkout_paths::{PathError, Target},
    rustix::{
        fd::OwnedFd,
        fs::{self, Mode, OFlags},
        io::Errno,
    },
};

#[cfg(unix)]
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

#[cfg(unix)]
pub(super) fn target(path: &Path) -> io::Result<Target> {
    let path = std::path::absolute(path)?;
    let root = fs::open("/", DIR_FLAGS, Mode::empty())?;
    let relative = path.strip_prefix("/").map_err(io::Error::other)?;
    Target::below(&root, relative).map_err(path_error)
}

#[cfg(unix)]
pub(super) fn path_error(error: PathError) -> io::Error {
    match error {
        PathError::Outside => io::Error::new(io::ErrorKind::InvalidInput, "unsafe backup path"),
        PathError::Missing => io::Error::from(io::ErrorKind::NotFound),
        PathError::Denied => io::Error::from(io::ErrorKind::PermissionDenied),
        PathError::Unopened(error) => error.into(),
    }
}

pub fn open_regular_binary(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        open_single_link(target(path)?)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(unsupported())
    }
}

#[cfg(unix)]
fn open_single_link(target: Target) -> io::Result<File> {
    use std::os::unix::fs::MetadataExt;

    let file = target.open_file().map_err(path_error)?;
    if file.metadata()?.nlink() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "backup file must have one link",
        ));
    }
    Ok(file)
}

pub fn open_exclusive_binary(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        let (parent, name) = target(path)?.parent().map_err(path_error)?;
        create_private_file(&parent, &name)
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(unsupported())
    }
}

/// Makes the new file `path` in the backup, and its directory when that is missing.
pub(super) fn create_artifact(root: &Path, path: &str) -> io::Result<File> {
    #[cfg(unix)]
    {
        let (parent, stage_name) = parent_and_name(root)?;
        let parent = open_backup_parent(parent, false)?;
        let stage = fs::openat(parent, stage_name, DIR_FLAGS, Mode::empty())?;
        private_staging(&stage)?;
        let (directories, name) = parent_and_name(Path::new(path))?;
        let directory = walk_directories(stage, directories, true, true)?;
        trusted_directory(&directory, true)?;
        create_private_file(&directory, name)
    }
    #[cfg(not(unix))]
    open_exclusive_binary(&root.join(path))
}

#[cfg(unix)]
fn create_private_file(parent: &OwnedFd, name: &std::ffi::OsStr) -> io::Result<File> {
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    Ok(fs::openat(parent, name, flags, Mode::RUSR | Mode::WUSR)?.into())
}

pub fn file_digest(path: &Path) -> io::Result<(String, u64)> {
    digest_reader(open_regular_binary(path)?)
}

pub(crate) fn digest_reader(mut source: impl Read) -> io::Result<(String, u64)> {
    let mut digest = Sha256::new();
    let mut size = 0_u64;
    let mut buffer = [0; 8192];
    loop {
        let count = match source.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
        size += count as u64;
    }
    Ok((hex_digest(&digest.finalize()), size))
}

pub(crate) fn hex_digest(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        output.push(char::from(DIGITS[usize::from(byte >> 4)]));
        output.push(char::from(DIGITS[usize::from(byte & 15)]));
    }
    output
}

pub fn artifact_integrity_errors(root: &Path, artifacts: &[ArtifactRecord]) -> Vec<String> {
    let mut errors = Vec::new();
    for artifact in artifacts {
        let relative = Path::new(&artifact.path);
        if !safe_artifact_path(relative) {
            errors.push(format!("unsafe backup artifact path: {:?}", artifact.path));
            continue;
        }
        let (hash, size) = match file_digest(&root.join(relative)) {
            Ok(digest) => digest,
            Err(error) => {
                errors.push(format!(
                    "cannot read backup artifact {:?}: {error}",
                    artifact.path
                ));
                continue;
            }
        };
        if size != artifact.size_bytes {
            errors.push(format!("artifact size mismatch for {:?}", artifact.path));
        }
        if hash != artifact.sha256 {
            errors.push(format!("artifact sha256 mismatch for {:?}", artifact.path));
        }
    }
    errors
}

pub fn verify_artifacts(root: &Path, artifacts: &[ArtifactRecord]) -> io::Result<()> {
    let errors = artifact_integrity_errors(root, artifacts);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            errors.join("; "),
        ))
    }
}

fn safe_artifact_path(path: &Path) -> bool {
    path.file_name().is_some()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir))
}

#[cfg(unix)]
fn open_backup_parent(path: &Path, create: bool) -> io::Result<OwnedFd> {
    let path = std::path::absolute(path)?;
    let relative = path.strip_prefix("/").map_err(io::Error::other)?;
    walk_directories(
        fs::open("/", DIR_FLAGS, Mode::empty())?,
        relative,
        create,
        false,
    )
}

#[cfg(unix)]
fn walk_directories(
    mut current: OwnedFd,
    relative: &Path,
    create: bool,
    check_permissions: bool,
) -> io::Result<OwnedFd> {
    for component in relative.components() {
        if check_permissions {
            trusted_directory(&current, false)?;
        }
        let Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsafe backup directory",
            ));
        };
        current = match fs::openat(&current, name, DIR_FLAGS, Mode::empty()) {
            Ok(next) => next,
            Err(Errno::NOENT) if create => {
                match fs::mkdirat(&current, name, Mode::RWXU) {
                    Ok(()) => fs::fsync(&current)?,
                    Err(Errno::EXIST) => {}
                    Err(error) => return Err(error.into()),
                }
                fs::openat(&current, name, DIR_FLAGS, Mode::empty())?
            }
            Err(error) => return Err(error.into()),
        };
    }
    Ok(current)
}

#[cfg(unix)]
fn trusted_directory(directory: &OwnedFd, private: bool) -> io::Result<()> {
    let stat = fs::fstat(directory)?;
    let owned = stat.st_uid == rustix::process::geteuid().as_raw();
    let shared_write = stat.st_mode & 0o022 != 0;
    // A trusted sticky ancestor (such as /tmp) protects entries owned by us or root.
    let trusted = if private {
        owned && !shared_write
    } else {
        (owned || stat.st_uid == 0) && (!shared_write || stat.st_mode & 0o1000 != 0)
    };
    if !trusted {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "untrusted backup parent",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn private_staging(directory: &OwnedFd) -> io::Result<fs::Stat> {
    let stat = fs::fstat(directory)?;
    if stat.st_uid != rustix::process::geteuid().as_raw() || stat.st_mode & 0o7777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "untrusted backup staging directory",
        ));
    }
    Ok(stat)
}

pub fn create_staging_directory(final_root: &Path) -> io::Result<PathBuf> {
    #[cfg(unix)]
    {
        Ok(create_staging(final_root)?.0)
    }
    #[cfg(not(unix))]
    {
        let _ = final_root;
        Err(unsupported())
    }
}

#[cfg(unix)]
/// Inspect the destination without opening a backup claim or creating directories.
pub fn backup_output_free_bytes(output: &Path) -> io::Result<u64> {
    let output = std::path::absolute(output)?;
    let (parent, name) = parent_and_name(&output)?;
    if parent.components().any(|part| part == Component::ParentDir) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "backup output contains a parent traversal",
        ));
    }
    for ancestor in parent.ancestors() {
        let fd = match open_backup_parent(ancestor, false) {
            Ok(fd) => fd,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if ancestor == parent {
            require_absent(&fd, name)?;
        }
        let space = fs::fstatvfs(&fd)?;
        return Ok(space.f_bavail.saturating_mul(space.f_frsize));
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no existing backup output ancestor",
    ))
}

#[cfg(unix)]
fn require_absent(parent: &OwnedFd, name: &std::ffi::OsStr) -> io::Result<()> {
    match fs::statat(parent, name, fs::AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => Ok(()),
        Err(error) => Err(error.into()),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "backup output exists",
        )),
    }
}

#[cfg(unix)]
fn create_staging(final_root: &Path) -> io::Result<(PathBuf, OwnedFd, OwnedFd)> {
    let final_root = std::path::absolute(final_root)?;
    let (parent, name) = parent_and_name(&final_root)?;
    let fd = open_backup_parent(parent, true)?;
    require_absent(&fd, name)?;
    let mut staging = std::ffi::OsString::from(".");
    staging.push(name);
    staging.push(format!(".{}.tmp", uuid::Uuid::new_v4()));
    fs::mkdirat(&fd, &staging, Mode::RWXU)?;
    let opened = fs::openat(&fd, &staging, DIR_FLAGS, Mode::empty()).and_then(|directory| {
        fs::fchmod(&directory, Mode::RWXU)?;
        Ok(directory)
    });
    match opened {
        Ok(directory) => Ok((parent.join(staging), fd, directory)),
        Err(error) => {
            let _ = fs::unlinkat(&fd, &staging, fs::AtFlags::REMOVEDIR);
            Err(error.into())
        }
    }
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
pub(super) struct StagingBackup {
    path: PathBuf,
    parent: OwnedFd,
    directory: OwnedFd,
    cleanup: bool,
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
impl StagingBackup {
    pub(super) fn create(output: &Path) -> io::Result<Self> {
        let (path, parent, directory) = create_staging(output)?;
        Ok(Self {
            path,
            parent,
            directory,
            cleanup: true,
        })
    }

    pub(super) fn retain(&mut self) {
        self.cleanup = false;
    }

    pub(super) fn open(path: &Path) -> io::Result<Self> {
        let path = std::path::absolute(path)?;
        let (parent, name) = parent_and_name(&path)?;
        let parent = open_backup_parent(parent, false)?;
        let directory = fs::openat(&parent, name, DIR_FLAGS, Mode::empty())?;
        private_staging(&directory)?;
        Ok(Self {
            path,
            parent,
            directory,
            cleanup: false,
        })
    }

    pub(super) fn check_path(&self) -> io::Result<()> {
        let (parent, name) = parent_and_name(&self.path)?;
        let current = open_backup_parent(parent, false)?;
        let held_parent = fs::fstat(&self.parent)?;
        let named_parent = fs::fstat(&current)?;
        let held = private_staging(&self.directory)?;
        let named = fs::statat(current, name, fs::AtFlags::SYMLINK_NOFOLLOW)?;
        if !same_object(&held_parent, &named_parent) || !same_object(&held, &named) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "backup staging changed during capture or publication",
            ));
        }
        Ok(())
    }

    pub(super) fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
impl Drop for StagingBackup {
    fn drop(&mut self) {
        if self.cleanup
            && let Some(name) = self.path.file_name()
            && let Err(error) = remove_held_directory(&self.parent, name, &self.directory)
            && error.kind() != io::ErrorKind::NotFound
        {
            eprintln!("Hub backup staging cleanup failed: {error}");
        }
    }
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn remove_held_directory(
    parent: &OwnedFd,
    name: &std::ffi::OsStr,
    dir: &OwnedFd,
) -> io::Result<()> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    let held = fs::fstat(dir)?;
    let named = || fs::statat(parent, name, fs::AtFlags::SYMLINK_NOFOLLOW);
    if !same_object(&held, &named()?) {
        return Ok(());
    }
    for entry in fs::Dir::read_from(dir)? {
        let entry = entry?;
        let child = OsStr::from_bytes(entry.file_name().to_bytes());
        if child == "." || child == ".." {
            continue;
        }
        match fs::openat(dir, child, DIR_FLAGS, Mode::empty()) {
            Ok(subdir) if fs::fstat(&subdir)?.st_dev == held.st_dev => {
                remove_held_directory(dir, child, &subdir)?;
            }
            Ok(_) => {
                return Err(io::Error::other(
                    "backup staging contains a mounted directory",
                ));
            }
            Err(Errno::NOTDIR | Errno::LOOP) => fs::unlinkat(dir, child, fs::AtFlags::empty())?,
            Err(Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
        }
    }
    if same_object(&held, &named()?) {
        fs::unlinkat(parent, name, fs::AtFlags::REMOVEDIR)?;
    }
    Ok(())
}

#[cfg(unix)]
fn parent_and_name(path: &Path) -> io::Result<(&Path, &std::ffi::OsStr)> {
    path.parent().zip(path.file_name()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "backup output requires a directory name",
        )
    })
}

/// Whether rename took place before a publication error.
#[derive(Debug, thiserror::Error)]
pub enum PublishError {
    #[error("backup was not published: {0}")]
    NotPublished(#[from] io::Error),
    #[cfg(any(target_os = "linux", target_vendor = "apple"))]
    #[error("backup was published but parent sync failed: {source}")]
    PublishedParentSyncFailed {
        #[source]
        source: io::Error,
        retained: RetainedBackup,
    },
}

/// The descriptors still held when the backup was renamed.
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
#[derive(Debug)]
pub struct RetainedBackup {
    parent: OwnedFd,
    directory: OwnedFd,
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
impl RetainedBackup {
    pub(super) fn reverify(
        &self,
        final_root: &Path,
        expected: &super::manifest::HubBackupManifest,
    ) -> io::Result<()> {
        use super::manifest::{MANIFEST_NAME, load_manifest};

        let final_root = std::path::absolute(final_root)?;
        let (parent, name) = parent_and_name(&final_root)?;
        let current = open_backup_parent(parent, false)?;
        let parent_stat = fs::fstat(&self.parent)?;
        let current_stat = fs::fstat(&current)?;
        let directory = private_staging(&self.directory)?;
        let named = fs::statat(&current, name, fs::AtFlags::SYMLINK_NOFOLLOW)?;
        if !same_object(&parent_stat, &current_stat) || !same_object(&directory, &named) {
            return Err(io::Error::other("published backup directory changed"));
        }
        let manifest = load_manifest(&final_root.join(MANIFEST_NAME))?;
        if &manifest != expected {
            return Err(io::Error::other("published backup manifest changed"));
        }
        verify_artifacts(&final_root, &manifest.artifacts)
    }
}

/// Publishes a synced backup without replacing an existing destination.
///
/// The caller must exclude mutations to the trusted parent and staging name from
/// validation through rename. Preserve an already published directory and verify
/// its manifest, artifacts and parent durability before retrying.
#[cfg(any(target_os = "linux", target_vendor = "apple"))]
pub fn publish_staged_backup(staging: &Path, final_root: &Path) -> Result<(), PublishError> {
    publish_with_parent_sync(staging, final_root, |parent| {
        fs::fsync(parent).map_err(io::Error::from)
    })
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
pub(super) fn publish_with_parent_sync(
    staging: &Path,
    final_root: &Path,
    sync_parent: impl FnOnce(&OwnedFd) -> io::Result<()>,
) -> Result<(), PublishError> {
    StagingBackup::open(staging)?.publish(final_root, sync_parent)
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
impl StagingBackup {
    pub(super) fn publish(
        &self,
        final_root: &Path,
        sync_parent: impl FnOnce(&OwnedFd) -> io::Result<()>,
    ) -> Result<(), PublishError> {
        let final_root = std::path::absolute(final_root)?;
        let (parent, name) = parent_and_name(&final_root)?;
        let (staging_parent, staging_name) = parent_and_name(&self.path)?;
        if staging_parent != parent || staging_name == name {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "backup staging must be a distinct sibling",
            )
            .into());
        }
        let retained = RetainedBackup {
            parent: self.parent.try_clone()?,
            directory: self.directory.try_clone()?,
        };
        fsync_tree(&self.directory)?;
        self.check_path()?;
        fs::renameat_with(
            &self.parent,
            staging_name,
            &self.parent,
            name,
            fs::RenameFlags::NOREPLACE,
        )
        .map_err(io::Error::from)?;
        sync_parent(&self.parent)
            .map_err(|source| PublishError::PublishedParentSyncFailed { source, retained })
    }
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn same_object(left: &fs::Stat, right: &fs::Stat) -> bool {
    left.st_dev == right.st_dev && left.st_ino == right.st_ino
}

#[cfg(any(target_os = "linux", target_vendor = "apple"))]
fn fsync_tree(directory: &OwnedFd) -> io::Result<()> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    for entry in fs::Dir::read_from(directory)? {
        let entry = entry?;
        let name = OsStr::from_bytes(entry.file_name().to_bytes());
        if name == "." || name == ".." {
            continue;
        }
        let stat = fs::statat(directory, name, fs::AtFlags::SYMLINK_NOFOLLOW)?;
        let target = Target::below(directory, Path::new(name)).map_err(path_error)?;
        match fs::FileType::from_raw_mode(stat.st_mode) {
            fs::FileType::Directory => fsync_tree(&target.directory().map_err(path_error)?)?,
            fs::FileType::RegularFile => open_single_link(target)?.sync_all()?,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unsafe backup staging entry",
                ));
            }
        }
    }
    fs::fsync(directory)?;
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
pub fn publish_staged_backup(_staging: &Path, _final_root: &Path) -> Result<(), PublishError> {
    Err(unsupported().into())
}

#[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "secure backup filesystem operation is unavailable",
    )
}
