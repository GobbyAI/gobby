//! files_home safe I/O: a held root descriptor that every descendant operation is relative to.
//!
//! `FilesHome::hold` opens the root without following a symlink and anchors the (dev, ino) of
//! the root and of every ancestor above it. Every descendant component is opened by `openat`
//! below its parent's descriptor with `O_NOFOLLOW`. Reads admit only a regular file with one
//! link, and support exact byte ranges. Streamed writes go to a private 0600 sibling temp file
//! that is fsynced, revalidated, renamed and followed by a directory fsync. Unlink is
//! conditional on an expected (dev, ino): the name is first captured by rename into a private
//! sibling capture directory, `<parent of root>/.<root name>.gobby-capture`, which no files_home
//! path can reach.
//!
//! Writer model: the root is owned by the effective uid with mode bits `0o077` clear, and each
//! ancestor above it is owned by uid 0 or the effective uid with `0o022` clear, except that an
//! ancestor writable by group or other is accepted when it is owned by uid 0 and sticky. So only
//! processes running as the daemon's uid write under the root; of those, this module and
//! Python's paths.py helpers are in model. `ReadOnlyFilesHome::hold_readable` keeps that model
//! but lets group and other read and search the root (`0o022` clear instead of `0o077`).
//!
//! Native Windows (`files_home::windows`) holds the root by handle: each component is opened
//! relative to its parent with reparse processing disabled and kept open without delete
//! sharing, identities are the full `FILE_ID_INFO` (volume serial and 128-bit file ID), and
//! unlink deletes by disposition on a handle whose identity matched. Any other platform returns
//! [`FilesHomeError::Unsupported`].

use std::ffi::OsString;
use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

mod read_only;
pub use read_only::ReadOnlyFilesHome;
#[cfg(windows)]
pub use windows::{WindowsCacheDir, WindowsCacheStage, cache_component};

/// An object's (dev, ino), the identity every anchor and conditional unlink compares.
#[cfg(not(windows))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Identity {
    pub dev: u64,
    pub ino: u64,
}

/// On Windows, the full `FILE_ID_INFO` identity: volume serial and 128-bit file ID.
#[cfg(windows)]
pub use windows_grammar::FileId as Identity;

/// Continues enumeration of one admitted directory.
pub struct DirectoryScan {
    #[cfg(unix)]
    state: unix::DirectoryScanState,
    #[cfg(windows)]
    state: windows::DirectoryScanState,
    #[cfg(not(any(unix, windows)))]
    _private: (),
}

/// One bounded page of descendant names in filesystem order.
pub struct DirectoryPage {
    pub names: Vec<OsString>,
    pub complete: bool,
}

/// A relative descendant path: no absolute path, no empty path or component, no `.` or `..`
/// component and no NUL byte.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelPath {
    raw: String,
}

impl RelPath {
    /// Parses `raw`, refusing it with [`FilesHomeError::InvalidPath`] when it is not a plain
    /// relative descendant path.
    pub fn new(raw: &str) -> Result<Self, FilesHomeError> {
        let plain = |component: &str| !matches!(component, "" | "." | "..");
        if raw.starts_with('/') || raw.contains('\0') || !raw.split('/').all(plain) {
            return Err(FilesHomeError::InvalidPath);
        }
        Ok(Self {
            raw: raw.to_owned(),
        })
    }

    /// The path as given.
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// The path's components, each a plain non-empty name.
    #[cfg(any(unix, windows))]
    fn components(&self) -> std::str::Split<'_, char> {
        self.raw.split('/')
    }
}

/// One entry name, such as a parked entry in the capture directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RelName(String);

impl RelName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An object opened and admitted below the held root; reads go through its descriptor, never a
/// reopen by name.
#[derive(Debug)]
pub struct Admitted<T> {
    inner: T,
    identity: Identity,
    len: u64,
}

impl<T> Admitted<T> {
    /// The admitted object's (dev, ino).
    pub fn identity(&self) -> Identity {
        self.identity
    }

