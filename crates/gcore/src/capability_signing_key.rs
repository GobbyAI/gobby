//! The daemon's capability signing key: its reader and its one-time creation.
//!
//! Agent capability tokens are signed with the 32-byte key at
//! `<gobby home>/capability_signing_key`. The reader never creates that file. It
//! opens the leaf without following a symlink and accepts only a regular file owned
//! by the process uid, with no group or other mode bits, holding exactly 32 bytes.
//! Every call reads the file again, so a rotated or removed key takes effect on the
//! next verification. [`ensure_capability_signing_key`] creates an absent key and
//! never replaces an existing one.

use std::path::{Component, Path, PathBuf};

/// File name of the signing key inside Gobby home.
pub const CAPABILITY_SIGNING_KEY_FILENAME: &str = "capability_signing_key";

/// Exact length of a valid signing key, in bytes.
pub const CAPABILITY_SIGNING_KEY_LEN: usize = 32;

/// The owner-only directory inside Gobby home where a new key is staged.
#[cfg(unix)]
const STAGING_DIRECTORY: &std::ffi::CStr = c".capability_signing_key-staging";

/// A signing key read from a file that passed every check.
///
/// Its `Debug` form is redacted so the key bytes never reach a log.
pub struct CapabilitySigningKey([u8; CAPABILITY_SIGNING_KEY_LEN]);

impl CapabilitySigningKey {
    /// The raw key bytes, for computing a token MAC.
    pub fn as_bytes(&self) -> &[u8; CAPABILITY_SIGNING_KEY_LEN] {
        &self.0
    }
}

impl std::fmt::Debug for CapabilitySigningKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CapabilitySigningKey(..)")
    }
}

/// The key file is missing, unsafe or damaged, so no token can be verified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SigningKeyUnavailable;

impl SigningKeyUnavailable {
    /// The refusal code tokens report when the key cannot be read.
    pub const CODE: &'static str = "signing_key_unavailable";
}

impl std::fmt::Display for SigningKeyUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(Self::CODE)
    }
}

impl std::error::Error for SigningKeyUnavailable {}

/// Path of the signing key inside `gobby_home`.
pub fn capability_signing_key_path(gobby_home: &Path) -> PathBuf {
    gobby_home.join(CAPABILITY_SIGNING_KEY_FILENAME)
}

/// Read the signing key under `gobby_home`, checking the file on every call.
pub fn read_capability_signing_key(
    gobby_home: &Path,
) -> Result<CapabilitySigningKey, SigningKeyUnavailable> {
    #[cfg(unix)]
    {
        // SAFETY: `getuid` takes no arguments, touches no memory and cannot fail.
        let owner_uid = unsafe { libc::getuid() };
        read_key_file(&capability_signing_key_path(gobby_home), owner_uid)
    }
    #[cfg(not(unix))]
    {
        let _ = gobby_home;
        Err(SigningKeyUnavailable)
    }
}

/// Create the signing key under `gobby_home` when it is absent, then read it.
///
/// Anything already at the key path is left as it is, so an unsafe or damaged key is
/// refused instead of silently rotating live credentials. Concurrent creators all
/// return the one published key. `gobby_home` itself is never created, and no key is
/// created in a home that another user owns, that group or other can write to, or that
/// another user could move. A `gobby_home` that is relative or contains `..` is refused even
/// when it holds a key.
pub fn ensure_capability_signing_key(
    gobby_home: &Path,
) -> Result<CapabilitySigningKey, SigningKeyUnavailable> {
    ensure_capability_signing_key_with(gobby_home, || {})
}

/// [`ensure_capability_signing_key`], calling `after_check` once the staging directory is
/// checked and before anything is created in it.
fn ensure_capability_signing_key_with(
    gobby_home: &Path,
    after_check: impl FnOnce(),
) -> Result<CapabilitySigningKey, SigningKeyUnavailable> {
    // The sandbox policy removes `..` before it resolves symlinks and leaves a relative path
    // relative, so it could deny another directory than the one the key is in.
    if !gobby_home.is_absolute()
        || gobby_home
            .components()
            .any(|part| part == Component::ParentDir)
    {
        return Err(SigningKeyUnavailable);
    }
    #[cfg(unix)]
    {
        // A dangling symlink counts as present, and a failed lookup is not an absent key.
        match std::fs::symlink_metadata(capability_signing_key_path(gobby_home)) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                publish_new_key(gobby_home, after_check).map_err(|_| SigningKeyUnavailable)?;
            }
            Err(_) => return Err(SigningKeyUnavailable),
        }
    }
    #[cfg(not(unix))]
    let _ = after_check;
    read_capability_signing_key(gobby_home)
}

