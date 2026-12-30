//! The one native Windows carrier, for the private hold and the export hold alike.
//!
//! The root is made absolute as Win32 does (`GetFullPathNameW`) and reached from its volume or
//! share root one component at a time, each opened relative to its parent's handle with
//! reparse processing disabled; a reparse point anywhere on the way is refused. The volume
//! root, every ancestor and the root stay open without delete sharing, so none of them can be
//! renamed while held, and every effect also reopens the chain and compares identities. Windows
//! checks no owner ACL: native access controls apply. Writes stage an exclusive temp in the
//! leaf's directory and rename it by handle; checked unlink deletes by disposition on a handle
//! whose full identity matched and which excludes competing delete sharing.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::os::windows::fs::FileExt as _;
use std::os::windows::io::OwnedHandle;
use std::path::Path;
use std::sync::OnceLock;

use uuid::Uuid;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF,
};
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_ADD_FILE, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
};

use super::windows_grammar::split_root;
use super::{
    Admitted, Cancel, DirectoryPage, Durability, FilesHome, FilesHomeError, Identity, Published,
    RelName, RelPath, Unlinked, Untrusted,
};

mod cache;
pub use cache::{WindowsCacheDir, WindowsCacheStage, cache_component};
pub(super) mod held;
pub(crate) mod nt;
mod tree;

use nt::{DIRECTORY_ACCESS, SHARE_ALL, SHARE_NO_DELETE};

const CHUNK: usize = 64 * 1024;

#[derive(Debug)]
pub(super) struct Held {
    /// The volume or share root the chain starts from.
    prefix: Vec<u16>,
    /// The components below `prefix`, the root last.
    names: Vec<Vec<u16>>,
    /// The identity of the volume root and of each component, the root last.
    chain: Vec<Identity>,
    /// The volume root and every ancestor, open without delete sharing.
    pinned: Vec<OwnedHandle>,
    root: OwnedHandle,
    pub(super) root_identity: Identity,
    /// The capture directory once opened; an export hold creates a missing one on first use.
    capture: OnceLock<Option<OwnedHandle>>,
    capture_name: Vec<u16>,
    /// The export policy: a reparse or directory leaf is refused before staging and renaming.
    regular_leaf: bool,
}

/// A leaf's directory, reached with every intermediate handle kept open without delete sharing.
struct Parent {
    directory: OwnedHandle,
    _pinned: Vec<OwnedHandle>,
    leaf: Vec<u16>,
}

pub(super) struct DirectoryScanState {
    /// The scanned descendant; `None` for the held root itself.
    rel: Option<RelPath>,
    root: Identity,
    directory: Identity,
    listing: nt::Listing,
}

fn not_directory() -> FilesHomeError {
    FilesHomeError::Untrusted(Untrusted::NotDirectory)
}

/// An absent or non-directory component of a root being held.
fn hold_refusal(error: FilesHomeError) -> FilesHomeError {
    match error {
        FilesHomeError::Io(error)
            if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
        {
            not_directory()
        }
        other => other,
    }
}

/// Opens directory `name` below `parent` without following it and pinned against rename,
/// creating it first when `create`. A reparse point is `Symlink`; a file is `NotADirectory`.
fn open_directory(
    parent: &OwnedHandle,
    name: &[u16],
    create: bool,
) -> Result<(OwnedHandle, nt::Info), FilesHomeError> {
    let (disposition, options) = if create {
        (FILE_OPEN_IF, FILE_DIRECTORY_FILE)
    } else {
        (FILE_OPEN, 0)
    };
    let handle = nt::open_at(
        parent,
        name,
        DIRECTORY_ACCESS,
        SHARE_NO_DELETE,
        disposition,
        options,
    )?;
    let info = nt::info(&handle)?;
    if info.is_reparse() {
        return Err(FilesHomeError::Symlink);
    }
    if !info.is_directory() {
        return Err(io::Error::from(ErrorKind::NotADirectory).into());
    }
    Ok((handle, info))
}

