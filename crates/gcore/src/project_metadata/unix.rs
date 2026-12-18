//! The guard's Unix opens, marker writes, flock attempt, recovery scan and stale-temp sweep.
//!
//! `.gobby` is opened with `O_NOFOLLOW`. Opens and marker mutations use the held directory
//! descriptor. Existing objects are classified with `fstat` before they are used.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{File, Permissions};
use std::io::{self, Read as _, Write as _};
use std::mem::MaybeUninit;
use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd, FromRawFd as _, IntoRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;
use std::ptr::NonNull;

use super::{ExistingMarker, Metadata, MetadataRefusal, classify_entries};

/// The admitted `.gobby` directory descriptor.
pub(super) type Dir = File;

const SIDECAR: &CStr = c".project.json.lock";
const GOBBY: &CStr = c".gobby";
const METADATA: &CStr = c"project.json";
const RECOVERY: &CStr = c".project-update-recovery";
const PENDING: &CStr = c"pending.json";
const TEMP_PREFIX: &[u8] = b".project.json.";
const TEMP_SUFFIX: &[u8] = b".tmp";

/// Opens `.gobby` without following a final symlink: `None` only when it does not exist.
pub(super) fn open_gobby(path: &Path) -> Result<Option<Dir>, MetadataRefusal> {
    let name = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| MetadataRefusal::Unreadable(io::ErrorKind::InvalidInput))?;
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
    let dir = match open_retrying(|| {
        // SAFETY: `name` is a NUL-terminated path that outlives the call.
        unsafe { libc::open(name.as_ptr(), flags | libc::O_CLOEXEC) }
    }) {
        Ok(fd) => File::from(fd),
        Err(error) => {
            return match error.raw_os_error() {
                Some(libc::ENOENT) => Ok(None),
                Some(libc::ELOOP | libc::ENOTDIR) => Err(MetadataRefusal::DirectoryInvalid),
                _ => Err(MetadataRefusal::Unreadable(error.kind())),
            };
        }
    };
    let meta = dir
        .metadata()
        .map_err(|error| MetadataRefusal::Unreadable(error.kind()))?;
    if !meta.is_dir() {
        return Err(MetadataRefusal::DirectoryInvalid);
    }
    Ok(Some(dir))
}

pub(super) fn create_or_open_gobby(checkout: &File) -> Result<Dir, MetadataRefusal> {
    let anchor = checkout.as_fd();
    // SAFETY: the checkout descriptor and static NUL-terminated component are live.
    if unsafe { libc::mkdirat(anchor.as_raw_fd(), GOBBY.as_ptr(), 0o755) } != 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::AlreadyExists {
            return Err(MetadataRefusal::Unreadable(error.kind()));
        }
    }
    let dir = open_writable_gobby_in(checkout)?;
    // Sync even on EEXIST, when another initializer might have just created the entry.
    checkout
        .sync_all()
        .map_err(|error| MetadataRefusal::Unreadable(error.kind()))?;
    Ok(dir)
}

pub(super) fn open_writable_gobby_in(checkout: &File) -> Result<Dir, MetadataRefusal> {
    let dir = open_gobby_in(checkout)?;
    require_private_writer(&dir).map_err(|error| MetadataRefusal::Unreadable(error.kind()))?;
    Ok(dir)
}

fn open_gobby_in(checkout: &File) -> Result<Dir, MetadataRefusal> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
    openat(checkout.as_fd(), GOBBY, flags, 0)
        .map(File::from)
        .map_err(|error| match error.raw_os_error() {
            Some(libc::ELOOP | libc::ENOTDIR) => MetadataRefusal::DirectoryInvalid,
            _ => MetadataRefusal::Unreadable(error.kind()),
        })
}

pub(super) fn is_current_gobby(checkout: &File, held: &Dir) -> Result<bool, MetadataRefusal> {
    let identity = |directory: &Dir| {
        directory
            .metadata()
            .map(|metadata| (metadata.dev(), metadata.ino()))
            .map_err(|error| MetadataRefusal::Unreadable(error.kind()))
    };
    let current = match open_gobby_in(checkout) {
        Ok(current) => current,
        Err(
            MetadataRefusal::Unreadable(io::ErrorKind::NotFound)
            | MetadataRefusal::DirectoryInvalid,
        ) => {
            return Ok(false);
        }
        Err(error) => return Err(error),
    };
    Ok(identity(held)? == identity(&current)?)
}

