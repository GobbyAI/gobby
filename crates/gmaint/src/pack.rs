//! One archive that moves an installation to another machine.
#![cfg(any(target_os = "linux", target_vendor = "apple"))]

mod members;
mod unpack;
mod volumes;
mod write;

use std::{io, path::Path};

use gobby_core::files_home::FilesHomeError;

use crate::files_archive::{FilesArchiveError, HomeClaim, OperatorPath, SpecialKind};

pub use unpack::UnpackPlan;
pub use volumes::{DockerVolumes, VolumeNames, VolumeReport, VolumeRole};
pub use write::{PackArchive, PackBootstrap};

/// Roots used by the operator's portable archive.
pub struct Locations<'a> {
    pub home: &'a Path,
    pub files_home: &'a Path,
    pub project_gobby: &'a Path,
}

#[derive(Default)]
pub struct ArchiveSummary {
    pub manifest: Option<serde_json::Value>,
    pub members: Vec<(String, Option<u64>)>,
}

#[derive(Debug, thiserror::Error)]
pub enum ArchiveError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    FilesArchive(#[from] FilesArchiveError),
    #[error(transparent)]
    FilesHome(#[from] FilesHomeError),
    #[error("Unsafe archive member {name}: {reason}")]
    UnsafeMember { name: String, reason: &'static str },
    #[error("Unsafe archive member {name}: resolved path escapes {}", .base.for_terminal())]
    Escapes { name: String, base: OperatorPath },
    #[error(
        "Archive member {} appears more than once or conflicts with another member",
        .0.for_terminal()
    )]
    ConflictingMember(OperatorPath),
    #[error("Unsafe pack source {}: {kind:?}", .path.for_terminal())]
    UnsafeSource {
        kind: SpecialKind,
        path: OperatorPath,
    },
    #[error("Maintenance claim does not hold this Gobby home")]
    Claim,
    #[error("The staged archive has already failed")]
    FailedStage,
    #[error("{0}")]
    Postgres(String),
    #[error(transparent)]
    Bootstrap(#[from] gobby_core::local_api_key::AdoptionError),
    #[error("{0}")]
    BootstrapLock(String),
}

fn require_claim(home: &Path, claim: &HomeClaim) -> Result<(), ArchiveError> {
    if claim.holds_home(home) {
        Ok(())
    } else {
        Err(ArchiveError::Claim)
    }
}

impl From<rustix::io::Errno> for ArchiveError {
    fn from(error: rustix::io::Errno) -> Self {
        Self::Io(error.into())
    }
}
