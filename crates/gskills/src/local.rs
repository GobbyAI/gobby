//! The dormant boundary for effects on a selected project checkout.
//!
//! The checkout directory's identity is pinned when it is opened, and the checkout itself
//! may not be a link. Each effect opens that directory again, checks the identity and
//! walks to the selected file from its handle without following links. A component
//! swapped after selection, even for an in-root link, refuses the effect before any byte
//! is read or written. A write stages the new content beside the file and renames it over
//! the selected name, so a failed write leaves the prior content in place.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use uuid::Uuid;

/// Python `skills/limits.py` `MAX_LOADED_FILE_BYTES`.
pub const MAX_LOADED_FILE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectTarget {
    Standalone,
    NodeLocal,
    UnavailableNode,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LocalEffectError {
    ForeignProject,
    NodeUnavailable,
    UnsafePath,
    IdentityChanged,
    TooLarge,
    Io(io::ErrorKind),
}

impl std::fmt::Display for LocalEffectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ForeignProject => f.write_str("Selected checkout belongs to another project"),
            Self::NodeUnavailable => f.write_str("Selected node is unavailable"),
            Self::UnsafePath => f.write_str("Path is outside the selected checkout"),
            Self::IdentityChanged => f.write_str("Selected file identity changed"),
            Self::TooLarge => write!(f, "File exceeds {MAX_LOADED_FILE_BYTES} byte limit"),
            Self::Io(kind) => write!(f, "Local file effect failed: {kind}"),
        }
    }
}

impl std::error::Error for LocalEffectError {}

impl From<io::Error> for LocalEffectError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.kind())
    }
}

/// (device, inode) of an opened entry.
type Identity = (u64, u64);

#[derive(Debug)]
pub struct LocalRoot {
    path: PathBuf,
    identity: Identity,
}

/// A file chosen below a [`LocalRoot`]. A write replaces the file, so the selection is
/// spent by it: select again before a later effect.
#[derive(Debug)]
pub struct SelectedFile {
    names: Vec<OsString>,
    identities: Vec<Identity>,
}

/// Why a walk from the root stopped.
enum Stop {
    /// The entry was a link, the wrong kind, or not the recorded identity.
    Refused,
    Io(io::Error),
}

impl From<io::Error> for Stop {
    fn from(error: io::Error) -> Self {
        if sys::is_entry_refusal(&error) {
            Self::Refused
        } else {
            Self::Io(error)
        }
    }
}

/// The selected file opened read-only, and the directory that holds it.
struct Reached {
    parent: File,
    file: File,
    identities: Vec<Identity>,
}

impl LocalRoot {
    /// Admit a checkout for local effects. Scope and target are refused before any
    /// filesystem access, and an unavailable node never falls back to a hub-side path.
    pub fn open(
        caller_project: Uuid,
        checkout_project: Uuid,
        target: EffectTarget,
        checkout: &Path,
    ) -> Result<Self, LocalEffectError> {
        if caller_project != checkout_project {
            return Err(LocalEffectError::ForeignProject);
        }
        match target {
            EffectTarget::UnavailableNode => Err(LocalEffectError::NodeUnavailable),
            EffectTarget::Standalone | EffectTarget::NodeLocal => {
                let directory = sys::open_root(checkout).map_err(|error| {
                    if sys::is_entry_refusal(&error) {
                        LocalEffectError::UnsafePath
                    } else {
                        error.into()
                    }
                })?;
                let (identity, is_dir) = sys::identity(&directory)?;
                if !is_dir {
                    return Err(LocalEffectError::UnsafePath);
                }
                Ok(Self {
                    path: checkout.to_owned(),
                    identity,
                })
            }
        }
    }

    /// Select a regular file below the root. Every component must be a real directory
    /// entry: empty and absolute paths, `.`, `..` and links are refused.
    pub fn select_file(&self, relative: &Path) -> Result<SelectedFile, LocalEffectError> {
        let mut names = Vec::new();
        for component in relative.components() {
            match component {
                Component::Normal(name) => names.push(name.to_owned()),
                _ => return Err(LocalEffectError::UnsafePath),
            }
        }
        if names.is_empty() {
            return Err(LocalEffectError::UnsafePath);
        }
        match self.walk(&names, None) {
            Ok(reached) => Ok(SelectedFile {
                names,
                identities: reached.identities,
            }),
            Err(Stop::Refused) => Err(LocalEffectError::UnsafePath),
            Err(Stop::Io(error)) => Err(error.into()),
        }
    }