/// Opens or creates the sidecar and validates it before any mode change: a regular file of the
/// effective uid with one link. Its mode is then set to 0600, as Python's `os.fchmod` does.
pub(super) fn open_sidecar(dir: &Dir) -> Result<File, MetadataRefusal> {
    let flags = libc::O_RDWR | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let sidecar = openat(dir.as_fd(), SIDECAR, flags, 0o600)
        .map(File::from)
        .map_err(|_| MetadataRefusal::LockInvalid)?;
    let meta = sidecar
        .metadata()
        .map_err(|_| MetadataRefusal::LockInvalid)?;
    if !meta.is_file() || meta.uid() != effective_uid() || meta.nlink() != 1 {
        return Err(MetadataRefusal::LockInvalid);
    }
    if meta.mode() & 0o7777 != 0o600 {
        sidecar
            .set_permissions(Permissions::from_mode(0o600))
            .map_err(|_| MetadataRefusal::LockInvalid)?;
    }
    Ok(sidecar)
}

pub(super) fn is_current_sidecar(dir: &Dir, sidecar: &File) -> Result<bool, MetadataRefusal> {
    let held = fstat(sidecar.as_fd()).map_err(|_| MetadataRefusal::LockInvalid)?;
    let current = fstatat(dir.as_fd(), SIDECAR).map_err(|_| MetadataRefusal::LockInvalid)?;
    Ok(held.st_nlink == 1 && (held.st_dev, held.st_ino) == (current.st_dev, current.st_ino))
}

/// Unlocks the sidecar before its descriptor closes. A child forked before its exec holds a copy
/// of every open file description, so a flock released only by the close would stay held until
/// that child execs.
pub(super) fn release(sidecar: &File) {
    // SAFETY: `flock` reads only the descriptor, which `sidecar` owns and keeps open here. A
    // failed unlock leaves the close to release the lock, so it is ignored.
    let _ = unsafe { libc::flock(sidecar.as_raw_fd(), libc::LOCK_UN) };
}

/// Checks `.project-update-recovery` under the held lock: absent or an empty owner-only 0700
/// directory permits access; any entry is pending evidence; anything else is invalid.
pub(super) fn check_recovery(dir: &Dir) -> Result<(), MetadataRefusal> {
    let Some(recovery) = open_recovery_directory(dir)? else {
        return Ok(());
    };
    let mut stream = directory_stream(&recovery)?;
    let outcome = classify_entries(stream.by_ref());
    let closed = stream.close();
    outcome?;
    closed.map_err(|_| MetadataRefusal::RecoveryInvalid)
}

fn open_recovery_directory(dir: &Dir) -> Result<Option<Dir>, MetadataRefusal> {
    let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let recovery = match openat(dir.as_fd(), RECOVERY, flags, 0) {
        Ok(fd) => File::from(fd),
        Err(error) if error.raw_os_error() == Some(libc::ENOENT) => return Ok(None),
        Err(_) => return Err(MetadataRefusal::RecoveryInvalid),
    };
    let meta = recovery
        .metadata()
        .map_err(|_| MetadataRefusal::RecoveryInvalid)?;
    if !meta.is_dir() || meta.uid() != effective_uid() || meta.mode() & 0o7777 != 0o700 {
        return Err(MetadataRefusal::RecoveryInvalid);
    }
    Ok(Some(recovery))
}

fn directory_stream(dir: &Dir) -> Result<DirStream, MetadataRefusal> {
    dir.as_fd()
        .try_clone_to_owned()
        .and_then(DirStream::open)
        .map_err(|_| MetadataRefusal::RecoveryInvalid)
}

pub(super) struct RecoveryJournal {
    directory: Dir,
    record: File,
    bytes: Vec<u8>,
}

