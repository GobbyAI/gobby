//! The dormant boundary for effects on a selected project checkout.
//!
//! The checkout directory's identity is pinned when it is opened. Each effect opens that
//! directory again, checks the identity and walks to the selected file from its handle
//! without following links. A component swapped after selection, even for an in-root
//! link, refuses the effect before any byte is read or written.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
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
                let (identity, is_dir) = sys::identity(&sys::open_root(checkout)?)?;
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
        match self.walk(&names, None, false) {
            Ok((_, identities)) => Ok(SelectedFile { names, identities }),
            Err(Stop::Refused) => Err(LocalEffectError::UnsafePath),
            Err(Stop::Io(error)) => Err(error.into()),
        }
    }

    /// Read at most [`MAX_LOADED_FILE_BYTES`] from the selected file.
    pub fn read(&self, file: &SelectedFile) -> Result<Vec<u8>, LocalEffectError> {
        let opened = self.reopen(file, false)?;
        let mut bytes = Vec::new();
        opened
            .take(MAX_LOADED_FILE_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_LOADED_FILE_BYTES {
            return Err(LocalEffectError::TooLarge);
        }
        Ok(bytes)
    }

    /// Replace the selected file's content in place. The file is truncated only after its
    /// identity is confirmed on the opened descriptor.
    pub fn write(&self, file: &SelectedFile, data: &[u8]) -> Result<(), LocalEffectError> {
        if data.len() > MAX_LOADED_FILE_BYTES {
            return Err(LocalEffectError::TooLarge);
        }
        let mut opened = self.reopen(file, true)?;
        opened.set_len(0)?;
        opened.write_all(data)?;
        opened.flush()?;
        Ok(())
    }

    /// Any failure to reach the recorded entries again means the selection no longer holds.
    fn reopen(&self, file: &SelectedFile, write: bool) -> Result<File, LocalEffectError> {
        self.walk(&file.names, Some(&file.identities), write)
            .map(|(opened, _)| opened)
            .map_err(|_| LocalEffectError::IdentityChanged)
    }

    /// Walk `names` from a freshly opened root. With `expected`, every opened entry must
    /// carry the identity recorded at selection.
    fn walk(
        &self,
        names: &[OsString],
        expected: Option<&[Identity]>,
        write: bool,
    ) -> Result<(File, Vec<Identity>), Stop> {
        let mut current = sys::open_root(&self.path)?;
        if sys::identity(&current)?.0 != self.identity {
            return Err(Stop::Refused);
        }
        let mut identities = Vec::with_capacity(names.len());
        for (index, name) in names.iter().enumerate() {
            let last = index + 1 == names.len();
            let next = sys::open_at(&current, name, last && write)?;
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
            current = next;
        }
        Ok((current, identities))
    }
}

#[cfg(unix)]
mod sys {
    use std::ffi::OsStr;
    use std::fs::File;
    use std::io;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    use rustix::fs::{Mode, OFlags};
    use rustix::io::Errno;

    use super::Identity;

    pub(super) fn open_root(path: &Path) -> io::Result<File> {
        // The checkout path comes from the project record. Links above it, such as /var
        // on macOS, resolve once here, and the directory's identity is what is pinned.
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        Ok(File::from(rustix::fs::open(path, flags, Mode::empty())?))
    }

    pub(super) fn open_at(directory: &File, name: &OsStr, write: bool) -> io::Result<File> {
        let access = if write {
            OFlags::WRONLY
        } else {
            OFlags::RDONLY
        };
        let flags = access | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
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

    /// A link refused by `O_NOFOLLOW` (ELOOP), a directory opened for writing (EISDIR) and
    /// a file where a directory was expected (ENOTDIR) refuse the entry. They are not I/O
    /// faults.
    pub(super) fn is_entry_refusal(error: &io::Error) -> bool {
        error.raw_os_error().is_some_and(|code| {
            [Errno::LOOP, Errno::ISDIR, Errno::NOTDIR]
                .iter()
                .any(|refused| refused.raw_os_error() == code)
        })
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

    pub(super) fn open_at(_directory: &File, _name: &OsStr, _write: bool) -> io::Result<File> {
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
}