    /// The admitted object's size when it was admitted.
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the admitted object was empty when it was admitted.
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The admitted object itself.
    pub fn get(&self) -> &T {
        &self.inner
    }
}

/// A cancellation flag a streamed write checks between chunks.
#[derive(Debug, Default)]
pub struct Cancel(AtomicBool);

impl Cancel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Whether a published write is known durable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Durability {
    /// The file and its directory entry were fsynced.
    Complete,
    /// The rename happened but the directory fsync failed: the new object is in place and its
    /// directory entry may not survive a crash.
    Uncertain,
}

/// A published write: the admitted (dev, ino) for a later `unlink_if`, and its durability.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Published {
    pub identity: Identity,
    pub durability: Durability,
}

/// What a conditional unlink did. No object other than the expected one is ever deleted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unlinked {
    /// The expected object was removed.
    Removed,
    /// Another object held the name; it was restored there and nothing was deleted.
    Changed,
    /// Another object held the name and a third took the name before it could be restored; the
    /// captured object stays parked in the capture directory under `parked`.
    Conflict { parked: RelName },
    /// Nothing held the name.
    Missing,
}

/// The `unlink_if` step that failed after the capture rename.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureStep {
    Stat,
    Unlink,
    Restore,
    /// `remove_tree_if`, removing the captured tree's descendants.
    TreeRemove,
}

/// Why `hold` refused a root.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Untrusted {
    /// The root is missing, a symlink or not a directory.
    NotDirectory,
    /// The root is not owned by the effective uid.
    RootOwner,
    /// The root has group or other mode bits.
    RootMode,
    /// An ancestor is owned by neither uid 0 nor the effective uid.
    AncestorOwner,
    /// An ancestor is writable by group or other without being root-owned and sticky.
    AncestorWritable,
}

/// A files_home refusal or failure.
#[derive(Debug, thiserror::Error)]
pub enum FilesHomeError {
    #[error(
        "files_home descendant I/O is unsupported on native Windows; run the daemon under WSL 2 \
         or use remote mode"
    )]
    Unsupported,
    #[error("files_home root is not trusted: {0:?}")]
    Untrusted(Untrusted),
    #[error("files_home root or ancestor identity changed")]
    IdentityChanged,
    #[error("descendant path must be a relative path")]
    InvalidPath,
    #[error("files_home descendant is a symlink")]
    Symlink,
    #[error("files_home descendant is not a regular file")]
    NotRegular,
    #[error("files_home descendant has more than one link")]
    HardLinked,
    #[error("byte range is outside the admitted object")]
    Range,
    #[error("streamed write exceeded its limit")]
    LimitExceeded,
    #[error("streamed write was cancelled")]
    Cancelled,
    #[error("the published name no longer names the written object")]
    Replaced,
    #[error("the published directory moved after revalidation")]
    Moved { durability: Durability },
    #[error("the capture directory is unavailable")]
    CaptureUnavailable,
    #[error("conditional unlink failed at {step:?} after capture")]
    AfterCapture {
        step: CaptureStep,
        parked: Option<RelName>,
        restored: bool,
    },
    #[error("staging cleanup failed after {cause}: {cleanup}")]
    StageCleanup {
        cause: Box<FilesHomeError>,
        cleanup: Box<FilesHomeError>,
    },
    #[error("files_home I/O failed: {0}")]
    Io(#[from] std::io::Error),
}

impl FilesHomeError {
    /// A diagnostic class that carries no file names or underlying error text.
    pub fn class(&self) -> &'static str {
        match self {
            Self::Unsupported => "unsupported",
            Self::Untrusted(_) => "untrusted",
            Self::IdentityChanged => "identity_changed",
            Self::InvalidPath => "invalid_path",
            Self::Symlink => "symlink",
            Self::NotRegular => "not_regular",
            Self::HardLinked => "hard_linked",
            Self::Range => "range",
            Self::LimitExceeded => "limit_exceeded",
            Self::Cancelled => "cancelled",
            Self::Replaced => "replaced",
            Self::Moved { .. } => "moved",
            Self::CaptureUnavailable => "capture_unavailable",
            Self::AfterCapture { .. } => "after_capture",
            Self::StageCleanup { .. } => "stage_cleanup",
            Self::Io(_) => "io",
        }
    }
}