    /// Read at most [`MAX_LOADED_FILE_BYTES`] from the selected file.
    pub fn read(&self, file: &SelectedFile) -> Result<Vec<u8>, LocalEffectError> {
        let reached = self.reopen(file)?;
        let mut bytes = Vec::new();
        reached
            .file
            .take(MAX_LOADED_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_LOADED_FILE_BYTES {
            return Err(LocalEffectError::TooLarge);
        }
        Ok(bytes)
    }

    /// Replace the selected file's content. The new content is staged in the file's
    /// directory with the file's permissions, synced, then exchanged atomically with the
    /// selected name. The entry exchanged out must be the selected file; otherwise it is
    /// exchanged back and the write is refused. On any failure the stage is removed and the
    /// prior entry is left in place.
    pub fn write(&self, file: &SelectedFile, data: &[u8]) -> Result<(), LocalEffectError> {
        if data.len() > MAX_LOADED_FILE_BYTES {
            return Err(LocalEffectError::TooLarge);
        }
        let reached = self.reopen(file)?;
        let name = file.names.last().ok_or(LocalEffectError::UnsafePath)?;
        if sys::replace(&reached.parent, &reached.file, name, data)? {
            Ok(())
        } else {
            Err(LocalEffectError::IdentityChanged)
        }
    }

    /// Any failure to reach the recorded entries again means the selection no longer holds.
    fn reopen(&self, file: &SelectedFile) -> Result<Reached, LocalEffectError> {
        self.walk(&file.names, Some(&file.identities))
            .map_err(|_| LocalEffectError::IdentityChanged)
    }

    /// Walk `names` from a freshly opened root. With `expected`, every opened entry must
    /// carry the identity recorded at selection.
    fn walk(&self, names: &[OsString], expected: Option<&[Identity]>) -> Result<Reached, Stop> {
        let mut parent = sys::open_root(&self.path)?;
        if sys::identity(&parent)?.0 != self.identity {
            return Err(Stop::Refused);
        }
        let mut identities = Vec::with_capacity(names.len());
        for (index, name) in names.iter().enumerate() {
            let last = index + 1 == names.len();
            let next = sys::open_at(&parent, name)?;
            let (identity, is_dir) = sys::identity(&next)?;
            let kind_ok = if last {
                sys::is_regular(&next)?
            } else {
                is_dir
            };
            if !kind_ok || expected.is_some_and(|recorded| recorded.get(index) != Some(&identity)) {
                return Err(Stop::Refused);
            }
            identities.push(identity);
            if last {
                return Ok(Reached {
                    parent,
                    file: next,
                    identities,
                });
            }
            parent = next;
        }
        Err(Stop::Refused)
    }
}

#[cfg(unix)]
mod sys {
    use std::ffi::{OsStr, OsString};
    use std::fs::{File, Permissions};
    use std::io::{self, Write};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::Path;
    use std::sync::atomic::{AtomicU64, Ordering};

    use rustix::fs::{AtFlags, Mode, OFlags, RenameFlags};
    use rustix::io::Errno;

    use super::Identity;

    const STAGE_ATTEMPTS: usize = 16;
    static STAGE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

    /// Named points inside [`replace`] where a unit test acts on the directory.
    #[cfg(test)]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum Point {
        /// The staged bytes are synced and the target was checked; publication is next.
        BeforeRename,
    }

    #[cfg(test)]
    type Hook = Box<dyn FnMut(Point)>;

    #[cfg(test)]
    thread_local! {
        pub(super) static HOOK: std::cell::RefCell<Option<Hook>> =
            const { std::cell::RefCell::new(None) };
    }

    #[cfg(test)]
    fn reach(point: Point) {
        HOOK.with_borrow_mut(|hook| {
            if let Some(hook) = hook {
                hook(point);
            }
        });
    }

