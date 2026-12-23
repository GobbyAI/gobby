use std::fs::File;
use std::io::Write;
use std::ops::Range;
use std::path::Path;

#[cfg(windows)]
use std::num::NonZeroUsize;

#[cfg(any(unix, windows))]
use super::Hooks;
use super::{Admitted, FilesHome, FilesHomeError, RelPath};
#[cfg(windows)]
use super::{DirectoryPage, DirectoryScan, Identity};

/// A held files_home root that admits descriptor reads only.
///
/// `hold` walks and checks the root and its ancestors exactly as [`FilesHome::hold`] does, but
/// opens, creates and lists no capture directory, so holding it changes nothing on disk. Reads
/// keep [`FilesHome::open_read`]'s admission: a regular file with one link, reached without
/// following a symlink. No writing, unlinking or directory-creating operation is reachable.
#[derive(Debug)]
pub struct ReadOnlyFilesHome {
    home: FilesHome,
}

impl ReadOnlyFilesHome {
    /// Holds `path` as a read-only root after checking the writer boundary.
    pub fn hold(path: &Path) -> Result<Self, FilesHomeError> {
        #[cfg(any(unix, windows))]
        {
            FilesHome::hold_with(path, false, false, Hooks::default()).map(|home| Self { home })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = path;
            Err(FilesHomeError::Unsupported)
        }
    }

    /// Holds `path` as a read-only root that group and other may read and search but never
    /// write. The owner and every ancestor are checked as [`Self::hold`] checks them.
    pub fn hold_readable(path: &Path) -> Result<Self, FilesHomeError> {
        #[cfg(any(unix, windows))]
        {
            FilesHome::hold_with(path, false, true, Hooks::default()).map(|home| Self { home })
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = path;
            Err(FilesHomeError::Unsupported)
        }
    }

    /// Opens `rel` for reading and admits it only when it is a regular file with one link.
    pub fn open_read(&self, rel: &RelPath) -> Result<Admitted<File>, FilesHomeError> {
        self.home.open_read(rel)
    }

    /// Copies exactly `range` of the admitted file into `out` and returns the byte count.
    pub fn read_range(
        &self,
        file: &Admitted<File>,
        range: Range<u64>,
        out: &mut impl Write,
    ) -> Result<u64, FilesHomeError> {
        self.home.read_range(file, range, out)
    }
    /// Revalidates the Windows root chain and returns the held root identity.
    #[cfg(windows)]
    pub fn root_identity(&self) -> Result<Identity, FilesHomeError> {
        self.home.root_identity_windows()
    }

    /// Returns the identity of an admitted Windows directory below this root.
    #[cfg(windows)]
    pub fn dir_identity(&self, rel: &RelPath) -> Result<Identity, FilesHomeError> {
        self.home.dir_identity(rel)
    }

    /// Begins a read-only enumeration of the held Windows root.
    #[cfg(windows)]
    pub fn scan_root(&self) -> Result<DirectoryScan, FilesHomeError> {
        self.home.scan_root()
    }

    /// Reads up to `limit` names from an admitted Windows directory scan.
    #[cfg(windows)]
    pub fn next_directory_page(
        &self,
        scan: &mut DirectoryScan,
        limit: NonZeroUsize,
    ) -> Result<DirectoryPage, FilesHomeError> {
        self.home.next_directory_page(scan, limit)
    }
}