/// The per-instance test hook slot; nothing outside tests.
#[cfg(all(test, any(unix, windows)))]
type Hooks = hook::Slot;
#[cfg(all(not(test), any(unix, windows)))]
type Hooks = NoHooks;

/// Outside tests an instance carries no hook.
#[cfg(all(not(test), any(unix, windows)))]
#[derive(Default)]
struct NoHooks;

/// Runs the test hook at `$point` and yields the system-call fault it injects, if any, as an
/// `io::Result<()>`. Outside tests it is `Ok(())`.
#[cfg(any(unix, windows))]
macro_rules! fault {
    ($hooks:expr, $point:ident) => {{
        #[cfg(test)]
        let injected =
            match $crate::files_home::hook::fire($hooks, $crate::files_home::hook::Point::$point) {
                $crate::files_home::hook::Action::Fail(error) => Err(error),
                _ => Ok(()),
            };
        #[cfg(not(test))]
        let injected: std::io::Result<()> = {
            let _ = $hooks;
            Ok(())
        };
        injected
    }};
}

/// Runs the test hook at `$point`, a swap point with no system call to fail. Outside tests it
/// does nothing.
#[cfg(any(unix, windows))]
macro_rules! pause {
    ($hooks:expr, $point:ident) => {{
        #[cfg(test)]
        let _ = $crate::files_home::hook::fire($hooks, $crate::files_home::hook::Point::$point);
        #[cfg(not(test))]
        let _ = $hooks;
    }};
}

#[cfg(unix)]
pub(crate) mod export_unix;
pub mod held_folder;
#[cfg(unix)]
pub(crate) mod sys;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
pub(crate) mod windows;
#[cfg(any(windows, test))]
mod windows_grammar;
#[cfg(all(unix, feature = "route-family"))]
pub(crate) use unix::check_ancestor;

/// The named account's home from the passwd database, as Python's `expanduser` reads `~name`;
/// `None` when the account has no entry. No environment variable is consulted.
#[cfg(unix)]
pub fn named_account_home(name: &str) -> Option<std::path::PathBuf> {
    use std::os::unix::ffi::OsStringExt as _;
    export_unix::account_home(Some(name.as_bytes()))
        .map(|home| std::path::PathBuf::from(std::ffi::OsString::from_vec(home)))
}

/// A held files_home root, owned per operation.
pub struct FilesHome {
    #[cfg(unix)]
    held: unix::Held,
    #[cfg(windows)]
    held: windows::Held,
    parked: Vec<RelName>,
    #[cfg(any(unix, windows))]
    hooks: Hooks,
}

impl std::fmt::Debug for FilesHome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut out = f.debug_struct("FilesHome");
        #[cfg(any(unix, windows))]
        out.field("held", &self.held);
        out.field("parked", &self.parked).finish_non_exhaustive()
    }
}

impl FilesHome {
    /// Holds `path` as the root after checking the writer boundary, and creates or holds the
    /// sibling capture directory.
    pub fn hold(path: &Path) -> Result<Self, FilesHomeError> {
        #[cfg(unix)]
        {
            Self::hold_with(path, true, false, Hooks::default())
        }
        #[cfg(windows)]
        {
            Self::hold_with(path, true, false, Hooks::default())
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = path;
            Err(FilesHomeError::Unsupported)
        }
    }

    /// Holds the resolved checkout directory for archive restoration.
    /// Checkout access follows filesystem permissions and needs no unlink capture.
    #[cfg(unix)]
    pub fn hold_archive_project(path: &Path) -> Result<Self, FilesHomeError> {
        let hooks = Hooks::default();
        let resolved = std::fs::canonicalize(path)?;
        let (held, parked) = unix::hold(&resolved, false, unix::Admission::Project, &hooks)?;
        Ok(Self {
            held,
            parked,
            hooks,
        })
    }