/// Why the leaf `name` below `directory` cannot be read as a file: a reparse point is
/// `Symlink`, a directory `NotRegular`, anything else `error`.
fn refuse_leaf(directory: &OwnedHandle, name: &[u16], error: io::Error) -> FilesHomeError {
    match nt::open_at(directory, name, 0, SHARE_ALL, FILE_OPEN, 0)
        .and_then(|probe| nt::info(&probe))
    {
        Ok(info) if info.is_reparse() => FilesHomeError::Symlink,
        Ok(info) if info.is_directory() => FilesHomeError::NotRegular,
        _ => FilesHomeError::Io(error),
    }
}

/// Opens or, when `create`, creates the capture directory `name` below `parent`. A reparse
/// point or a directory on another volume than the root is unusable.
fn open_capture(
    parent: &OwnedHandle,
    name: &[u16],
    root: &Identity,
    create: bool,
) -> Option<OwnedHandle> {
    let unusable = |reason: &'static str| {
        tracing::warn!(reason, "files_home capture directory is unusable");
        None
    };
    let disposition = if create { FILE_OPEN_IF } else { FILE_OPEN };
    let capture = match nt::open_at(
        parent,
        name,
        DIRECTORY_ACCESS,
        SHARE_NO_DELETE,
        disposition,
        FILE_DIRECTORY_FILE,
    ) {
        Ok(capture) => capture,
        Err(error) if !create && error.kind() == ErrorKind::NotFound => return None,
        Err(_) => return unusable("open failed"),
    };
    match nt::info(&capture) {
        Ok(info) if info.is_reparse() => unusable("a reparse point"),
        Ok(info) if !info.identity.same_volume(root) => unusable("on another volume than the root"),
        Ok(_) => Some(capture),
        Err(_) => unusable("stat failed"),
    }
}

/// The names parked in `capture`, as UTF-8 names; anything else is skipped.
fn list_parked(capture: &OwnedHandle) -> Vec<RelName> {
    let mut parked = Vec::new();
    let Ok(mut listing) = nt::Listing::open(capture) else {
        return parked;
    };
    while let Ok(Some(name)) = listing.next_name() {
        if let Ok(name) = name.into_string() {
            parked.push(RelName(name));
        }
    }
    parked
}