/// Publish a complete random key, keeping one that a concurrent creator published first.
///
/// The bytes are staged in the owner-only staging directory, which agent sandboxes
/// deny like the key itself, and hard-linked into place. The key path therefore never
/// holds a partial key, and the link never replaces an existing file. Every step after
/// the checks is relative to the two directories that were checked.
#[cfg(unix)]
fn publish_new_key(gobby_home: &Path, after_check: impl FnOnce()) -> std::io::Result<()> {
    use std::os::fd::AsRawFd as _;

    use crate::files_home::sys;

    let home = open_home(gobby_home)?;
    let staging = open_staging_directory(&home)?;
    after_check();
    let staged = sys::temp_name(CAPABILITY_SIGNING_KEY_FILENAME)?;
    let file = sys::open_at(staging.as_raw_fd(), &staged, sys::TEMP_FLAGS, 0o600)?;
    let published = still_in_place(gobby_home, &home, &staging)
        .and_then(|()| write_and_link_key(file.into(), &staging, &staged, &home));
    // The staged name is a second link to the key, so it goes on every outcome.
    let removed = sys::unlink_at(staging.as_raw_fd(), &staged, 0);
    published?;
    removed?;
    sys::sync_directory(&home)
}

/// Open Gobby home; refuse another owner, a mode that lets others replace its entries, or a
/// place from which others could move it.
#[cfg(unix)]
fn open_home(gobby_home: &Path) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::unix::ffi::OsStrExt as _;

    use crate::files_home::sys;

    // SAFETY: `getuid` takes no arguments, touches no memory and cannot fail.
    refuse_movable(gobby_home, unsafe { libc::getuid() })?;
    let home = sys::open_at(
        libc::AT_FDCWD,
        &sys::c_name(gobby_home.as_os_str().as_bytes())?,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        0,
    )?;
    refuse_shared(&home, 0o022)?;
    Ok(home)
}

/// Refuse an absolute path that a user other than root and `uid` could make name something
/// else.
///
/// Every step from `/` down is checked before the next is resolved through it, and a
/// symlink's target is checked the same way, so a checked step stays what it was.
#[cfg(unix)]
fn refuse_movable(path: &Path, uid: libc::uid_t) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;

    use crate::files_home::{check_ancestor, sys};

    let mut step = PathBuf::new();
    for component in path.components() {
        step.push(component);
        let name = sys::c_name(step.as_os_str().as_bytes())?;
        let mut status = sys::stat_at(libc::AT_FDCWD, &name)?;
        let is_symlink = status.st_mode & libc::S_IFMT == libc::S_IFLNK;
        if is_symlink {
            // A symlink's own mode lets nobody change it; its owner and its directory do.
            status.st_mode &= !0o022;
        }
        check_ancestor(&status, uid).map_err(|_| std::io::ErrorKind::PermissionDenied)?;
        if is_symlink {
            let directory = step.parent().unwrap_or(&step);
            refuse_movable(&directory.join(std::fs::read_link(&step)?), uid)?;
        }
    }
    Ok(())
}

/// Create or reuse the staging directory; refuse a symlink, a shared mode or another
/// owner.
#[cfg(unix)]
fn open_staging_directory(home: &std::os::fd::OwnedFd) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::PermissionsExt as _;

    use crate::files_home::sys;

    let home = home.as_raw_fd();
    match sys::mkdir_at(home, STAGING_DIRECTORY) {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return Err(error),
        _ => {}
    }
    // A restrictive umask can take owner bits from the directory, and one left without them
    // would refuse every later call. It gets them back, or is removed when it cannot be opened.
    let staging = sys::open_at(home, STAGING_DIRECTORY, sys::DIRECTORY_FLAGS, 0);
    if matches!(&staging, Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied) {
        let _ = sys::unlink_at(home, STAGING_DIRECTORY, libc::AT_REMOVEDIR);
    }
    let staging = staging?;
    refuse_shared(&staging, 0o077)?;
    let staging = std::fs::File::from(staging);
    staging.set_permissions(std::fs::Permissions::from_mode(0o700))?;
    Ok(staging.into())
}