    /// `hold` that, without `capture`, neither opens nor creates the capture directory. With
    /// `readable`, group and other may read and search the root, never write it; Windows has
    /// no mode test, so there it changes nothing.
    #[cfg(any(unix, windows))]
    fn hold_with(
        path: &Path,
        capture: bool,
        readable: bool,
        hooks: Hooks,
    ) -> Result<Self, FilesHomeError> {
        #[cfg(unix)]
        let (held, parked) = unix::hold(
            path,
            capture,
            if readable {
                unix::Admission::Readable
            } else {
                unix::Admission::Private
            },
            &hooks,
        )?;
        #[cfg(windows)]
        let (held, parked) = {
            let _ = readable;
            windows::hold(path, false, &[], false, capture)?
        };
        Ok(Self {
            held,
            parked,
            hooks,
        })
    }

    /// Holds the export directory `anchor/suffix…` through the export walk
    /// (`files_home::export_unix`), creating the anchor and its missing ancestors only when
    /// `create_anchor`. The held instance has no capture directory.
    pub(crate) fn hold_export(
        anchor: &Path,
        create_anchor: bool,
        suffix: &[&str],
    ) -> Result<Self, FilesHomeError> {
        #[cfg(unix)]
        {
            Self::hold_export_with(anchor, create_anchor, suffix, Hooks::default())
        }
        #[cfg(windows)]
        {
            Self::hold_export_with(anchor, create_anchor, suffix, Hooks::default())
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (anchor, create_anchor, suffix);
            Err(FilesHomeError::Unsupported)
        }
    }

    #[cfg(any(unix, windows))]
    fn hold_export_with(
        anchor: &Path,
        create_anchor: bool,
        suffix: &[&str],
        hooks: Hooks,
    ) -> Result<Self, FilesHomeError> {
        #[cfg(unix)]
        let (held, parked) = export_unix::hold_export(anchor, create_anchor, suffix, &hooks)?;
        #[cfg(windows)]
        let (held, parked) = windows::hold(anchor, create_anchor, suffix, true, true)?;
        Ok(Self {
            held,
            parked,
            hooks,
        })
    }

    /// Entries left in the capture directory by an interrupted `unlink_if`, as `hold` found them.
    pub fn parked(&self) -> &[RelName] {
        &self.parked
    }

    /// Opens `rel` for reading and admits it only when it is a regular file with one link.
    pub fn open_read(&self, rel: &RelPath) -> Result<Admitted<File>, FilesHomeError> {
        #[cfg(unix)]
        {
            self.open_read_unix(rel)
        }
        #[cfg(windows)]
        {
            self.open_read_windows(rel)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = rel;
            Err(FilesHomeError::Unsupported)
        }
    }

    /// Copies exactly `range` of the admitted file into `out` and returns the byte count.
    pub fn read_range(
        &self,
        file: &Admitted<File>,
        range: Range<u64>,
        out: &mut impl Write,
    ) -> Result<u64, FilesHomeError> {
        #[cfg(unix)]
        {
            unix::read_range(file, range, out)
        }
        #[cfg(windows)]
        {
            windows::read_range(file, range, out)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (file, range, out);
            Err(FilesHomeError::Unsupported)
        }
    }

    /// Streams `src` into `rel`, at most `limit` bytes, through a 0600 sibling temp file.
    pub fn write_stream(
        &self,
        rel: &RelPath,
        src: impl Read,
        limit: u64,
        cancel: &Cancel,
    ) -> Result<Published, FilesHomeError> {
        #[cfg(unix)]
        {
            self.write_stream_unix(rel, src, limit, cancel)
        }
        #[cfg(windows)]
        {
            self.write_stream_impl(
                rel,
                src,
                limit,
                cancel,
                None::<fn(Identity) -> Result<(), FilesHomeError>>,
            )
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (rel, src, limit, cancel);
            Err(FilesHomeError::Unsupported)
        }
    }

