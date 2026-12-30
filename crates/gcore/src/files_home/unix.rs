//! The Unix implementation of [`FilesHome`]: every descendant is reached by `openat` below a
//! held descriptor, and every name-based check is backed by a (dev, ino) comparison.

use std::ffi::{CStr, CString};
use std::fs::{File, Permissions};
use std::io::{self, ErrorKind, Read, Write};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::os::fd::{AsFd as _, AsRawFd as _, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{FileExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

use uuid::Uuid;

use super::sys::{self, DIRECTORY_FLAGS, TEMP_FLAGS};
use super::{
    Admitted, Cancel, CaptureStep, DirectoryPage, Durability, FilesHome, FilesHomeError, Hooks,
    Identity, Published, RelName, RelPath, Unlinked, Untrusted,
};

pub(super) mod held;
mod tree;

/// The size of one streamed read or write.
const CHUNK: usize = 64 * 1024;

/// A path and the (dev, ino) it named when it was held.
#[derive(Debug)]
pub(super) struct Anchor {
    pub(super) path: CString,
    pub(super) identity: Identity,
}

/// What `hold` keeps: the root descriptor, its anchor, the anchors of every ancestor from `/`
/// down to the root's parent, and the capture directory's descriptor when it is usable.
#[derive(Debug)]
pub(super) struct Held {
    pub(super) root: OwnedFd,
    pub(super) root_anchor: Anchor,
    pub(super) ancestors: Vec<Anchor>,
    /// The capture directory, once opened. An export hold opens an existing one at hold and
    /// creates a missing one only at its first checked unlink, from `capture_source`.
    pub(super) capture: OnceLock<Option<OwnedFd>>,
    /// Where a missing capture directory is created on first use; `None` when the hold
    /// resolved its capture at hold time.
    pub(super) capture_source: Option<CaptureSource>,
    /// The export policy: a symlink or non-regular leaf is refused before staging and again
    /// before the rename.
    pub(super) regular_leaf: bool,
    /// The parent of each directory link the hold created, synced once before the first
    /// publication.
    pub(super) created: Mutex<Vec<OwnedFd>>,
}

/// A descendant's parent directory, reached from the root, and the leaf name below it.
/// The parent directory, name and root device a capture directory is created with.
#[derive(Debug)]
pub(super) struct CaptureSource {
    pub(super) parent: OwnedFd,
    pub(super) name: CString,
    pub(super) dev: u64,
}

struct Parent {
    directory: OwnedFd,
    names: Vec<CString>,
    leaf: CString,
}

pub(super) struct DirectoryScanState {
    /// The scanned descendant; `None` for the held root itself.
    rel: Option<RelPath>,
    root: Identity,
    directory: Identity,
    stream: sys::DirectoryStream,
}

pub(super) fn effective_uid() -> libc::uid_t {
    // SAFETY: `geteuid` takes no arguments, cannot fail and touches no memory.
    unsafe { libc::geteuid() }
}

fn not_directory() -> FilesHomeError {
    FilesHomeError::Untrusted(Untrusted::NotDirectory)
}

/// Whether `error` means the name is absent, a symlink or not a directory.
fn names_no_directory(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
    )
}

/// The writer boundary for one ancestor: owned by uid 0 or the effective uid, and not writable
/// by group or other unless uid 0 owns it and it is sticky.
pub(crate) fn check_ancestor(status: &libc::stat, euid: libc::uid_t) -> Result<(), FilesHomeError> {
    if status.st_uid != 0 && status.st_uid != euid {
        return Err(FilesHomeError::Untrusted(Untrusted::AncestorOwner));
    }
    let shared_write = status.st_mode & 0o022 != 0;
    let root_sticky = status.st_uid == 0 && status.st_mode & libc::S_ISVTX != 0;
    if shared_write && !root_sticky {
        return Err(FilesHomeError::Untrusted(Untrusted::AncestorWritable));
    }
    Ok(())
}

#[derive(Clone, Copy)]
pub(super) enum Admission {
    Private,
    Readable,
    Project,
}

/// Resolves the parent, then anchors the directory walk without following links.
/// Private and readable holds enforce owner and mode checks. Project holds use OS permissions.
/// Opens or creates the sibling capture directory only when requested.
pub(super) fn hold(
    path: &Path,
    capture: bool,
    admission: Admission,
    hooks: &Hooks,
) -> Result<(Held, Vec<RelName>), FilesHomeError> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let name = absolute.file_name().ok_or_else(not_directory)?;
    let parent_path = match std::fs::canonicalize(absolute.parent().ok_or_else(not_directory)?) {
        Ok(parent) => parent,
        Err(error) if names_no_directory(&error) => return Err(not_directory()),
        Err(error) => return Err(error.into()),
    };
    let euid = effective_uid();
    let mut walked = PathBuf::from("/");
    let mut parent = sys::open_at(libc::AT_FDCWD, c"/", DIRECTORY_FLAGS, 0)?;
    let mut ancestors = Vec::new();
    let mut anchor = |directory: &OwnedFd, walked: &Path| -> Result<(), FilesHomeError> {
        let status = sys::fstat(directory.as_fd())?;
        #[cfg(test)]
        let (status, euid) = match super::hook::fire(hooks, super::hook::Point::HoldAncestor) {
            super::hook::Action::Fail(error) => return Err(error.into()),
            super::hook::Action::ForeignOwner => {
                let mut forged = status;
                forged.st_uid = if euid == 1 { 2 } else { 1 };
                (forged, euid)
            }
            super::hook::Action::EffectiveOwner => {
                let stand_in = if euid == 0 { 1 } else { euid };
                let mut forged = status;
                forged.st_uid = stand_in;
                (forged, stand_in)
            }
            _ => (status, euid),
        };
        if !matches!(admission, Admission::Project) {
            check_ancestor(&status, euid)?;
        }
        ancestors.push(Anchor {
            path: sys::c_name(walked.as_os_str().as_bytes())?,
            identity: sys::identity(&status),
        });
        Ok(())
    };
    anchor(&parent, &walked)?;
    for component in parent_path.components() {
        let Component::Normal(component) = component else {
            continue;
        };
        let component_name = sys::c_name(component.as_bytes())?;
        parent = match sys::open_at(parent.as_raw_fd(), &component_name, DIRECTORY_FLAGS, 0) {
            Ok(next) => next,
            Err(error) if names_no_directory(&error) => return Err(not_directory()),
            Err(error) => return Err(error.into()),
        };
        walked.push(component);
        anchor(&parent, &walked)?;
    }

    let root_name = sys::c_name(name.as_bytes())?;
    let root = match sys::open_at(parent.as_raw_fd(), &root_name, DIRECTORY_FLAGS, 0) {
        Ok(root) => root,
        Err(error) if names_no_directory(&error) => return Err(not_directory()),
        Err(error) => return Err(error.into()),
    };
    let status = sys::fstat(root.as_fd())?;
    #[cfg(test)]
    let owner = match super::hook::fire(hooks, super::hook::Point::HoldRoot) {
        super::hook::Action::Fail(error) => return Err(error.into()),
        super::hook::Action::ForeignOwner => euid.wrapping_add(1),
        _ => status.st_uid,
    };
    #[cfg(not(test))]
    let owner = status.st_uid;
    if !matches!(admission, Admission::Project) {
        if owner != euid {
            return Err(FilesHomeError::Untrusted(Untrusted::RootOwner));
        }
        let refused_bits = if matches!(admission, Admission::Readable) {
            0o022
        } else {
            0o077
        };
        if status.st_mode & refused_bits != 0 {
            return Err(FilesHomeError::Untrusted(Untrusted::RootMode));
        }
    }
    walked.push(name);
    let root_anchor = Anchor {
        path: sys::c_name(walked.as_os_str().as_bytes())?,
        identity: sys::identity(&status),
    };

    let capture = if capture {
        let capture_name = capture_name(name.as_bytes())?;
        open_capture(
            &parent,
            &capture_name,
            root_anchor.identity.dev,
            euid,
            true,
            hooks,
        )
    } else {
        None
    };
    let parked = match &capture {
        Some(capture) => list_parked(capture),
        None => Vec::new(),
    };
    let held = Held {
        root,
        root_anchor,
        ancestors,
        capture: OnceLock::from(capture),
        capture_source: None,
        regular_leaf: false,
        created: Mutex::new(Vec::new()),
    };
    Ok((held, parked))
}