impl RecoveryJournal {
    pub(super) fn open(
        dir: &Dir,
        known_size: Option<usize>,
    ) -> Result<Option<Self>, MetadataRefusal> {
        let Some(directory) = open_recovery_directory(dir)? else {
            return Ok(None);
        };
        require_private_writer(&directory).map_err(recovery_io)?;
        let mut stream = directory_stream(&directory)?;
        let mut pending = false;
        for name in stream.by_ref() {
            match name
                .map_err(|_| MetadataRefusal::RecoveryInvalid)?
                .as_bytes()
            {
                b"." | b".." => (),
                b"pending.json" => pending = true,
                _ => return Err(MetadataRefusal::RecoveryInvalid),
            }
        }
        stream
            .close()
            .map_err(|_| MetadataRefusal::RecoveryInvalid)?;
        if !pending {
            return Ok(None);
        }
        let (record, bytes) = read_recovery_file(&directory, PENDING, known_size)?
            .ok_or(MetadataRefusal::RecoveryInvalid)?;
        Ok(Some(Self {
            directory,
            record,
            bytes,
        }))
    }

    pub(super) fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub(super) fn finish(
        &self,
        dir: &Dir,
        predecessor: Option<&[u8]>,
        candidate: &[u8],
        committed: bool,
    ) -> Result<(), MetadataRefusal> {
        self.require_current(dir)?;
        let largest_revision = predecessor.map_or(0, <[u8]>::len).max(candidate.len());
        let marker = read_recovery_file(dir, METADATA, Some(largest_revision))?;
        let current = marker.as_ref().map(|(_, bytes)| bytes.as_slice());
        if current != predecessor && current != Some(candidate) {
            return Err(MetadataRefusal::RecoveryInvalid);
        }
        if let Some((marker, _)) = &marker
            && marker.metadata().map_err(recovery_io)?.nlink() != 1
        {
            sweep(dir.as_fd(), marker, || dir.sync_all())?;
        }
        let desired = if committed {
            Some(candidate)
        } else {
            predecessor
        };
        if current == desired {
            if let Some((marker, _)) = marker {
                marker.sync_all().map_err(recovery_io)?;
            }
            dir.sync_all().map_err(recovery_io)?;
        } else if let Some(bytes) = desired {
            let existing = if current.is_some() {
                ExistingMarker::Replace
            } else {
                ExistingMarker::Keep
            };
            if !store_metadata_bytes(dir, bytes, existing).map_err(recovery_io)? {
                return Err(MetadataRefusal::RecoveryInvalid);
            }
        } else {
            remove_metadata(dir).map_err(recovery_io)?;
        }
        self.require_current(dir)?;
        unlink(&self.directory, PENDING).map_err(recovery_io)?;
        self.directory.sync_all().map_err(recovery_io)
    }

    fn require_current(&self, dir: &Dir) -> Result<(), MetadataRefusal> {
        let current =
            Self::open(dir, Some(self.bytes.len()))?.ok_or(MetadataRefusal::RecoveryInvalid)?;
        if !same_inode(&self.directory, &current.directory)?
            || !same_inode(&self.record, &current.record)?
            || self.bytes != current.bytes
        {
            return Err(MetadataRefusal::RecoveryInvalid);
        }
        Ok(())
    }
}

fn same_inode(a: &File, b: &File) -> Result<bool, MetadataRefusal> {
    let a = a.metadata().map_err(recovery_io)?;
    let b = b.metadata().map_err(recovery_io)?;
    Ok((a.dev(), a.ino()) == (b.dev(), b.ino()))
}