    /// Streams to a private file and syncs it before calling `before_publish` with its identity.
    ///
    /// Use the callback to persist metadata needed to recover the published file. If the
    /// callback fails, publication stops and its error is returned. The callback must sync
    /// any metadata it needs to survive an interruption.
    pub fn write_stream_before_publish(
        &self,
        rel: &RelPath,
        src: impl Read,
        limit: u64,
        cancel: &Cancel,
        before_publish: impl FnOnce(Identity) -> Result<(), FilesHomeError>,
    ) -> Result<Published, FilesHomeError> {
        #[cfg(unix)]
        {
            self.write_stream_impl(rel, src, limit, cancel, Some(before_publish), None)
        }
        #[cfg(windows)]
        {
            self.write_stream_impl(rel, src, limit, cancel, Some(before_publish))
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (rel, src, limit, cancel, before_publish);
            Err(FilesHomeError::Unsupported)
        }
    }

    /// Unlinks `rel` only when it still names the object `expected` identifies.
    pub fn unlink_if(&self, rel: &RelPath, expected: Identity) -> Result<Unlinked, FilesHomeError> {
        #[cfg(unix)]
        {
            self.unlink_if_unix(rel, expected)
        }
        #[cfg(windows)]
        {
            self.unlink_if_windows(rel, expected)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (rel, expected);
            Err(FilesHomeError::Unsupported)
        }
    }

    /// The regular file at `rel`, opened without following a symlink and held open, or `None`
    /// when nothing holds the name. A symlink or other non-regular entry is refused and left in
    /// place.
    pub(crate) fn observe(&self, rel: &RelPath) -> Result<Option<Admitted<File>>, FilesHomeError> {
        #[cfg(unix)]
        {
            self.observe_unix(rel)
        }
        #[cfg(windows)]
        {
            self.observe_windows(rel)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = rel;
            Err(FilesHomeError::Unsupported)
        }
    }

    /// Opens or creates every directory of `rel` below the root, each created 0700.
    pub fn ensure_dir(&self, rel: &RelPath) -> Result<(), FilesHomeError> {
        #[cfg(unix)]
        {
            self.ensure_dir_unix(rel)
        }
        #[cfg(windows)]
        {
            self.ensure_dir_windows(rel)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = rel;
            Err(FilesHomeError::Unsupported)
        }
    }

    /// Opens a descendant directory without following symlinks.
    pub fn scan_directory(&self, rel: &RelPath) -> Result<DirectoryScan, FilesHomeError> {
        #[cfg(unix)]
        {
            self.scan_directory_unix(rel)
                .map(|state| DirectoryScan { state })
        }
        #[cfg(windows)]
        {
            self.scan_directory_windows(rel)
                .map(|state| DirectoryScan { state })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = rel;
            Err(FilesHomeError::Unsupported)
        }
    }

    /// Reads at most `limit` names. A full page may require a further read to confirm EOF.
    /// Discard the scan after an error. Entries can change between calls.
    pub fn next_directory_page(
        &self,
        scan: &mut DirectoryScan,
        limit: NonZeroUsize,
    ) -> Result<DirectoryPage, FilesHomeError> {
        #[cfg(unix)]
        {
            self.next_directory_page_unix(&mut scan.state, limit)
        }
        #[cfg(windows)]
        {
            self.next_directory_page_windows(&mut scan.state, limit)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (scan, limit);
            Err(FilesHomeError::Unsupported)
        }
    }

    /// The identity of the held root itself, whatever its path names by now.
    #[cfg(any(unix, windows))]
    pub fn root_identity(&self) -> Identity {
        #[cfg(unix)]
        {
            self.held.root_anchor.identity
        }
        #[cfg(windows)]
        {
            self.held.root_identity
        }
    }