/// The capture directory's name for a root named `root`: `.<root>.gobby-capture`, beside it.
pub(super) fn capture_name(root: &[u8]) -> Result<CString, FilesHomeError> {
    let mut name = b".".to_vec();
    name.extend_from_slice(root);
    name.extend_from_slice(b".gobby-capture");
    Ok(sys::c_name(&name)?)
}

/// Creates the capture directory 0700 below `parent` when it is absent and opens it without
/// following a symlink. It is usable only as a directory the effective uid owns, with no group
/// or other bits, on the root's device; otherwise `None`, and `unlink_if` is unavailable.
pub(super) fn open_capture(
    parent: &OwnedFd,
    name: &CStr,
    root_dev: u64,
    euid: libc::uid_t,
    create: bool,
    hooks: &Hooks,
) -> Option<OwnedFd> {
    let unusable = |reason: &'static str| {
        tracing::warn!(reason, "files_home capture directory is unusable");
        None
    };
    if create {
        match sys::mkdir_at(parent.as_raw_fd(), name) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
            Err(_) => return unusable("create failed"),
        }
    }
    let capture = match sys::open_at(parent.as_raw_fd(), name, DIRECTORY_FLAGS, 0) {
        Ok(capture) => capture,
        Err(error) if !create && error.kind() == ErrorKind::NotFound => return None,
        Err(_) => return unusable("open failed"),
    };
    let status = match sys::fstat(capture.as_fd()) {
        Ok(status) => status,
        Err(_) => return unusable("stat failed"),
    };
    let dev = sys::identity(&status).dev;
    #[cfg(test)]
    let dev = match super::hook::fire(hooks, super::hook::Point::HoldCapture) {
        super::hook::Action::Fail(_) => return unusable("stat failed"),
        super::hook::Action::ForeignDevice => dev.wrapping_add(1),
        _ => dev,
    };
    #[cfg(not(test))]
    let _ = hooks;
    if status.st_uid != euid {
        return unusable("not owned by the effective uid");
    }
    if status.st_mode & 0o077 != 0 {
        return unusable("group or other mode bits are set");
    }
    if dev != root_dev {
        return unusable("on another device than the root");
    }
    Some(capture)
}