fn read_recovery_file(
    dir: &Dir,
    name: &CStr,
    known_size: Option<usize>,
) -> Result<Option<(File, Vec<u8>)>, MetadataRefusal> {
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let file = match openat(dir.as_fd(), name, flags, 0) {
        Ok(fd) => File::from(fd),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(recovery_io(error)),
    };
    let meta = file.metadata().map_err(recovery_io)?;
    if !meta.is_file()
        || meta.uid() != effective_uid()
        || meta.mode() & 0o022 != 0
        || (name == PENDING && (meta.nlink() != 1 || meta.mode() & 0o7777 != 0o600))
    {
        return Err(MetadataRefusal::RecoveryInvalid);
    }
    #[cfg(target_os = "macos")]
    require_no_acl(file.as_fd()).map_err(recovery_io)?;
    let mut bytes = Vec::new();
    if let Some(known_size) = known_size {
        // One extra byte distinguishes the known revision from a longer file with the same prefix.
        (&file)
            .take((known_size as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(recovery_io)?;
        if bytes.len() > known_size {
            return Err(MetadataRefusal::RecoveryInvalid);
        }
    } else {
        // The writer can journal both complete revisions. Accept their full encoded size.
        (&file).read_to_end(&mut bytes).map_err(recovery_io)?;
    }
    Ok(Some((file, bytes)))
}

fn recovery_io(_: io::Error) -> MetadataRefusal {
    MetadataRefusal::RecoveryInvalid
}

/// Opens project.json relative to the held directory without following a final symlink or
/// waiting on a FIFO, classifies the open object, sweeps a stale marker temp link when it is
/// multiply linked, and reads it. `None` when it does not exist.
pub(super) fn read_metadata(dir: &Dir) -> Result<Option<Vec<u8>>, MetadataRefusal> {
    open_metadata(dir)?
        .map(|mut file| {
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .map_err(|error| MetadataRefusal::Unreadable(error.kind()))?;
            Ok(bytes)
        })
        .transpose()
}

pub(super) fn read_metadata_bounded(
    dir: &Dir,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>, MetadataRefusal> {
    let Some(file) = open_metadata(dir)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| MetadataRefusal::Unreadable(error.kind()))?;
    if bytes.len() as u64 > max_bytes {
        return Err(MetadataRefusal::Unreadable(io::ErrorKind::InvalidData));
    }
    Ok(Some(bytes))
}

fn open_metadata(dir: &Dir) -> Result<Option<File>, MetadataRefusal> {
    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let file = match openat(dir.as_fd(), METADATA, flags, 0) {
        Ok(fd) => File::from(fd),
        Err(error) => {
            return match error.raw_os_error() {
                Some(libc::ENOENT) => Ok(None),
                Some(libc::ELOOP) => Err(MetadataRefusal::MetadataInvalid),
                _ => Err(MetadataRefusal::Unreadable(error.kind())),
            };
        }
    };
    let meta = file
        .metadata()
        .map_err(|error| MetadataRefusal::Unreadable(error.kind()))?;
    if !meta.is_file() {
        return Err(MetadataRefusal::MetadataInvalid);
    }
    if meta.nlink() != 1 {
        sweep(dir.as_fd(), &file, || dir.sync_all())?;
    }
    Ok(Some(file))
}

pub(super) fn store_metadata(
    dir: &Dir,
    marker: &Metadata,
    existing: ExistingMarker,
) -> io::Result<bool> {
    let mut bytes = serde_json::to_vec_pretty(marker).map_err(io::Error::other)?;
    bytes.push(b'\n');
    store_metadata_bytes(dir, &bytes, existing)
}

fn store_metadata_bytes(dir: &Dir, bytes: &[u8], existing: ExistingMarker) -> io::Result<bool> {
    store_metadata_bytes_with_mode(dir, bytes, existing, 0o600)
}

pub(super) fn replace_preserving_mode(
    dir: &Dir,
    marker: &Metadata,
    max_bytes: u64,
) -> io::Result<()> {
    let mut bytes = serde_json::to_vec_pretty(marker).map_err(io::Error::other)?;
    bytes.push(b'\n');
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "serialized project marker exceeds the replacement byte limit",
        ));
    }

    let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK;
    let mode = match openat(dir.as_fd(), METADATA, flags, 0) {
        Ok(file) => {
            let metadata = File::from(file).metadata()?;
            if !metadata.is_file() || metadata.nlink() != 1 || metadata.uid() != effective_uid() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "unsafe marker",
                ));
            }
            metadata.mode() & 0o777
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0o600,
        Err(error) => return Err(error),
    };
    store_metadata_bytes_with_mode(dir, &bytes, ExistingMarker::Replace, mode).map(|_| ())
}