    /// Opens the held root itself for enumeration, through an independent descriptor; pages
    /// come from [`Self::next_directory_page`].
    pub fn scan_root(&self) -> Result<DirectoryScan, FilesHomeError> {
        #[cfg(unix)]
        {
            self.scan_root_unix().map(|state| DirectoryScan { state })
        }
        #[cfg(windows)]
        {
            self.scan_root_windows()
                .map(|state| DirectoryScan { state })
        }
        #[cfg(not(any(unix, windows)))]
        {
            Err(FilesHomeError::Unsupported)
        }
    }

    /// The identity of the descendant directory at `rel`, opened without following a
    /// symlink. A symlink or non-directory is refused.
    pub fn dir_identity(&self, rel: &RelPath) -> Result<Identity, FilesHomeError> {
        #[cfg(unix)]
        {
            self.dir_identity_unix(rel)
        }
        #[cfg(windows)]
        {
            self.dir_identity_windows(rel)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = rel;
            Err(FilesHomeError::Unsupported)
        }
    }

    /// Removes the directory tree at `rel` only when its root is the directory `expected`
    /// identifies. The root is captured first, as `unlink_if` does: another object is
    /// restored (`Changed`) or parked (`Conflict`). The tree is then emptied bottom-up through
    /// held descriptors, never following a symlink or crossing a device. A failure before any
    /// removal restores the tree; after one, the partial tree stays parked and the error names
    /// it with `CaptureStep::TreeRemove`. A symlink or non-directory root is refused.
    pub fn remove_tree_if(
        &self,
        rel: &RelPath,
        expected: Identity,
    ) -> Result<Unlinked, FilesHomeError> {
        #[cfg(unix)]
        {
            self.remove_tree_if_unix(rel, expected)
        }
        #[cfg(windows)]
        {
            self.remove_tree_if_windows(rel, expected)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (rel, expected);
            Err(FilesHomeError::Unsupported)
        }
    }

    /// Removes a reserved directory from an owner-controlled root that permits reads by
    /// other users. The root and its ancestors still pass ownership and write-mode checks.
    #[cfg(unix)]
    pub fn remove_owned_child_tree(
        root: &Path,
        rel: &RelPath,
        expected: Identity,
    ) -> Result<Unlinked, FilesHomeError> {
        Self::hold_with(root, true, true, Hooks::default())?.remove_tree_if(rel, expected)
    }
}

/// Streams `src` into `file` in chunks, refusing past `limit` bytes or once `cancel` is set, then
/// syncs it.
#[cfg(any(unix, windows))]
fn stream_into(
    file: &mut File,
    mut src: impl Read,
    limit: u64,
    cancel: &Cancel,
    hooks: &Hooks,
) -> Result<(), FilesHomeError> {
    let mut buffer = vec![0; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        if cancel.is_cancelled() {
            return Err(FilesHomeError::Cancelled);
        }
        let read = match src.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        total += read as u64;
        if total > limit {
            return Err(FilesHomeError::LimitExceeded);
        }
        file.write_all(&buffer[..read])?;
    }
    if cancel.is_cancelled() {
        return Err(FilesHomeError::Cancelled);
    }
    fault!(hooks, FileSync)?;
    file.sync_all()?;
    Ok(())
}