/// The entries an interrupted `unlink_if` left in the capture directory, each logged.
pub(super) fn list_parked(capture: &OwnedFd) -> Vec<RelName> {
    match sys::list_directory(capture) {
        Ok(names) => names
            .into_iter()
            .map(|name| {
                tracing::warn!("files_home capture directory holds a parked entry");
                RelName(name)
            })
            .collect(),
        Err(error) => {
            tracing::warn!(error_kind = ?error.kind(), "files_home capture directory could not be listed");
            Vec::new()
        }
    }
}

/// Why opening `name` below `directory` failed: a symlink is `Symlink`, anything else the error.
pub(super) fn refuse_component(directory: RawFd, name: &CStr, error: io::Error) -> FilesHomeError {
    match sys::stat_at(directory, name) {
        Ok(status) if sys::kind(&status) == libc::S_IFLNK => FilesHomeError::Symlink,
        _ => FilesHomeError::Io(error),
    }
}

/// Why opening the leaf `name` for reading failed: a symlink is `Symlink`, an entry that is not a
/// regular file (a socket cannot be opened at all) is `NotRegular`, anything else the error.
fn refuse_leaf(directory: RawFd, name: &CStr, error: io::Error) -> FilesHomeError {
    match sys::stat_at(directory, name) {
        Ok(status) if sys::kind(&status) == libc::S_IFLNK => FilesHomeError::Symlink,
        Ok(status) if sys::kind(&status) != libc::S_IFREG => FilesHomeError::NotRegular,
        _ => FilesHomeError::Io(error),
    }
}