fn store_metadata_bytes_with_mode(
    dir: &Dir,
    bytes: &[u8],
    existing: ExistingMarker,
    mode: u32,
) -> io::Result<bool> {
    require_private_writer(dir)?;
    let name = CString::new(format!(".project.json.{}.tmp", uuid::Uuid::new_v4()))
        .map_err(io::Error::other)?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW;
    let mut staged = File::from(openat(dir.as_fd(), &name, flags, 0o600)?);
    let install = (|| {
        staged.write_all(bytes)?;
        staged.set_permissions(Permissions::from_mode(mode))?;
        staged.sync_all()?;
        install_metadata(dir, &name, existing)
    })();

    // After linking, keep the staging name until the published name is durable. A crash
    // before cleanup leaves the same two names that `read_metadata` already knows how to sweep.
    if matches!(install, Ok(true)) {
        dir.sync_all()?;
        if matches!(existing, ExistingMarker::Replace) {
            return Ok(true);
        }
    }
    let cleanup = unlink(dir, &name);
    let installed = install?;
    cleanup?;
    if installed {
        dir.sync_all()?;
    }
    Ok(installed)
}

#[cfg(test)]
#[test]
fn private_file_replaces_any_entry_owner_only_and_raw_reads_are_bounded() {
    use std::fs;
    use std::os::unix::fs::DirBuilderExt as _;

    let checkout = tempfile::tempdir().unwrap();
    let gobby_dir = checkout.path().join(".gobby");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&gobby_dir)
        .unwrap();
    fs::write(gobby_dir.join("project.json"), b"{not json").unwrap();
    let guard = super::lock(checkout.path(), super::MAX_LOCK_WAIT).unwrap();

    assert_eq!(
        guard.read_raw_bounded(64).unwrap().as_deref(),
        Some(&b"{not json"[..])
    );
    assert!(matches!(
        guard.read_raw_bounded(3),
        Err(MetadataRefusal::Unreadable(io::ErrorKind::InvalidData))
    ));

    // A permissive existing file that is also linked from outside the directory.
    let outside = checkout.path().join("outside");
    fs::write(&outside, b"outside").unwrap();
    fs::set_permissions(&outside, Permissions::from_mode(0o644)).unwrap();
    let backup = gobby_dir.join("project.json.bak");
    fs::hard_link(&outside, &backup).unwrap();
    guard
        .replace_private_file("project.json.bak", b"{not json")
        .unwrap();
    assert_eq!(fs::read(&backup).unwrap(), b"{not json");
    assert_eq!(fs::metadata(&backup).unwrap().mode() & 0o777, 0o600);
    assert_eq!(fs::read(&outside).unwrap(), b"outside");
    assert_eq!(fs::metadata(&outside).unwrap().mode() & 0o777, 0o644);

    // A symlink entry is replaced, never followed.
    fs::remove_file(&backup).unwrap();
    std::os::unix::fs::symlink(&outside, &backup).unwrap();
    guard
        .replace_private_file("project.json.bak", b"again")
        .unwrap();
    assert!(!fs::symlink_metadata(&backup).unwrap().is_symlink());
    assert_eq!(fs::read(&backup).unwrap(), b"again");
    assert_eq!(fs::read(&outside).unwrap(), b"outside");

    for name in ["", ".", "..", "a/b", "project.json"] {
        assert_eq!(
            guard.replace_private_file(name, b"x").unwrap_err().kind(),
            io::ErrorKind::InvalidInput,
            "{name:?}"
        );
    }
    assert_eq!(
        fs::read(gobby_dir.join("project.json")).unwrap(),
        b"{not json"
    );
    let staged: Vec<_> = fs::read_dir(&gobby_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(staged.is_empty(), "no staged file is left: {staged:?}");
}