/// Test-only fault and swap points, set per held instance.
#[cfg(test)]
pub mod hook {
    /// Where a hook fires.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Point {
        /// `hold` has fstat'd an ancestor of the root, from `/` down to the root's parent.
        HoldAncestor,
        /// `hold` has fstat'd the root.
        HoldRoot,
        /// `hold` has fstat'd the capture directory.
        HoldCapture,
        /// `unlink_if`, before the capture rename.
        BeforeCapture,
        /// `unlink_if`, after the capture rename and before the `fstatat` of the captured entry.
        AfterCapture,
        /// `unlink_if`, the `fstatat` of the captured entry.
        CaptureStat,
        /// `unlink_if`, the `unlinkat` of the captured entry.
        CaptureUnlink,
        /// `unlink_if`, the no-replace restore rename.
        CaptureRestore,
        /// `write_stream`, after the temp fsync and before revalidation.
        BeforeRevalidate,
        /// `write_stream`, after revalidation and before `renameat`.
        AfterRevalidate,
        /// `write_stream`, after `renameat` and before the directory fsync.
        AfterRename,
        /// `write_stream`, the directory fsync.
        DirectorySync,
        /// `write_stream`, the `fstat` of the written file.
        WrittenStat,
        /// `ensure_dir`, after a component's open found no entry and before its `mkdirat`.
        BeforeCreate,
        /// The export walk has fstat'd its anchor (the checkout or the Gobby home).
        ExportAnchor,
        /// The export walk has fstat'd a suffix component below its anchor; once per component.
        ExportComponent,
        /// Export publication, the staged file's `sync_all`, after its bytes are written.
        FileSync,
        /// Export publication, the sync of each directory link the walk created.
        CreatedDirectorySync,
        /// `remove_tree_if`, before each descendant's `unlinkat` in the captured tree.
        TreeRemove,
    }

    /// What the operation does at a point.
    #[derive(Debug)]
    pub enum Action {
        /// Carry on.
        Proceed,
        /// Treat the system call at this point as failed with this error.
        Fail(std::io::Error),
        /// At `HoldRoot`: read the root's owner as a uid other than the effective uid. At
        /// `HoldAncestor`: read that ancestor's owner as a uid that is neither 0 nor the
        /// effective uid. At `ExportAnchor` and `ExportComponent`: read that directory's owner
        /// as a uid other than the effective uid.
        ForeignOwner,
        /// At `HoldAncestor`: read that ancestor as owned by a non-zero effective uid. The real
        /// effective uid is used unless it is 0; then a stand-in non-zero uid is both the owner
        /// and the effective uid for that ancestor's check, so the rule for an ancestor a
        /// non-root effective uid owns applies under any uid.
        EffectiveOwner,
        /// At `HoldCapture`: read the capture directory's device as another device.
        ForeignDevice,
    }

    /// A hook: called at every point, it returns the action to take.
    pub type Hook = Box<dyn FnMut(Point) -> Action + Send>;

    /// Where a held instance keeps its hook.
    pub type Slot = std::sync::Mutex<Option<Hook>>;

    /// Calls the hook in `slot` at `point`; with no hook the operation proceeds. A hook that
    /// panics poisons the slot, and the poisoned hook still runs on later points.
    pub fn fire(slot: &Slot, point: Point) -> Action {
        let mut guard = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match guard.as_mut() {
            Some(hook) => hook(point),
            None => Action::Proceed,
        }
    }

    impl super::FilesHome {
        /// `hold` with `hook` firing during the hold and on every later operation.
        pub fn hold_hooked(
            path: &std::path::Path,
            hook: Hook,
        ) -> Result<Self, super::FilesHomeError> {
            #[cfg(any(unix, windows))]
            {
                Self::hold_with(path, true, false, std::sync::Mutex::new(Some(hook)))
            }
            #[cfg(not(any(unix, windows)))]
            {
                let _ = hook;
                Self::hold(path)
            }
        }

        /// `hold_export` with `hook` firing during the export walk and on every later
        /// operation.
        pub(crate) fn hold_export_hooked(
            anchor: &std::path::Path,
            create_anchor: bool,
            suffix: &[&str],
            hook: Hook,
        ) -> Result<Self, super::FilesHomeError> {
            #[cfg(any(unix, windows))]
            {
                Self::hold_export_with(
                    anchor,
                    create_anchor,
                    suffix,
                    std::sync::Mutex::new(Some(hook)),
                )
            }
            #[cfg(not(any(unix, windows)))]
            {
                let _ = hook;
                Self::hold_export(anchor, create_anchor, suffix)
            }
        }

        /// Replaces this instance's hook.
        pub fn set_hook(&mut self, hook: Hook) {
            #[cfg(any(unix, windows))]
            {
                *self
                    .hooks
                    .get_mut()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hook);
            }
            #[cfg(not(any(unix, windows)))]
            {
                let _ = hook;
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests;

#[cfg(all(test, unix))]
mod scan_tests;

#[cfg(all(test, windows))]
mod windows_tests;