/// Copies exactly `range` of the admitted file into `out` through its descriptor.
pub(super) fn read_range(
    file: &Admitted<File>,
    range: Range<u64>,
    out: &mut impl Write,
) -> Result<u64, FilesHomeError> {
    if range.start > range.end || range.end > file.len {
        return Err(FilesHomeError::Range);
    }
    let mut buffer = vec![0; CHUNK];
    let mut offset = range.start;
    while offset < range.end {
        let want = usize::try_from(range.end - offset).map_or(CHUNK, |left| left.min(CHUNK));
        let read = match file.inner.read_at(&mut buffer[..want], offset) {
            Ok(0) => return Err(io::Error::from(ErrorKind::UnexpectedEof).into()),
            Ok(read) => read,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        out.write_all(&buffer[..read])?;
        offset += read as u64;
    }
    Ok(range.end - range.start)
}

impl FilesHome {
    /// Refuses when the root or any ancestor path no longer names the object held for it.
    fn revalidate(&self) -> Result<(), FilesHomeError> {
        let held = &self.held;
        for anchor in held.ancestors.iter().chain([&held.root_anchor]) {
            match sys::stat_at(libc::AT_FDCWD, &anchor.path) {
                Ok(status) if sys::identity(&status) == anchor.identity => {}
                _ => return Err(FilesHomeError::IdentityChanged),
            }
        }
        Ok(())
    }

    /// Opens every directory of `rel` above its leaf from the root, without following a symlink.
    fn open_parent(&self, rel: &RelPath) -> Result<Parent, FilesHomeError> {
        let mut names = rel
            .components()
            .map(|name| sys::c_name(name.as_bytes()))
            .collect::<io::Result<Vec<_>>>()?;
        let leaf = names.pop().ok_or(FilesHomeError::InvalidPath)?;
        let mut directory = self.held.root.try_clone()?;
        for name in &names {
            directory = match sys::open_at(directory.as_raw_fd(), name, DIRECTORY_FLAGS, 0) {
                Ok(next) => next,
                Err(error) => return Err(refuse_component(directory.as_raw_fd(), name, error)),
            };
        }
        Ok(Parent {
            directory,
            names,
            leaf,
        })
    }

    /// Whether the root still reaches `parent` through the same names: the location evidence
    /// for a publication, beside the identity the held descriptor proves.
    fn still_reaches(&self, parent: &Parent) -> bool {
        let Ok(held) = sys::fstat(parent.directory.as_fd()) else {
            return false;
        };
        let Ok(mut directory) = self.held.root.try_clone() else {
            return false;
        };
        for name in &parent.names {
            match sys::open_at(directory.as_raw_fd(), name, DIRECTORY_FLAGS, 0) {
                Ok(next) => directory = next,
                Err(_) => return false,
            }
        }
        sys::fstat(directory.as_fd())
            .is_ok_and(|reached| sys::identity(&reached) == sys::identity(&held))
    }

    pub(super) fn scan_directory_unix(
        &self,
        rel: &RelPath,
    ) -> Result<DirectoryScanState, FilesHomeError> {
        self.revalidate()?;
        let parent = self.open_parent(rel)?;
        let fd = sys::open_at(
            parent.directory.as_raw_fd(),
            &parent.leaf,
            DIRECTORY_FLAGS,
            0,
        )
        .map_err(|error| refuse_component(parent.directory.as_raw_fd(), &parent.leaf, error))?;
        let scan = DirectoryScanState {
            rel: Some(rel.clone()),
            root: self.held.root_anchor.identity,
            directory: sys::identity(&sys::fstat(fd.as_fd())?),
            stream: sys::DirectoryStream::open(fd)?,
        };
        self.revalidate_scan(&scan)?;
        Ok(scan)
    }

    fn revalidate_scan(&self, scan: &DirectoryScanState) -> Result<(), FilesHomeError> {
        self.revalidate()?;
        if self.held.root_anchor.identity != scan.root {
            return Err(FilesHomeError::IdentityChanged);
        }
        let Some(rel) = &scan.rel else {
            return Ok(());
        };
        let parent = self
            .open_parent(rel)
            .map_err(|_| FilesHomeError::IdentityChanged)?;
        let status = sys::stat_at(parent.directory.as_raw_fd(), &parent.leaf)
            .map_err(|_| FilesHomeError::IdentityChanged)?;
        if sys::identity(&status) != scan.directory || !self.still_reaches(&parent) {
            return Err(FilesHomeError::IdentityChanged);
        }
        self.revalidate()
    }

    pub(super) fn next_directory_page_unix(
        &self,
        scan: &mut DirectoryScanState,
        limit: NonZeroUsize,
    ) -> Result<DirectoryPage, FilesHomeError> {
        self.revalidate_scan(scan)?;
        let mut names = Vec::new();
        while names.len() < limit.get() {
            let Some(name) = scan.stream.next_name()? else {
                break;
            };
            names.push(name);
        }
        self.revalidate_scan(scan)?;
        let complete = names.len() < limit.get();
        Ok(DirectoryPage { names, complete })
    }

    pub(super) fn open_read_unix(&self, rel: &RelPath) -> Result<Admitted<File>, FilesHomeError> {
        self.revalidate()?;
        let parent = self.open_parent(rel)?;
        let directory = parent.directory.as_raw_fd();
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        let opened = sys::open_at(directory, &parent.leaf, flags, 0)
            .map_err(|error| refuse_leaf(directory, &parent.leaf, error))?;
        let status = sys::fstat(opened.as_fd())?;
        if sys::kind(&status) != libc::S_IFREG {
            return Err(FilesHomeError::NotRegular);
        }
        if status.st_nlink > 1 {
            return Err(FilesHomeError::HardLinked);
        }
        Ok(Admitted {
            inner: File::from(opened),
            identity: sys::identity(&status),
            len: u64::try_from(status.st_size).unwrap_or(0),
        })
    }

    pub(super) fn write_stream_unix(
        &self,
        rel: &RelPath,
        src: impl Read,
        limit: u64,
        cancel: &Cancel,
    ) -> Result<Published, FilesHomeError> {
        self.write_stream_impl(
            rel,
            src,
            limit,
            cancel,
            None::<fn(Identity) -> Result<(), FilesHomeError>>,
            None,
        )
    }

    /// Streams an archive member privately, then publishes it with safe permission bits.
    /// Replacement keeps the existing regular file's ordinary permissions.
    pub fn write_archive_stream(
        &self,
        rel: &RelPath,
        src: impl Read,
        limit: u64,
        cancel: &Cancel,
        mode: u32,
    ) -> Result<Published, FilesHomeError> {
        self.write_stream_impl(
            rel,
            src,
            limit,
            cancel,
            None::<fn(Identity) -> Result<(), FilesHomeError>>,
            Some(mode),
        )
    }

    pub(super) fn write_stream_impl(
        &self,
        rel: &RelPath,
        src: impl Read,
        limit: u64,
        cancel: &Cancel,
        before_publish: Option<impl FnOnce(Identity) -> Result<(), FilesHomeError>>,
        archive_mode: Option<u32>,
    ) -> Result<Published, FilesHomeError> {
        self.revalidate()?;
        let parent = self.open_parent(rel)?;
        self.refuse_special_leaf(&parent)?;
        let directory = parent.directory.as_raw_fd();
        let leaf = parent.leaf.to_string_lossy();
        let temp = sys::temp_name(&leaf)?;
        let mut file = File::from(sys::open_at(directory, &temp, TEMP_FLAGS, 0o600)?);
        let staged = (|| {
            super::stream_into(&mut file, src, limit, cancel, &self.hooks)?;
            if let Some(mode) = archive_mode {
                file.set_permissions(Permissions::from_mode(archive_file_mode(&parent, mode)?))?;
                file.sync_all()?;
            }
            self.sync_created_links()?;
            // Before the rename, so that a failed `fstat` publishes nothing.
            fault!(&self.hooks, WrittenStat)?;
            let written = sys::identity(&sys::fstat(file.as_fd())?);
            if let Some(before_publish) = before_publish {
                before_publish(written)?;
                if cancel.is_cancelled() {
                    return Err(FilesHomeError::Cancelled);
                }
            }
            self.publish(&parent, &temp)?;
            Ok(written)
        })();
        let written = match staged {
            Ok(written) => written,
            Err(error) => {
                if let Err(cleanup) = self.remove_stage(directory, &temp, &file) {
                    if self.held.regular_leaf {
                        return Err(FilesHomeError::StageCleanup {
                            cause: Box::new(error),
                            cleanup: Box::new(cleanup),
                        });
                    }
                    tracing::warn!(
                        error_class = cleanup.class(),
                        "files_home staging was not removed"
                    );
                }
                return Err(error);
            }
        };
        pause!(&self.hooks, AfterRename);
        let durability = match fault!(&self.hooks, DirectorySync)
            .and_then(|()| sys::sync_directory(&parent.directory))
        {
            Ok(()) => Durability::Complete,
            Err(error) => {
                tracing::warn!(error_kind = ?error.kind(), "files_home directory fsync failed after publication");
                Durability::Uncertain
            }
        };
        let named = sys::stat_at(directory, &parent.leaf).map(|status| sys::identity(&status));
        if named.ok() != Some(written) {
            return Err(FilesHomeError::Replaced);
        }
        if self.revalidate().is_err() || !self.still_reaches(&parent) {
            return Err(FilesHomeError::Moved { durability });
        }
        Ok(Published {
            identity: written,
            durability,
        })
    }

    /// Revalidates the root, every ancestor and the parent's place below the root, then renames
    /// the fsynced temp file over the leaf.
    fn publish(&self, parent: &Parent, temp: &CStr) -> Result<(), FilesHomeError> {
        pause!(&self.hooks, BeforeRevalidate);
        self.revalidate()?;
        if !self.still_reaches(parent) {
            return Err(FilesHomeError::IdentityChanged);
        }
        pause!(&self.hooks, AfterRevalidate);
        self.refuse_special_leaf(parent)?;
        let directory = parent.directory.as_raw_fd();
        Ok(sys::rename_at(directory, temp, directory, &parent.leaf)?)
    }

    /// Under the export policy, refuses a symlink or non-regular leaf; a missing leaf passes.
    /// Other holds publish over any leaf.
    fn refuse_special_leaf(&self, parent: &Parent) -> Result<(), FilesHomeError> {
        if self.held.regular_leaf {
            regular_leaf(parent)?;
        }
        Ok(())
    }

    /// Syncs the parent of every directory link the hold created, once, so a published file
    /// is not left below a directory whose own entry may not survive a crash.
    fn sync_created_links(&self) -> Result<(), FilesHomeError> {
        let mut created = self
            .held
            .created
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for directory in created.iter() {
            fault!(&self.hooks, CreatedDirectorySync)?;
            sys::sync_directory(directory)?;
        }
        created.clear();
        Ok(())
    }

    /// The regular file at `rel` and its identity, or `None` when nothing holds the name.
    pub(super) fn observe_unix(
        &self,
        rel: &RelPath,
    ) -> Result<Option<Admitted<File>>, FilesHomeError> {
        self.revalidate()?;
        let parent = self.open_parent(rel)?;
        let directory = parent.directory.as_raw_fd();
        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        let opened = match sys::open_at(directory, &parent.leaf, flags, 0) {
            Ok(opened) => opened,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(refuse_leaf(directory, &parent.leaf, error)),
        };
        let status = sys::fstat(opened.as_fd())?;
        if sys::kind(&status) != libc::S_IFREG {
            return Err(FilesHomeError::NotRegular);
        }
        Ok(Some(Admitted {
            inner: File::from(opened),
            identity: sys::identity(&status),
            len: u64::try_from(status.st_size).unwrap_or(0),
        }))
    }

    /// The capture directory, created from the hold's capture source on first use.
    fn capture(&self) -> Option<&OwnedFd> {
        self.held
            .capture
            .get_or_init(|| {
                let source = self.held.capture_source.as_ref()?;
                let euid = effective_uid();
                open_capture(
                    &source.parent,
                    &source.name,
                    source.dev,
                    euid,
                    true,
                    &self.hooks,
                )
            })
            .as_ref()
    }

    pub(super) fn unlink_if_unix(
        &self,
        rel: &RelPath,
        expected: Identity,
    ) -> Result<Unlinked, FilesHomeError> {
        self.revalidate()?;
        let capture = self.capture().ok_or(FilesHomeError::CaptureUnavailable)?;
        let parent = match self.open_parent(rel) {
            Ok(parent) => parent,
            Err(FilesHomeError::Io(error)) if error.kind() == ErrorKind::NotFound => {
                return Ok(Unlinked::Missing);
            }
            Err(error) => return Err(error),
        };
        let directory = parent.directory.as_raw_fd();
        self.unlink_captured(
            directory,
            &parent.leaf,
            capture.as_raw_fd(),
            expected,
            false,
        )
    }

    /// Removes this publication's stage `temp`, which holds `file`. An export hold takes the
    /// name through the capture, so only that object is removed: an entry found there instead
    /// is restored and refused, and an entry that takes the name after the stage left it is
    /// never touched. The private home, whose root no other user can write, unlinks by name.
    fn remove_stage(
        &self,
        directory: RawFd,
        temp: &CStr,
        file: &File,
    ) -> Result<(), FilesHomeError> {
        if !self.held.regular_leaf {
            return Ok(sys::unlink_at(directory, temp, 0)?);
        }
        let staged = sys::identity(&sys::fstat(file.as_fd())?);
        let capture = self.capture().ok_or(FilesHomeError::CaptureUnavailable)?;
        match self.unlink_captured(directory, temp, capture.as_raw_fd(), staged, false)? {
            Unlinked::Removed | Unlinked::Missing => Ok(()),
            Unlinked::Changed => {
                Err(io::Error::other("the staging name holds another object").into())
            }
            Unlinked::Conflict { parked } => Err(FilesHomeError::AfterCapture {
                step: CaptureStep::Restore,
                parked: Some(parked),
                restored: false,
            }),
        }
    }

    /// Moves `leaf` below `directory` into `capture`, then removes it there only when it is the
    /// object `expected` identifies; another object is restored to `leaf`, or parked when a
    /// third took that name meanwhile. With `tree`, the expected directory's descendants are
    /// removed first, bottom-up (`tree::remove_captured_tree`).
    fn unlink_captured(
        &self,
        directory: RawFd,
        leaf: &CStr,
        capture: RawFd,
        expected: Identity,
        tree: bool,
    ) -> Result<Unlinked, FilesHomeError> {
        let captured = RelName(Uuid::new_v4().simple().to_string());
        let captured_name = sys::c_name(captured.0.as_bytes())?;
        pause!(&self.hooks, BeforeCapture);
        match sys::rename_at(directory, leaf, capture, &captured_name) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Unlinked::Missing),
            Err(error) => return Err(error.into()),
        }
        pause!(&self.hooks, AfterCapture);
        let restore = || {
            fault!(&self.hooks, CaptureRestore)
                .and_then(|()| sys::rename_no_replace(capture, &captured_name, directory, leaf))
        };
        let recover = |step: CaptureStep, error: io::Error| {
            tracing::warn!(?step, error_kind = ?error.kind(), "files_home unlink failed after capture");
            match restore() {
                Ok(()) => FilesHomeError::AfterCapture {
                    step,
                    parked: None,
                    restored: true,
                },
                Err(restore_error) => {
                    tracing::warn!(
                        error_kind = ?restore_error.kind(),
                        "files_home unlink left an entry parked: restore failed"
                    );
                    FilesHomeError::AfterCapture {
                        step,
                        parked: Some(captured.clone()),
                        restored: false,
                    }
                }
            }
        };
        let status = match fault!(&self.hooks, CaptureStat)
            .and_then(|()| sys::stat_at(capture, &captured_name))
        {
            Ok(status) => status,
            Err(error) => return Err(recover(CaptureStep::Stat, error)),
        };
        if sys::identity(&status) == expected {
            if tree {
                return match self.remove_captured_tree(capture, &captured_name, &status) {
                    Ok(()) => Ok(Unlinked::Removed),
                    Err(tree::Removal::Untouched(step, error)) => Err(recover(step, error)),
                    Err(tree::Removal::Partial) => Err(FilesHomeError::AfterCapture {
                        step: CaptureStep::TreeRemove,
                        parked: Some(captured),
                        restored: false,
                    }),
                };
            }
            let flags = if sys::kind(&status) == libc::S_IFDIR {
                libc::AT_REMOVEDIR
            } else {
                0
            };
            return match fault!(&self.hooks, CaptureUnlink)
                .and_then(|()| sys::unlink_at(capture, &captured_name, flags))
            {
                Ok(()) => Ok(Unlinked::Removed),
                Err(error) => Err(recover(CaptureStep::Unlink, error)),
            };
        }
        match restore() {
            Ok(()) => Ok(Unlinked::Changed),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                tracing::warn!(
                    "files_home unlink left an entry parked: its name was taken before restore"
                );
                Ok(Unlinked::Conflict { parked: captured })
            }
            Err(error) => {
                tracing::warn!(
                    error_kind = ?error.kind(),
                    "files_home unlink left an entry parked: restore failed"
                );
                Err(FilesHomeError::AfterCapture {
                    step: CaptureStep::Restore,
                    parked: Some(captured),
                    restored: false,
                })
            }
        }
    }

    pub(super) fn ensure_dir_unix(&self, rel: &RelPath) -> Result<(), FilesHomeError> {
        self.revalidate()?;
        let mut directory = self.held.root.try_clone()?;
        for name in rel.components() {
            let name = sys::c_name(name.as_bytes())?;
            let created = sys::open_or_create_directory_with(directory.as_raw_fd(), &name, || {
                pause!(&self.hooks, BeforeCreate);
            });
            directory = match created {
                Ok(next) => next,
                Err(error) => return Err(refuse_component(directory.as_raw_fd(), &name, error)),
            };
        }
        Ok(())
    }

    /// Reads an existing directory's permissions through the held path without following links.
    pub fn archive_directory_mode(&self, rel: &RelPath) -> Result<u32, FilesHomeError> {
        let folder = self.open_archive_directory(rel)?;
        Ok(folder.metadata()?.permissions().mode() & 0o777)
    }

    /// Applies the final archive permissions after the directory's children have been written.
    pub fn finish_archive_directory(&self, rel: &RelPath, mode: u32) -> Result<(), FilesHomeError> {
        let folder = self.open_archive_directory(rel)?;
        if self.dir_identity(rel)? != sys::identity(&sys::fstat(folder.as_fd())?) {
            return Err(FilesHomeError::IdentityChanged);
        }
        folder.set_permissions(Permissions::from_mode(mode & 0o777))?;
        folder.sync_all()?;
        Ok(())
    }

    fn open_archive_directory(&self, rel: &RelPath) -> Result<File, FilesHomeError> {
        self.revalidate()?;
        let mut directory = self.held.root.try_clone()?;
        for component in rel.components() {
            let name = sys::c_name(component.as_bytes())?;
            directory = sys::open_at(directory.as_raw_fd(), &name, DIRECTORY_FLAGS, 0)
                .map_err(|error| refuse_component(directory.as_raw_fd(), &name, error))?;
        }
        Ok(File::from(directory))
    }
}

fn archive_file_mode(parent: &Parent, mode: u32) -> Result<u32, FilesHomeError> {
    match sys::stat_at(parent.directory.as_raw_fd(), &parent.leaf) {
        Ok(status) if status.st_mode & libc::S_IFMT == libc::S_IFREG => {
            Ok((status.st_mode as u64 & 0o777) as u32)
        }
        Ok(_) => Err(FilesHomeError::NotRegular),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(mode & 0o755),
        Err(error) => Err(error.into()),
    }
}

/// The regular file at `parent`'s leaf, or `None` when nothing holds the name. A symlink,
/// dangling or not, and any other non-regular entry are refused without being followed.
fn regular_leaf(parent: &Parent) -> Result<Option<Identity>, FilesHomeError> {
    match sys::stat_at(parent.directory.as_raw_fd(), &parent.leaf) {
        Ok(status) => match status.st_mode & libc::S_IFMT {
            libc::S_IFREG => Ok(Some(sys::identity(&status))),
            libc::S_IFLNK => Err(FilesHomeError::Symlink),
            _ => Err(FilesHomeError::NotRegular),
        },
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}