#[cfg(test)]
#[test]
fn mode_preserving_replacement_keeps_current_mode_and_private_defaults() {
    use std::fs;
    use std::os::unix::fs::DirBuilderExt as _;

    let checkout = tempfile::tempdir().unwrap();
    let gobby_dir = checkout.path().join(".gobby");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&gobby_dir)
        .unwrap();
    let guard = super::lock(checkout.path(), super::MAX_LOCK_WAIT).unwrap();
    let path = guard.metadata_path();
    let marker = Metadata::new();
    let mode = || fs::metadata(path).unwrap().mode() & 0o777;

    guard.replace_preserving_mode(&marker, u64::MAX).unwrap();
    assert_eq!(mode(), 0o600);
    fs::set_permissions(path, Permissions::from_mode(0o640)).unwrap();
    guard.replace_preserving_mode(&marker, u64::MAX).unwrap();
    assert_eq!(mode(), 0o640);

    let prior = fs::read(path).unwrap();
    let inode = fs::metadata(path).unwrap().ino();
    let mut replacement = Metadata::new();
    replacement.insert(
        "verification".to_owned(),
        serde_json::json!({"lint": "cargo clippy"}),
    );
    let budget_without_newline = serde_json::to_vec_pretty(&replacement).unwrap().len() as u64;
    assert_eq!(
        guard
            .replace_preserving_mode(&replacement, budget_without_newline)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(fs::read(path).unwrap(), prior);
    assert_eq!(fs::metadata(path).unwrap().ino(), inode);
    assert_eq!(mode(), 0o640);
    let exact_budget = budget_without_newline + 1;
    guard
        .replace_preserving_mode(&replacement, exact_budget)
        .unwrap();
    assert_eq!(guard.read_bounded(exact_budget).unwrap(), Some(replacement));

    guard.replace(&marker).unwrap();
    assert_eq!(mode(), 0o600);

    let length = fs::metadata(path).unwrap().len();
    assert_eq!(
        guard.read_bounded(length - 1).unwrap_err(),
        MetadataRefusal::Unreadable(io::ErrorKind::InvalidData)
    );
    assert_eq!(guard.read_bounded(length).unwrap(), Some(marker.clone()));
    assert_eq!(guard.read().unwrap(), Some(marker));
}

fn install_metadata(dir: &Dir, staged: &CStr, existing: ExistingMarker) -> io::Result<bool> {
    let fd = dir.as_raw_fd();
    // SAFETY: Both names are NUL-terminated single components on the open directory fd.
    let result = unsafe {
        match existing {
            ExistingMarker::Keep => libc::linkat(fd, staged.as_ptr(), fd, METADATA.as_ptr(), 0),
            ExistingMarker::Replace => libc::renameat(fd, staged.as_ptr(), fd, METADATA.as_ptr()),
        }
    };
    if result == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if matches!(existing, ExistingMarker::Keep) && error.kind() == io::ErrorKind::AlreadyExists {
        Ok(false)
    } else {
        Err(error)
    }
}

pub(super) fn remove_metadata(dir: &Dir) -> io::Result<()> {
    require_private_writer(dir)?;
    unlink(dir, METADATA)?;
    dir.sync_all()
}

/// Publishes `bytes` as a fresh owner-only file named `name` in the held directory: staged
/// under a name the marker sweep never claims, then renamed over any existing entry, so an
/// earlier file's mode, links or symlink target never receive the bytes.
pub(super) fn replace_private_file(dir: &Dir, name: &str, bytes: &[u8]) -> io::Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.as_bytes() == METADATA.to_bytes()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a private metadata file needs a single component other than the marker",
        ));
    }
    let target = CString::new(name).map_err(io::Error::other)?;
    require_private_writer(dir)?;
    let staged = CString::new(format!(".project-private.{}.tmp", uuid::Uuid::new_v4()))
        .map_err(io::Error::other)?;
    let flags = libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW;
    let mut file = File::from(openat(dir.as_fd(), &staged, flags, 0o600)?);
    let install = (|| {
        file.write_all(bytes)?;
        file.set_permissions(Permissions::from_mode(0o600))?;
        file.sync_all()?;
        let fd = dir.as_raw_fd();
        // SAFETY: Both names are NUL-terminated single components on the open directory fd.
        if unsafe { libc::renameat(fd, staged.as_ptr(), fd, target.as_ptr()) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    })();
    match install {
        Ok(()) => dir.sync_all(),
        Err(error) => {
            // The staged name is private and unclaimed; the install error is what matters.
            unlink(dir, &staged).ok();
            Err(error)
        }
    }
}

