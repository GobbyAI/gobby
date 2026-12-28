//! The held root scan, directory identity and checked tree removal on Windows.
//!
//! The tree root is opened no-follow with `DELETE` access and without delete sharing, so no
//! other opener can rename or delete it while it is held, and its full identity is compared on
//! that handle before anything moves: a mismatch is `Changed` with nothing moved. The held root
//! is then renamed by handle into the capture and emptied bottom-up there. Each descendant is
//! opened no-follow below its held parent, again without delete sharing, and deleted by
//! disposition on that same handle, so the object inspected is the object removed. A reparse
//! point is removed as a leaf, never followed, and nothing on another volume is touched.

use std::ffi::{OsStr, OsString};
use std::io::{self, ErrorKind};
use std::os::windows::io::OwnedHandle;

use uuid::Uuid;
use windows_sys::Wdk::Storage::FileSystem::FILE_OPEN;
use windows_sys::Win32::Storage::FileSystem::DELETE;

use super::super::{
    CaptureStep, FilesHome, FilesHomeError, Identity, RelName, RelPath, Unlinked, Untrusted,
};
use super::{DirectoryScanState, nt, open_directory};
use nt::{DIRECTORY_ACCESS, SHARE_NO_DELETE};

/// A directory being emptied: its handle and the names still to remove.
struct Frame {
    directory: OwnedHandle,
    pending: Vec<OsString>,
}

impl FilesHome {
    pub(in crate::files_home) fn scan_root_windows(
        &self,
    ) -> Result<DirectoryScanState, FilesHomeError> {
        self.revalidate()?;
        let scan = DirectoryScanState {
            rel: None,
            root: self.held.root_identity,
            directory: self.held.root_identity,
            listing: nt::Listing::open(&self.held.root)?,
        };
        self.revalidate_scan(&scan)?;
        Ok(scan)
    }

    pub(in crate::files_home) fn dir_identity_windows(
        &self,
        rel: &RelPath,
    ) -> Result<Identity, FilesHomeError> {
        self.revalidate()?;
        let parent = self.open_parent(rel)?;
        let (_, info) = open_directory(&parent.directory, &parent.leaf, false)?;
        if self.revalidate().is_err() {
            return Err(FilesHomeError::IdentityChanged);
        }
        Ok(info.identity)
    }

    pub(in crate::files_home) fn remove_tree_if_windows(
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
        let root = match nt::open_at(
            &parent.directory,
            &parent.leaf,
            DELETE | DIRECTORY_ACCESS,
            SHARE_NO_DELETE,
            FILE_OPEN,
            0,
        ) {
            Ok(root) => root,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Unlinked::Missing),
            Err(error) => return Err(error.into()),
        };
        let info = nt::info(&root)?;
        if info.is_reparse() {
            return Err(FilesHomeError::Symlink);
        }
        if !info.is_directory() {
            return Err(FilesHomeError::Untrusted(Untrusted::NotDirectory));
        }
        if info.identity != expected {
            return Ok(Unlinked::Changed);
        }
        let captured = RelName(Uuid::new_v4().simple().to_string());
        let captured_name = nt::entry_name(OsStr::new(&captured.0))?;
        pause!(&self.hooks, BeforeCapture);
        nt::rename(&root, Some(capture), &captured_name, false)?;
        pause!(&self.hooks, AfterCapture);
        let recover = |step: CaptureStep, error: io::Error| {
            tracing::warn!(?step, error_kind = ?error.kind(), "files_home tree removal failed after capture");
            match fault!(&self.hooks, CaptureRestore)
                .and_then(|()| nt::rename(&root, Some(&parent.directory), &parent.leaf, false))
            {
                Ok(()) => FilesHomeError::AfterCapture {
                    step,
                    parked: None,
                    restored: true,
                },
                Err(restore_error) => {
                    tracing::warn!(
                        error_kind = ?restore_error.kind(),
                        "files_home tree removal left an entry parked: restore failed"
                    );
                    FilesHomeError::AfterCapture {
                        step,
                        parked: Some(captured.clone()),
                        restored: false,
                    }
                }
            }
        };
        let parked = || FilesHomeError::AfterCapture {
            step: CaptureStep::TreeRemove,
            parked: Some(captured.clone()),
            restored: false,
        };
        let mut removed = false;
        if let Err(error) = self.empty_tree(&root, &expected, &mut removed) {
            return Err(if removed {
                parked()
            } else {
                recover(CaptureStep::TreeRemove, error)
            });
        }
        match fault!(&self.hooks, CaptureUnlink).and_then(|()| nt::delete(&root)) {
            Ok(()) => Ok(Unlinked::Removed),
            Err(_) if removed => Err(parked()),
            Err(error) => Err(recover(CaptureStep::Unlink, error)),
        }
    }

    /// Deletes every descendant of the held, captured `root` bottom-up, setting `removed` at
    /// the first deletion. `TreeRemove` fires before each one. A descendant's handle is dropped
    /// right after its disposition is set, so each directory is empty when its turn comes.
    fn empty_tree(
        &self,
        root: &OwnedHandle,
        volume: &Identity,
        removed: &mut bool,
    ) -> io::Result<()> {
        let mut stack = vec![Frame {
            directory: root.try_clone()?,
            pending: list(root)?,
        }];
        while let Some(frame) = stack.last_mut() {
            if let Some(entry) = frame.pending.pop() {
                let child = nt::open_at(
                    &frame.directory,
                    &nt::entry_name(&entry)?,
                    DELETE | DIRECTORY_ACCESS,
                    SHARE_NO_DELETE,
                    FILE_OPEN,
                    0,
                )?;
                let info = nt::info(&child)?;
                if !info.identity.same_volume(volume) {
                    return Err(io::Error::other("a descendant is on another volume"));
                }
                if info.is_directory() && !info.is_reparse() {
                    let pending = list(&child)?;
                    stack.push(Frame {
                        directory: child,
                        pending,
                    });
                } else {
                    self.delete_descendant(&child, removed)?;
                }
                continue;
            }
            let Some(done) = stack.pop() else {
                break;
            };
            if stack.is_empty() {
                // The root's clone is dropped here; the caller deletes the root.
                break;
            }
            self.delete_descendant(&done.directory, removed)?;
        }
        Ok(())
    }

    /// Deletes one held descendant by disposition after the `TreeRemove` fault point.
    fn delete_descendant(&self, handle: &OwnedHandle, removed: &mut bool) -> io::Result<()> {
        fault!(&self.hooks, TreeRemove)?;
        nt::delete(handle)?;
        *removed = true;
        Ok(())
    }
}

/// Every name in `directory`, read through an independent handle closed on return.
fn list(directory: &OwnedHandle) -> io::Result<Vec<OsString>> {
    let mut listing = nt::Listing::open(directory)?;
    let mut names = Vec::new();
    while let Some(name) = listing.next_name()? {
        names.push(name);
    }
    Ok(names)
}