    pub(super) fn open_root(path: &Path) -> io::Result<File> {
        // The checkout path comes from the project record. Links above the checkout, such
        // as /var on macOS, resolve once here. The checkout entry itself is opened by name
        // from its parent without following a link, so a trailing `/` or `/.` cannot
        // resolve a linked checkout, and the directory's identity is what is pinned.
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(Errno::NOTDIR.into());
        };
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let parent = rustix::fs::open(parent, flags, Mode::empty())?;
        Ok(File::from(rustix::fs::openat(
            &parent,
            name,
            flags | OFlags::NOFOLLOW,
            Mode::empty(),
        )?))
    }

    pub(super) fn open_at(directory: &File, name: &OsStr) -> io::Result<File> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        Ok(File::from(rustix::fs::openat(
            directory,
            name,
            flags,
            Mode::empty(),
        )?))
    }

    pub(super) fn identity(file: &File) -> io::Result<(Identity, bool)> {
        let metadata = file.metadata()?;
        Ok(((metadata.dev(), metadata.ino()), metadata.is_dir()))
    }

    pub(super) fn is_regular(file: &File) -> io::Result<bool> {
        Ok(file.metadata()?.file_type().is_file())
    }

    /// A link refused by `O_NOFOLLOW` (ELOOP) and a file where a directory was expected
    /// (ENOTDIR) refuse the entry. They are not I/O faults.
    pub(super) fn is_entry_refusal(error: &io::Error) -> bool {
        error.raw_os_error().is_some_and(|code| {
            [Errno::LOOP, Errno::NOTDIR]
                .iter()
                .any(|refused| refused.raw_os_error() == code)
        })
    }

    /// Stage `data` beside `name` in `directory` and exchange it with `name`. Returns false
    /// when the exchanged-out entry is not `current`; that entry is then exchanged back.
    pub(super) fn replace(
        directory: &File,
        current: &File,
        name: &OsStr,
        data: &[u8],
    ) -> io::Result<bool> {
        let (expected, _) = identity(current)?;
        let mode = current.metadata()?.mode() & 0o7777;
        let (stage, mut staged) = create_stage(directory, name)?;
        let remove_stage = || {
            let _ = rustix::fs::unlinkat(directory, &stage, AtFlags::empty());
        };
        let exchange =
            || rustix::fs::renameat_with(directory, &stage, directory, name, RenameFlags::EXCHANGE);
        let prepared = staged
            .set_permissions(Permissions::from_mode(mode))
            .and_then(|()| staged.write_all(data))
            .and_then(|()| staged.sync_all())
            .and_then(|()| {
                #[cfg(test)]
                reach(Point::BeforeRename);
                Ok(exchange()?)
            });
        if let Err(error) = prepared {
            remove_stage();
            return Err(error);
        }
        let displaced = open_at(directory, &stage).and_then(|entry| identity(&entry));
        if matches!(displaced, Ok((found, false)) if found == expected) {
            // The displaced entry is the prior file; the new content is in place.
            remove_stage();
            return Ok(true);
        }
        // Return the foreign entry to its name, then drop the staged content.
        exchange()?;
        remove_stage();
        Ok(false)
    }

    fn create_stage(directory: &File, name: &OsStr) -> io::Result<(OsString, File)> {
        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        for _ in 0..STAGE_ATTEMPTS {
            let mut stage = OsString::from(".");
            stage.push(name);
            stage.push(format!(
                ".{}.{}.stage",
                std::process::id(),
                STAGE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            match rustix::fs::openat(directory, &stage, flags, Mode::RUSR | Mode::WUSR) {
                Ok(descriptor) => return Ok((stage, File::from(descriptor))),
                Err(Errno::EXIST) => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err(io::Error::from(io::ErrorKind::AlreadyExists))
    }
}

#[cfg(not(unix))]
mod sys {
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io;
    use std::path::Path;

    use super::Identity;

    fn unsupported() -> io::Error {
        io::Error::from(io::ErrorKind::Unsupported)
    }

    pub(super) fn open_root(_path: &Path) -> io::Result<File> {
        Err(unsupported())
    }

    pub(super) fn open_at(_directory: &File, _name: &OsStr) -> io::Result<File> {
        Err(unsupported())
    }

    pub(super) fn identity(_file: &File) -> io::Result<(Identity, bool)> {
        Err(unsupported())
    }

    pub(super) fn is_regular(_file: &File) -> io::Result<bool> {
        Err(unsupported())
    }

    pub(super) fn is_entry_refusal(_error: &io::Error) -> bool {
        false
    }

    pub(super) fn replace(
        _directory: &File,
        _current: &File,
        _name: &OsStr,
        _data: &[u8],
    ) -> io::Result<bool> {
        Err(unsupported())
    }
}

#[cfg(all(test, unix))]
#[path = "local/tests.rs"]
mod tests;