/// Verify authority over the held directory entries before using pathname operations on them.
fn require_private_writer(dir: &Dir) -> io::Result<()> {
    let metadata = dir.metadata()?;
    if metadata.uid() != effective_uid() || metadata.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "project metadata writes require a directory writable only by its owner",
        ));
    }
    #[cfg(target_os = "macos")]
    require_no_acl(dir.as_fd())?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn require_no_acl(dir: BorrowedFd<'_>) -> io::Result<()> {
    unsafe extern "C" {
        fn acl_get_fd(fd: libc::c_int) -> *mut libc::c_void;
        fn acl_free(acl: *mut libc::c_void) -> libc::c_int;
    }

    // SAFETY: the borrowed descriptor stays open for the duration of the call.
    let acl = unsafe { acl_get_fd(dir.as_raw_fd()) };
    if acl.is_null() {
        let error = io::Error::last_os_error();
        // Darwin reports ENOENT when the open object has no extended ACL.
        return if error.raw_os_error() == Some(libc::ENOENT) {
            Ok(())
        } else {
            Err(error)
        };
    }
    // SAFETY: acl_get_fd returned an owned ACL, which this call releases exactly once.
    unsafe { acl_free(acl) };
    Err(io::Error::new(
        io::ErrorKind::PermissionDenied,
        "project metadata writes require a directory without an extended ACL",
    ))
}

fn unlink(dir: &Dir, name: &CStr) -> io::Result<()> {
    // SAFETY: `dir` is open and `name` is a NUL-terminated component relative to it.
    if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Removes `.project.json.*.tmp` links to the open project.json `metadata` from the held
/// `.gobby` directory `dir`, after `sync_dir` makes the surviving entry durable, and succeeds
/// only if project.json is then singly linked.
pub(super) fn sweep(
    dir: BorrowedFd<'_>,
    metadata: &File,
    sync_dir: impl FnOnce() -> io::Result<()>,
) -> Result<(), MetadataRefusal> {
    let invalid = |_: io::Error| MetadataRefusal::MetadataInvalid;
    let target = fstat(metadata.as_fd()).map_err(invalid)?;
    // A fresh descriptor per sweep, so no stream shares another's directory offset.
    let listing = openat(dir, c".", libc::O_RDONLY | libc::O_DIRECTORY, 0).map_err(invalid)?;
    let mut stream = DirStream::open(listing).map_err(invalid)?;
    let mut matching = Vec::new();
    let scanned = stream.by_ref().try_for_each(|entry| {
        let name = entry?;
        if !is_marker_temp(&name) {
            return Ok(());
        }
        let name = CString::new(name.as_bytes()).map_err(io::Error::other)?;
        match fstatat(dir, &name) {
            Ok(found) => {
                let regular = found.st_mode & libc::S_IFMT == libc::S_IFREG;
                if regular && found.st_dev == target.st_dev && found.st_ino == target.st_ino {
                    matching.push(name);
                }
                Ok(())
            }
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => Ok(()),
            Err(error) => Err(error),
        }
    });
    let closed = stream.close();
    scanned.map_err(invalid)?;
    closed.map_err(invalid)?;

    if !matching.is_empty() {
        sync_dir().map_err(invalid)?;
        for name in &matching {
            // SAFETY: `dir` is an open directory descriptor and `name` a NUL-terminated name.
            if unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ENOENT) {
                    return Err(MetadataRefusal::MetadataInvalid);
                }
            }
        }
    }
    if fstat(metadata.as_fd()).map_err(invalid)?.st_nlink != 1 {
        return Err(MetadataRefusal::MetadataInvalid);
    }
    Ok(())
}

/// `.project.json.<random>.tmp`, the `tempfile.mkstemp` name Python's marker publication uses.
fn is_marker_temp(name: &OsStr) -> bool {
    let bytes = name.as_bytes();
    bytes.len() > TEMP_PREFIX.len() + TEMP_SUFFIX.len()
        && bytes.starts_with(TEMP_PREFIX)
        && bytes.ends_with(TEMP_SUFFIX)
}

fn effective_uid() -> libc::uid_t {
    // SAFETY: `geteuid` takes no arguments and cannot fail.
    unsafe { libc::geteuid() }
}

