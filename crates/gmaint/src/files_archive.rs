//! Archives and restores the hub-owned files home without following links.
//!
//! The archive is a plain tar that Python also reads and writes. Unlike Python, both directions
//! refuse a files home that holds a Gobby key file, and no error text carries a path.

use std::{
    collections::HashMap,
    fmt,
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use gobby_core::{
    files_home::{FilesHomeError, Identity, RelPath},
    pid_file::{
        MaintenanceAdmission, MaintenanceClaimError, PidFileClaim, require_maintenance_claim,
    },
};
use rustix::{
    fd::OwnedFd,
    fs::{self, Mode, OFlags},
};

pub mod bootstrap;
pub mod restore;
pub mod write;

/// Names of Gobby key files. A files home that holds one, at any depth and in any letter case, is
/// neither archived nor restored.
pub const KEY_FILE_NAMES: [&str; 2] = [".secret_kek", ".secret_salt"];

/// A relative path that only the operator's own terminal may show. `Debug` hides it.
#[derive(Clone, PartialEq, Eq)]
pub struct OperatorPath(String);

impl OperatorPath {
    pub fn new(path: impl Into<String>) -> Self {
        Self(path.into())
    }

    /// The path for the operator's terminal, with everything unprintable escaped.
    pub fn for_terminal(&self) -> String {
        self.0.escape_debug().to_string()
    }
}

impl fmt::Debug for OperatorPath {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("OperatorPath(..)")
    }
}

/// What a files home may not contain.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpecialKind {
    Symlink,
    Fifo,
    Socket,
    Device,
    HardLink,
    /// Another kind of file, or a name that is not UTF-8.
    Other,
}

/// Why an archive or a restore stopped. No text names a path.
#[derive(Debug, thiserror::Error)]
pub enum FilesArchiveError {
    #[error("cannot run while the hub daemon or another maintenance campaign is running")]
    Busy,
    #[error("the maintenance claim could not be checked")]
    ClaimUnavailable,
    #[error("a Gobby key file (.secret_kek or .secret_salt) is inside files_home")]
    KeyFile,
    #[error("files_home is the Gobby home or contains it")]
    GobbyHomeInside,
    #[error("files_home contains a link or a special file")]
    Special {
        kind: SpecialKind,
        path: OperatorPath,
    },
    #[error("the output is inside an archived source")]
    OutputInsideSource,
    #[error("the archive has a duplicate member")]
    Duplicate,
    #[error("an archive member is both a file and a directory")]
    PrefixConflict,
    #[error("the archive exceeds the member or size limit")]
    Limit,
    #[error("an archive member is not a regular file or a directory inside files_home")]
    UnsafeMember,
    #[error("the destination has too little free space")]
    Space,
    #[error("the archive does not match its recorded hash")]
    Hash,
    #[error("a member's bytes disagree with its declared size")]
    Size,
    #[error("files_home changed while it was archived")]
    Changed,
    #[error("the archived bootstrap.yaml is not valid")]
    Bootstrap,
    #[error("restoring the archived API key requires the archived machine_id")]
    MachineId,
    /// Never holds the name of a parked entry or the text of an I/O error: use `From`.
    #[error("{0}")]
    FilesHome(FilesHomeError),
    /// Only the kind, because the text of an I/O error can carry a path.
    #[error("files archive I/O failed: {0}")]
    Io(io::ErrorKind),
}

impl From<io::Error> for FilesArchiveError {
    fn from(error: io::Error) -> Self {
        Self::Io(error.kind())
    }
}

impl From<FilesHomeError> for FilesArchiveError {
    fn from(error: FilesHomeError) -> Self {
        Self::FilesHome(without_names(error))
    }
}

