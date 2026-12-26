//! Archives and restores the hub-owned files home without following links.
//!
//! The archive is a plain tar that Python also reads and writes. Unlike Python, both directions
//! refuse a files home that holds a Gobby key file, and no error text carries a path.

use std::{
    fmt, io,
    path::{Path, PathBuf},
};

use gobby_core::{files_home::FilesHomeError, pid_file::PidFileClaim};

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

    /// The path for the operator's terminal, with control characters escaped.
    pub fn for_terminal(&self) -> String {
        String::new()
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
    #[error(transparent)]
    FilesHome(#[from] FilesHomeError),
    #[error("files archive I/O failed")]
    Io(#[from] io::Error),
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
    _claim: PidFileClaim,
}

impl HomeClaim {
    pub fn gobby_home(&self) -> &Path {
        &self.gobby_home
    }
}

/// Holds off the daemon and other maintenance of `gobby_home`. Keep it until the last write.
/// A claim that this process already holds refuses as well, its own daemon claim included.
pub fn maintenance_claim(gobby_home: &Path) -> Result<HomeClaim, FilesArchiveError> {
    let _ = gobby_home;
    Err(unbuilt())
}

fn unbuilt() -> FilesArchiveError {
    io::Error::from(io::ErrorKind::Unsupported).into()
}