/// Holds `path`, creating missing components when `create` and then each of `suffix`. An
/// export hold (`export`) opens an existing capture directory and creates one only on use.
/// Without `capture` the capture directory is neither opened nor created.
pub(super) fn hold(
    path: &Path,
    create: bool,
    suffix: &[&str],
    export: bool,
    capture: bool,
) -> Result<(Held, Vec<RelName>), FilesHomeError> {
    let full = nt::full_path(path)?;
    let (prefix, mut names) = split_root(&full).ok_or(FilesHomeError::InvalidPath)?;
    for name in suffix {
        names.push(nt::entry_name(OsStr::new(name))?);
    }
    let anchors = names.len() - suffix.len();
    if names.is_empty() {
        return Err(not_directory());
    }
    let mut directory = nt::open_prefix(&prefix).map_err(|error| hold_refusal(error.into()))?;
    let info = nt::info(&directory)?;
    if info.is_reparse() {
        return Err(FilesHomeError::Symlink);
    }
    let mut chain = vec![info.identity];
    let mut pinned = Vec::new();
    for (index, name) in names.iter().enumerate() {
        let (next, info) =
            open_directory(&directory, name, create || index >= anchors).map_err(hold_refusal)?;
        chain.push(info.identity);
        pinned.push(std::mem::replace(&mut directory, next));
    }
    let root_identity = *chain.last().ok_or_else(not_directory)?;
    let root_name = String::from_utf16_lossy(names.last().ok_or_else(not_directory)?);
    let capture_name = nt::entry_name(OsStr::new(&format!(".{root_name}.gobby-capture")))?;
    let parent = pinned.last().ok_or_else(not_directory)?;
    let capture = if capture {
        open_capture(parent, &capture_name, &root_identity, !export)
    } else {
        None
    };
    let parked = capture.as_ref().map(list_parked).unwrap_or_default();
    let capture = match capture {
        Some(capture) => OnceLock::from(Some(capture)),
        None if export => OnceLock::new(),
        None => OnceLock::from(None),
    };
    let held = Held {
        prefix,
        names,
        chain,
        pinned,
        root: directory,
        root_identity,
        capture,
        capture_name,
        regular_leaf: export,
    };
    Ok((held, parked))
}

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
        let read = match file.inner.seek_read(&mut buffer[..want], offset) {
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
    pub(super) fn root_identity_windows(&self) -> Result<Identity, FilesHomeError> {
        self.revalidate()?;
        Ok(self.held.root_identity)
    }

    /// Reopens the held chain from the volume root and compares every identity.
    fn revalidate(&self) -> Result<(), FilesHomeError> {
        let held = &self.held;
        let changed = |_: io::Error| FilesHomeError::IdentityChanged;
        let mut directory = nt::open_prefix(&held.prefix).map_err(changed)?;
        let mut expected = held.chain.iter();
        if expected.next() != Some(&nt::info(&directory).map_err(changed)?.identity) {
            return Err(FilesHomeError::IdentityChanged);
        }
        for (name, expected) in held.names.iter().zip(expected) {
            let (next, info) = open_directory(&directory, name, false)
                .map_err(|_| FilesHomeError::IdentityChanged)?;
            if info.identity != *expected {
                return Err(FilesHomeError::IdentityChanged);
            }
            directory = next;
        }
        Ok(())
    }

    fn open_parent(&self, rel: &RelPath) -> Result<Parent, FilesHomeError> {
        let mut names = rel
            .components()
            .map(|name| nt::entry_name(OsStr::new(name)))
            .collect::<io::Result<Vec<_>>>()?;
        let leaf = names.pop().ok_or(FilesHomeError::InvalidPath)?;
        let mut directory = self.held.root.try_clone()?;
        let mut pinned = Vec::new();
        for name in &names {
            let (next, _) = open_directory(&directory, name, false)?;
            pinned.push(std::mem::replace(&mut directory, next));
        }
        Ok(Parent {
            directory,
            _pinned: pinned,
            leaf,
        })
    }

    /// The capture directory, created on first use for an export hold.
    fn capture(&self) -> Option<&OwnedHandle> {
        let parent = self.held.pinned.last()?;
        self.held
            .capture
            .get_or_init(|| {
                open_capture(
                    parent,
                    &self.held.capture_name,
                    &self.held.root_identity,
                    true,
                )
            })
            .as_ref()
    }

    pub(super) fn scan_directory_windows(
        &self,
        rel: &RelPath,
    ) -> Result<DirectoryScanState, FilesHomeError> {
        self.revalidate()?;
        let parent = self.open_parent(rel)?;
        let (directory, info) = open_directory(&parent.directory, &parent.leaf, false)?;
        let scan = DirectoryScanState {
            rel: Some(rel.clone()),
            root: self.held.root_identity,
            directory: info.identity,
            listing: nt::Listing::open(&directory)?,
        };
        self.revalidate_scan(&scan)?;
        Ok(scan)
    }

    fn revalidate_scan(&self, scan: &DirectoryScanState) -> Result<(), FilesHomeError> {
        self.revalidate()?;
        if self.held.root_identity != scan.root {
            return Err(FilesHomeError::IdentityChanged);
        }
        let Some(rel) = &scan.rel else {
            return Ok(());
        };
        let changed = |_| FilesHomeError::IdentityChanged;
        let parent = self.open_parent(rel).map_err(changed)?;
        let (_, info) = open_directory(&parent.directory, &parent.leaf, false).map_err(changed)?;
        if info.identity != scan.directory {
            return Err(FilesHomeError::IdentityChanged);
        }
        Ok(())
    }

    pub(super) fn next_directory_page_windows(
        &self,
        scan: &mut DirectoryScanState,
        limit: NonZeroUsize,
    ) -> Result<DirectoryPage, FilesHomeError> {
        self.revalidate_scan(scan)?;
        let mut names = Vec::new();
        while names.len() < limit.get() {
            let Some(name) = scan.listing.next_name()? else {
                break;
            };
            names.push(name);
        }
        self.revalidate_scan(scan)?;
        let complete = names.len() < limit.get();
        Ok(DirectoryPage { names, complete })
    }

    /// Opens the leaf for reading: a regular file with one link, admitted by its handle.
    fn open_leaf(
        &self,
        parent: &Parent,
        links: bool,
    ) -> Result<Option<Admitted<File>>, FilesHomeError> {
        let handle = match nt::open_at(
            &parent.directory,
            &parent.leaf,
            FILE_GENERIC_READ,
            SHARE_ALL,
            FILE_OPEN,
            FILE_NON_DIRECTORY_FILE,
        ) {
            Ok(handle) => handle,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(refuse_leaf(&parent.directory, &parent.leaf, error)),
        };
        let info = nt::info(&handle)?;
        if info.is_reparse() {
            return Err(FilesHomeError::Symlink);
        }
        if info.is_directory() {
            return Err(FilesHomeError::NotRegular);
        }
        if links && info.links > 1 {
            return Err(FilesHomeError::HardLinked);
        }
        Ok(Some(Admitted {
            inner: File::from(handle),
            identity: info.identity,
            len: info.len,
        }))
    }

    pub(super) fn open_read_windows(
        &self,
        rel: &RelPath,
    ) -> Result<Admitted<File>, FilesHomeError> {
        self.revalidate()?;
        let parent = self.open_parent(rel)?;
        self.open_leaf(&parent, true)?
            .ok_or_else(|| io::Error::from(ErrorKind::NotFound).into())
    }

    pub(super) fn observe_windows(
        &self,
        rel: &RelPath,
    ) -> Result<Option<Admitted<File>>, FilesHomeError> {
        self.revalidate()?;
        let parent = self.open_parent(rel)?;
        self.open_leaf(&parent, false)
    }

    /// Refuses a reparse or directory leaf under the export policy; an absent leaf passes.
    fn refuse_special_leaf(&self, parent: &Parent) -> Result<(), FilesHomeError> {
        if !self.held.regular_leaf {
            return Ok(());
        }
        match nt::open_at(&parent.directory, &parent.leaf, 0, SHARE_ALL, FILE_OPEN, 0)
            .and_then(|probe| nt::info(&probe))
        {
            Ok(info) if info.is_reparse() => Err(FilesHomeError::Symlink),
            Ok(info) if info.is_directory() => Err(FilesHomeError::NotRegular),
            Ok(_) => Ok(()),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn write_stream_impl(
        &self,
        rel: &RelPath,
        src: impl Read,
        limit: u64,
        cancel: &Cancel,
        before_publish: Option<impl FnOnce(Identity) -> Result<(), FilesHomeError>>,
    ) -> Result<Published, FilesHomeError> {
        self.revalidate()?;
        let parent = self.open_parent(rel)?;
        self.refuse_special_leaf(&parent)?;
        let leaf = String::from_utf16_lossy(&parent.leaf);
        let temp = nt::entry_name(OsStr::new(&format!(
            ".{leaf}.{}.tmp",
            Uuid::new_v4().simple()
        )))?;
        // Exclusive: no other opener can rename, replace or delete the stage.
        let staged = nt::open_at(
            &parent.directory,
            &temp,
            FILE_GENERIC_READ | FILE_GENERIC_WRITE | DELETE,
            0,
            FILE_CREATE,
            FILE_NON_DIRECTORY_FILE,
        )?;
        let mut file = File::from(staged);
        let outcome = (|| -> Result<(), FilesHomeError> {
            if !nt::info(&file)?
                .identity
                .same_volume(&nt::info(&parent.directory)?.identity)
            {
                return Err(
                    io::Error::other("the stage is on another volume than its directory").into(),
                );
            }
            super::stream_into(&mut file, src, limit, cancel, &self.hooks)?;
            if let Some(before_publish) = before_publish {
                before_publish(nt::info(&file)?.identity)?;
                if cancel.is_cancelled() {
                    return Err(FilesHomeError::Cancelled);
                }
            }
            pause!(&self.hooks, BeforeRevalidate);
            self.revalidate()?;
            pause!(&self.hooks, AfterRevalidate);
            self.refuse_special_leaf(&parent)?;
            Ok(nt::rename(&file, None, &parent.leaf, true)?)
        })();
        if let Err(error) = outcome {
            if let Err(cleanup) = nt::delete(&file) {
                if self.held.regular_leaf {
                    return Err(FilesHomeError::StageCleanup {
                        cause: Box::new(error),
                        cleanup: Box::new(cleanup.into()),
                    });
                }
                tracing::warn!(error_kind = ?cleanup.kind(), "files_home staging was not removed");
            }
            return Err(error);
        }
        pause!(&self.hooks, AfterRename);
        let durability = match fault!(&self.hooks, DirectorySync).and_then(|()| {
            nt::open_at(
                &parent.directory,
                &[],
                FILE_ADD_FILE,
                SHARE_ALL,
                FILE_OPEN,
                FILE_DIRECTORY_FILE,
            )
            .and_then(|directory| nt::flush(&directory))
        }) {
            Ok(()) => Durability::Complete,
            Err(error) => {
                tracing::warn!(error_kind = ?error.kind(), "files_home directory flush failed after publication");
                Durability::Uncertain
            }
        };
        let written = nt::info(&file)?.identity;
        let named = nt::open_at(&parent.directory, &parent.leaf, 0, SHARE_ALL, FILE_OPEN, 0)
            .and_then(|named| nt::info(&named))
            .map(|info| info.identity);
        if named.ok() != Some(written) {
            return Err(FilesHomeError::Replaced);
        }
        if self.revalidate().is_err() {
            return Err(FilesHomeError::Moved { durability });
        }
        Ok(Published {
            identity: written,
            durability,
        })
    }

    /// Deletes the leaf by disposition on a handle that excludes competing delete sharing,
    /// only when its full identity is `expected`.
    pub(super) fn unlink_if_windows(
        &self,
        rel: &RelPath,
        expected: Identity,
    ) -> Result<Unlinked, FilesHomeError> {
        self.revalidate()?;
        let parent = match self.open_parent(rel) {
            Ok(parent) => parent,
            Err(FilesHomeError::Io(error)) if error.kind() == ErrorKind::NotFound => {
                return Ok(Unlinked::Missing);
            }
            Err(error) => return Err(error),
        };
        let handle = match nt::open_at(
            &parent.directory,
            &parent.leaf,
            DELETE,
            SHARE_NO_DELETE,
            FILE_OPEN,
            0,
        ) {
            Ok(handle) => handle,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Unlinked::Missing),
            Err(error) => return Err(error.into()),
        };
        if nt::info(&handle)?.identity != expected {
            return Ok(Unlinked::Changed);
        }
        fault!(&self.hooks, CaptureUnlink).and_then(|()| nt::delete(&handle))?;
        Ok(Unlinked::Removed)
    }

    pub(super) fn ensure_dir_windows(&self, rel: &RelPath) -> Result<(), FilesHomeError> {
        self.revalidate()?;
        let mut directory = self.held.root.try_clone()?;
        let mut pinned = Vec::new();
        for name in rel.components() {
            let name = nt::entry_name(OsStr::new(name))?;
            pause!(&self.hooks, BeforeCreate);
            let (next, _) = open_directory(&directory, &name, true)?;
            pinned.push(std::mem::replace(&mut directory, next));
        }
        Ok(())
    }
}