fn without_names(error: FilesHomeError) -> FilesHomeError {
    match error {
        FilesHomeError::AfterCapture { step, restored, .. } => FilesHomeError::AfterCapture {
            step,
            parked: None,
            restored,
        },
        FilesHomeError::StageCleanup { cause, cleanup } => FilesHomeError::StageCleanup {
            cause: Box::new(without_names(*cause)),
            cleanup: Box::new(without_names(*cleanup)),
        },
        FilesHomeError::Io(error) => FilesHomeError::Io(error.kind().into()),
        error => error,
    }
}

impl FilesArchiveError {
    /// The refused entry, for the operator's own terminal only.
    pub fn operator_path(&self) -> Option<&OperatorPath> {
        match self {
            Self::Special { path, .. } => Some(path),
            _ => None,
        }
    }
}

/// The maintenance claim of one Gobby home, released on drop. A restore takes its Gobby home from
/// here, so it cannot run under the claim of another one.
pub struct HomeClaim {
    gobby_home: PathBuf,
    directory: OwnedFd,
    claim: PidFileClaim,
    pub(crate) acquisition: uuid::Uuid,
}

impl HomeClaim {
    pub fn gobby_home(&self) -> &Path {
        &self.gobby_home
    }

    pub(crate) fn directory(&self) -> &OwnedFd {
        &self.directory
    }

    pub(crate) fn holds_files(
        &self,
        files: &gobby_core::files_home::FilesHome,
    ) -> Result<bool, FilesArchiveError> {
        Ok(files.root_identity() == identity(&self.directory)?)
    }

    pub(crate) fn holds_home(&self, home: &Path) -> bool {
        let Ok(home) = home.canonicalize() else {
            return false;
        };
        self.gobby_home == home
            && same_directory(&home, &self.directory).unwrap_or(false)
            && matches!(
                require_maintenance_claim(&home.join("gobby.pid"), Some(&self.claim)),
                Ok(MaintenanceAdmission::HeldByThisProcess)
            )
    }
}

/// Holds off the daemon and other maintenance of `gobby_home`. Keep it until the last write.
/// A claim that this process already holds refuses as well, its own daemon claim included.
pub fn maintenance_claim(gobby_home: &Path) -> Result<HomeClaim, FilesArchiveError> {
    // A linked Gobby home is supported. Anchor the claim to its resolved directory.
    let gobby_home = gobby_home
        .canonicalize()
        .map_err(|_| FilesArchiveError::ClaimUnavailable)?;
    let directory = open_root(&gobby_home).map_err(|_| FilesArchiveError::ClaimUnavailable)?;
    match require_maintenance_claim(&gobby_home.join("gobby.pid"), None) {
        Ok(MaintenanceAdmission::Acquired(claim)) => {
            if !same_directory(&gobby_home, &directory).unwrap_or(false) {
                return Err(FilesArchiveError::ClaimUnavailable);
            }
            Ok(HomeClaim {
                gobby_home,
                directory,
                claim,
                acquisition: uuid::Uuid::new_v4(),
            })
        }
        Ok(MaintenanceAdmission::HeldByThisProcess) | Err(MaintenanceClaimError::Busy(_)) => {
            Err(FilesArchiveError::Busy)
        }
        Err(MaintenanceClaimError::Unavailable) => Err(FilesArchiveError::ClaimUnavailable),
    }
}

fn same_directory(path: &Path, held: &OwnedFd) -> io::Result<bool> {
    Ok(identity(&open_root(path)?)? == identity(held)?)
}

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::CLOEXEC);

/// Opens a files home itself, never through a link in its last component.
fn open_root(files_home: &Path) -> io::Result<OwnedFd> {
    Ok(fs::open(
        files_home,
        DIRECTORY | OFlags::NOFOLLOW,
        Mode::empty(),
    )?)
}

/// Opens the directory that `path` leads to.
fn open_directory(path: &Path) -> io::Result<OwnedFd> {
    Ok(fs::open(path, DIRECTORY, Mode::empty())?)
}

/// The device and inode of an open object.
fn identity(object: &OwnedFd) -> io::Result<Identity> {
    let metadata = std::fs::File::from(object.try_clone()?).metadata()?;
    Ok(Identity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    })
}

