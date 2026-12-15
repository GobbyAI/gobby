//! The held root scan, directory identity and checked tree removal on Unix.
//!
//! A tree is removed only after `unlink_captured` has moved its root into the private capture
//! and matched the expected identity there. Each directory is then reopened `O_NOFOLLOW` below
//! its held parent, checked against the identity its parent's entry reported, and emptied
//! bottom-up. Every descendant, leaf or emptied directory, is itself removed through
//! `unlink_captured` against the identity its entry reported, so a descendant replaced through
//! access held from before the capture is restored, never removed. A symlink is removed as a
//! leaf, never followed, and nothing on another device is touched.

use std::ffi::{CStr, CString, OsString};
use std::io::{self, ErrorKind};
use std::os::fd::{AsFd as _, AsRawFd as _, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt as _;

use super::super::sys::{self, DIRECTORY_FLAGS};
use super::super::{
    CaptureStep, FilesHome, FilesHomeError, Identity, RelPath, Unlinked, Untrusted,
};
use super::DirectoryScanState;

/// How a captured tree's removal stopped.
pub(super) enum Removal {
    /// Nothing was removed yet: the tree is intact and is restored to its name.
    Untouched(CaptureStep, io::Error),
    /// A descendant was already removed: the partial tree stays parked.
    Partial,
}

/// A directory being emptied: its descriptor and identity, its name in its parent (`None` for
/// the captured root), and the names still to remove.
struct Frame {
    directory: OwnedFd,
    identity: Identity,
    name: Option<CString>,
    pending: Vec<OsString>,
}

impl FilesHome {
    pub(in crate::files_home) fn scan_root_unix(
        &self,
    ) -> Result<DirectoryScanState, FilesHomeError> {
        self.revalidate()?;
        let fd = sys::open_at(self.held.root.as_raw_fd(), c".", DIRECTORY_FLAGS, 0)?;
        let directory = sys::identity(&sys::fstat(fd.as_fd())?);
        if directory != self.held.root_anchor.identity {
            return Err(FilesHomeError::IdentityChanged);
        }
        let scan = DirectoryScanState {
            rel: None,
            root: self.held.root_anchor.identity,
            directory,
            stream: sys::DirectoryStream::open(fd)?,
        };
        self.revalidate_scan(&scan)?;
        Ok(scan)
    }

    pub(in crate::files_home) fn dir_identity_unix(
        &self,
        rel: &RelPath,
    ) -> Result<Identity, FilesHomeError> {
        self.revalidate()?;
        let parent = self.open_parent(rel)?;
        let directory = parent.directory.as_raw_fd();
        let opened = sys::open_at(directory, &parent.leaf, DIRECTORY_FLAGS, 0)
            .map_err(|error| refuse_directory(directory, &parent.leaf, error))?;
        let identity = sys::identity(&sys::fstat(opened.as_fd())?);
        if self.revalidate().is_err() || !self.still_reaches(&parent) {
            return Err(FilesHomeError::IdentityChanged);
        }
        Ok(identity)
    }

    pub(in crate::files_home) fn remove_tree_if_unix(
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
        match sys::stat_at(directory, &parent.leaf) {
            Ok(status) if sys::kind(&status) == libc::S_IFLNK => {
                return Err(FilesHomeError::Symlink);
            }
            Ok(status) if sys::kind(&status) != libc::S_IFDIR => {
                return Err(FilesHomeError::Untrusted(Untrusted::NotDirectory));
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Unlinked::Missing),
            Err(error) => return Err(error.into()),
        }
        self.unlink_captured(directory, &parent.leaf, capture.as_raw_fd(), expected, true)
    }

    /// Removes the captured directory `name` below `capture`, whose status is `root`: its
    /// descendants bottom-up, then the directory itself.
    pub(super) fn remove_captured_tree(
        &self,
        capture: RawFd,
        name: &CStr,
        root: &libc::stat,
    ) -> Result<(), Removal> {
        let mut removed = false;
        if let Err(error) = self.empty_tree(capture, name, root, &mut removed) {
            return Err(if removed {
                Removal::Partial
            } else {
                Removal::Untouched(CaptureStep::TreeRemove, error)
            });
        }
        match fault!(&self.hooks, CaptureUnlink)
            .and_then(|()| sys::unlink_at(capture, name, libc::AT_REMOVEDIR))
        {
            Ok(()) => Ok(()),
            Err(_) if removed => Err(Removal::Partial),
            Err(error) => Err(Removal::Untouched(CaptureStep::Unlink, error)),
        }
    }

    /// Removes every descendant of the captured directory, setting `removed` at the first
    /// removal. `TreeRemove` fires before each descendant's captured removal; a directory's
    /// descriptor stays open until its own removal.
    fn empty_tree(
        &self,
        capture: RawFd,
        name: &CStr,
        root: &libc::stat,
        removed: &mut bool,
    ) -> io::Result<()> {
        let device = root.st_dev;
        let mut stack = vec![open_frame(capture, name, sys::identity(root))?];
        while let Some(frame) = stack.last_mut() {
            if let Some(entry) = frame.pending.pop() {
                let entry = sys::c_name(entry.as_bytes())?;
                let parent = frame.directory.as_raw_fd();
                let status = sys::stat_at(parent, &entry)?;
                if status.st_dev != device {
                    return Err(io::Error::other("a descendant is on another device"));
                }
                if sys::kind(&status) == libc::S_IFDIR {
                    let mut child = open_frame(parent, &entry, sys::identity(&status))?;
                    child.name = Some(entry);
                    stack.push(child);
                } else {
                    self.remove_descendant(
                        parent,
                        &entry,
                        capture,
                        sys::identity(&status),
                        removed,
                    )?;
                }
                continue;
            }
            let Some(done) = stack.pop() else {
                break;
            };
            let Some(link) = done.name else {
                return Ok(());
            };
            let parent = stack
                .last()
                .ok_or_else(|| io::Error::other("a nested directory has no parent frame"))?
                .directory
                .as_raw_fd();
            self.remove_descendant(parent, &link, capture, done.identity, removed)?;
            drop(done.directory);
        }
        Ok(())
    }

    /// Removes one descendant through the capture: `unlink_captured` moves it there, matches
    /// `expected` and only then unlinks it, so a replacement is restored and never removed.
    /// A descendant left parked counts as removed, since the tree is no longer intact.
    fn remove_descendant(
        &self,
        parent: RawFd,
        name: &CStr,
        capture: RawFd,
        expected: Identity,
        removed: &mut bool,
    ) -> io::Result<()> {
        fault!(&self.hooks, TreeRemove)?;
        match self.unlink_captured(parent, name, capture, expected, false) {
            Ok(Unlinked::Removed) => {
                *removed = true;
                Ok(())
            }
            Ok(Unlinked::Missing) => Ok(()),
            Ok(Unlinked::Changed) => Err(io::Error::other("a descendant changed during removal")),
            Ok(Unlinked::Conflict { .. }) => {
                *removed = true;
                Err(io::Error::other("a changed descendant stayed parked"))
            }
            Err(error) => {
                if matches!(
                    error,
                    FilesHomeError::AfterCapture {
                        parked: Some(_),
                        ..
                    }
                ) {
                    *removed = true;
                }
                Err(io::Error::other(error))
            }
        }
    }
}

/// Opens directory `name` below `parent` no-follow, checks it is the object `identity` names,
/// and reads its names through an independent descriptor. The frame's `name` is left unset.
fn open_frame(parent: RawFd, name: &CStr, identity: Identity) -> io::Result<Frame> {
    let directory = sys::open_at(parent, name, DIRECTORY_FLAGS, 0)?;
    if sys::identity(&sys::fstat(directory.as_fd())?) != identity {
        return Err(io::Error::other("a directory changed before it was opened"));
    }
    let listing = sys::open_at(directory.as_raw_fd(), c".", DIRECTORY_FLAGS, 0)?;
    let mut stream = sys::DirectoryStream::open(listing)?;
    let mut pending = Vec::new();
    while let Some(entry) = stream.next_name()? {
        pending.push(entry);
    }
    Ok(Frame {
        directory,
        identity,
        name: None,
        pending,
    })
}

/// The refusal for a directory component that failed to open: a symlink, a non-directory, or
/// the I/O error itself.
fn refuse_directory(directory: RawFd, name: &CStr, error: io::Error) -> FilesHomeError {
    match sys::stat_at(directory, name) {
        Ok(status) if sys::kind(&status) == libc::S_IFLNK => FilesHomeError::Symlink,
        Ok(status) if sys::kind(&status) != libc::S_IFDIR => {
            FilesHomeError::Untrusted(Untrusted::NotDirectory)
        }
        _ => FilesHomeError::Io(error),
    }
}