/// Runs an open call until it returns a descriptor or fails with anything but `EINTR`.
fn open_retrying(mut open: impl FnMut() -> libc::c_int) -> io::Result<OwnedFd> {
    loop {
        let fd = open();
        if fd >= 0 {
            // SAFETY: `fd` was just returned open by the call and nothing else owns it.
            return Ok(unsafe { OwnedFd::from_raw_fd(fd) });
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// `openat(dir, name, flags | O_CLOEXEC, mode)`, retried on `EINTR`.
fn openat(
    dir: BorrowedFd<'_>,
    name: &CStr,
    flags: libc::c_int,
    mode: libc::c_uint,
) -> io::Result<OwnedFd> {
    open_retrying(|| {
        // SAFETY: `dir` is an open descriptor and `name` a NUL-terminated name, both alive here.
        unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_CLOEXEC,
                mode,
            )
        }
    })
}

fn fstat(fd: BorrowedFd<'_>) -> io::Result<libc::stat> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fd` is open and `stat` is writable storage for one `stat` structure.
    if unsafe { libc::fstat(fd.as_raw_fd(), stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful `fstat` filled the structure.
    Ok(unsafe { stat.assume_init() })
}

/// `fstatat(dir, name, AT_SYMLINK_NOFOLLOW)`.
fn fstatat(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<libc::stat> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `dir` is open, `name` is NUL-terminated and `stat` is writable storage.
    let status = unsafe {
        libc::fstatat(
            dir.as_raw_fd(),
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful `fstatat` filled the structure.
    Ok(unsafe { stat.assume_init() })
}

/// A `readdir` stream over a directory descriptor it owns, closed by [`DirStream::close`].
struct DirStream {
    dir: NonNull<libc::DIR>,
    done: bool,
}

impl DirStream {
    /// `fdopendir` on `fd`, which the stream then owns.
    fn open(fd: OwnedFd) -> io::Result<Self> {
        let raw = fd.into_raw_fd();
        // SAFETY: `raw` is an open directory descriptor; on success the stream owns it.
        let dir = unsafe { libc::fdopendir(raw) };
        match NonNull::new(dir) {
            Some(dir) => Ok(Self { dir, done: false }),
            None => {
                let error = io::Error::last_os_error();
                // SAFETY: `fdopendir` failed, so `raw` is still ours to close.
                drop(unsafe { OwnedFd::from_raw_fd(raw) });
                Err(error)
            }
        }
    }

    /// `closedir`, reporting its error.
    fn close(self) -> io::Result<()> {
        let dir = self.dir;
        std::mem::forget(self);
        // SAFETY: `dir` is an open stream that nothing uses after this call.
        if unsafe { libc::closedir(dir.as_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Iterator for DirStream {
    type Item = io::Result<OsString>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        set_errno(0);
        // SAFETY: `self.dir` is an open stream used by this thread only.
        let entry = unsafe { libc::readdir(self.dir.as_ptr()) };
        if entry.is_null() {
            self.done = true;
            let error = io::Error::last_os_error();
            return match error.raw_os_error() {
                Some(0) | None => None,
                Some(_) => Some(Err(error)),
            };
        }
        // SAFETY: a non-null `readdir` result points at an entry whose `d_name` is
        // NUL-terminated and valid until the next call on this stream.
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        Some(Ok(OsStr::from_bytes(name.to_bytes()).to_os_string()))
    }
}

impl Drop for DirStream {
    fn drop(&mut self) {
        // SAFETY: `self.dir` is an open stream; `close` forgets the stream instead of dropping.
        unsafe { libc::closedir(self.dir.as_ptr()) };
    }
}

/// Sets this thread's `errno`, so a null `readdir` result can be told apart from an error.
fn set_errno(value: libc::c_int) {
    // SAFETY: the errno location is this thread's own, valid for the thread's lifetime.
    unsafe { *errno_location() = value };
}

#[cfg(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "dragonfly"
))]
unsafe fn errno_location() -> *mut libc::c_int {
    // SAFETY: `__error` takes no arguments and returns this thread's errno location.
    unsafe { libc::__error() }
}

#[cfg(any(target_os = "linux", target_os = "redox", target_os = "fuchsia"))]
unsafe fn errno_location() -> *mut libc::c_int {
    // SAFETY: `__errno_location` takes no arguments and returns this thread's errno location.
    unsafe { libc::__errno_location() }
}

#[cfg(any(target_os = "android", target_os = "netbsd", target_os = "openbsd"))]
unsafe fn errno_location() -> *mut libc::c_int {
    // SAFETY: `__errno` takes no arguments and returns this thread's errno location.
    unsafe { libc::__errno() }
}