/// Refuse a directory that another user owns or that has any of the `shared` mode bits.
#[cfg(unix)]
fn refuse_shared(directory: &std::os::fd::OwnedFd, shared: libc::mode_t) -> std::io::Result<()> {
    use std::os::fd::AsFd as _;

    let status = crate::files_home::sys::fstat(directory.as_fd())?;
    // SAFETY: `getuid` takes no arguments, touches no memory and cannot fail.
    let owner_uid = unsafe { libc::getuid() };
    if status.st_mode & shared != 0 || status.st_uid != owner_uid {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

/// Refuse when either checked directory is no longer the one at its path, so key bytes are
/// never written outside the paths that agent sandboxes deny.
#[cfg(unix)]
fn still_in_place(
    gobby_home: &Path,
    home: &std::os::fd::OwnedFd,
    staging: &std::os::fd::OwnedFd,
) -> std::io::Result<()> {
    use std::os::fd::{AsFd as _, AsRawFd as _};

    use crate::files_home::sys::{fstat, identity, stat_at};

    let home_now = open_home(gobby_home)?;
    let staging_now = stat_at(home.as_raw_fd(), STAGING_DIRECTORY)?;
    if identity(&fstat(home_now.as_fd())?) != identity(&fstat(home.as_fd())?)
        || identity(&staging_now) != identity(&fstat(staging.as_fd())?)
    {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

/// Write random key bytes to the staged `file` and link it to the key's name in `home`.
#[cfg(unix)]
fn write_and_link_key(
    mut file: std::fs::File,
    staging: &std::os::fd::OwnedFd,
    staged: &std::ffi::CStr,
    home: &std::os::fd::OwnedFd,
) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    use crate::files_home::sys;

    // The umask can take owner bits from the mode the file was created with, and a key that
    // its owner cannot read would refuse every later call.
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    if file.metadata()?.mode() & 0o7777 != 0o600 {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    let mut bytes = [0_u8; CAPABILITY_SIGNING_KEY_LEN];
    openssl::rand::rand_bytes(&mut bytes)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    let key = sys::c_name(CAPABILITY_SIGNING_KEY_FILENAME.as_bytes())?;
    match sys::link_at(staging.as_raw_fd(), staged, home.as_raw_fd(), &key) {
        Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => Err(error),
        _ => Ok(()),
    }
}

/// Read and check the key file at `path`, which must be owned by `owner_uid`.
///
/// The leaf is opened `O_NOFOLLOW | O_NONBLOCK`, so a symlink is refused and a FIFO
/// never blocks the open. Every check runs on the opened descriptor, so the bytes
/// returned come from the same inode that was checked.
#[cfg(unix)]
pub(crate) fn read_key_file(
    path: &Path,
    owner_uid: u32,
) -> Result<CapabilitySigningKey, SigningKeyUnavailable> {
    use std::io::Read as _;
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|_| SigningKeyUnavailable)?;
    let metadata = file.metadata().map_err(|_| SigningKeyUnavailable)?;
    if !metadata.file_type().is_file()
        || metadata.mode() & 0o077 != 0
        || metadata.uid() != owner_uid
    {
        return Err(SigningKeyUnavailable);
    }
    // Reading one byte past the key length tells a long file from an exact one.
    let mut bytes = Vec::with_capacity(CAPABILITY_SIGNING_KEY_LEN + 1);
    file.take(CAPABILITY_SIGNING_KEY_LEN as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| SigningKeyUnavailable)?;
    let key: [u8; CAPABILITY_SIGNING_KEY_LEN] = bytes
        .as_slice()
        .try_into()
        .map_err(|_| SigningKeyUnavailable)?;
    Ok(CapabilitySigningKey(key))
}

#[cfg(all(test, unix))]
#[path = "capability_signing_key/tests.rs"]
mod tests;
