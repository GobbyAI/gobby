//! Pool-free transcript restore contract.

use std::{io, path::Path};

pub trait PublishOps {
    fn hard_link(&self, staged: &Path, destination: &Path) -> io::Result<()>;
    fn copy_new(&self, staged: &Path, destination: &Path) -> io::Result<u64>;
}

pub struct StdPublishOps;

impl PublishOps for StdPublishOps {
    fn hard_link(&self, _staged: &Path, _destination: &Path) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    fn copy_new(&self, _staged: &Path, _destination: &Path) -> io::Result<u64> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct RestoreOutcome {
    pub bytes: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    #[error("transcript restore is not implemented")]
    Unsupported,
    #[error("transcript archive not found")]
    ArchiveMissing,
    #[error("destination already exists")]
    DestinationExists,
    #[error("corrupt transcript archive")]
    CorruptArchive,
    #[error("transcript restore failed")]
    Io(#[source] io::Error),
}

pub fn restore_transcript(
    _archive: &Path,
    _destination: &Path,
    _ops: &impl PublishOps,
) -> Result<RestoreOutcome, RestoreError> {
    Err(RestoreError::Unsupported)
}