/// Whether `directory` is `root` or below it. This compares opened directories, so another path
/// text for the same directory changes nothing.
fn is_within(mut directory: OwnedFd, root: Identity) -> io::Result<bool> {
    loop {
        let current = identity(&directory)?;
        if current == root {
            return Ok(true);
        }
        let parent = fs::openat(&directory, "..", DIRECTORY, Mode::empty())?;
        if identity(&parent)? == current {
            return Ok(false);
        }
        directory = parent;
    }
}

pub(crate) fn check_pack_restore_root(
    path: &Path,
    claim: &HomeClaim,
    files: &gobby_core::files_home::FilesHome,
    needed: u64,
) -> Result<(), FilesArchiveError> {
    let root = open_root(path)?;
    let root_identity = identity(&root)?;
    if files.root_identity() != root_identity {
        return Err(FilesHomeError::IdentityChanged.into());
    }
    if is_within(claim.directory.try_clone()?, root_identity)? {
        return Err(FilesArchiveError::GobbyHomeInside);
    }
    let space = fs::fstatvfs(&root).map_err(io::Error::from)?;
    if space.f_bavail.saturating_mul(space.f_frsize) < needed {
        return Err(FilesArchiveError::Space);
    }
    Ok(())
}

/// Python reads a backslash in a member name as a separator, so both directions check it as one.
fn normalized(name: &str) -> String {
    name.replace('\\', "/")
}

/// Whether a component names a Gobby key file. Both case mappings are needed: a file system that
/// ignores case also takes letters such as the Kelvin sign for `k`.
fn names_key_file(path: &str) -> bool {
    path.split('/').any(|component| {
        let folded = component.to_uppercase().to_lowercase();
        KEY_FILE_NAMES.contains(&folded.as_str())
    })
}

const MAX_MEMBERS: usize = 100_000;
const MAX_BYTES: u64 = 100 * 1024 * 1024 * 1024;

/// The members of one archive, checked before anything is opened or written.
#[derive(Default)]
pub(crate) struct MemberGraph {
    /// Normalized path, and whether it is a directory.
    names: HashMap<String, bool>,
    bytes: u64,
}

impl MemberGraph {
    pub(crate) fn add(
        &mut self,
        name: &str,
        is_dir: bool,
        size: u64,
    ) -> Result<RelPath, FilesArchiveError> {
        let name = normalized(name);
        if names_key_file(&name) {
            return Err(FilesArchiveError::KeyFile);
        }
        let rel = RelPath::new(&name).map_err(|_| FilesArchiveError::UnsafeMember)?;
        if self.names.insert(name, is_dir).is_some() {
            return Err(FilesArchiveError::Duplicate);
        }
        self.bytes = self.bytes.saturating_add(size);
        if self.names.len() > MAX_MEMBERS || self.bytes > MAX_BYTES {
            return Err(FilesArchiveError::Limit);
        }
        Ok(rel)
    }

    /// Refuses a file that another member uses as its directory.
    pub(crate) fn finish(&self) -> Result<(), FilesArchiveError> {
        for name in self.names.keys() {
            for (end, _) in name.match_indices('/') {
                if self.names.get(&name[..end]) == Some(&false) {
                    return Err(FilesArchiveError::PrefixConflict);
                }
            }
        }
        Ok(())
    }
}

/// Reads exactly `left` bytes: an earlier end is an error, not a shorter file.
struct Exact<R> {
    source: R,
    left: u64,
}

impl<R: Read> Exact<R> {
    fn new(source: R, left: u64) -> Self {
        Self { source, left }
    }
}

impl<R: Read> Read for Exact<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 || buffer.is_empty() {
            return Ok(0);
        }
        let read = self.source.by_ref().take(self.left).read(buffer)?;
        if read == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.left -= read as u64;
        Ok(read)
    }
}
