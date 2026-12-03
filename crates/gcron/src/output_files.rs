use std::io::{self, Read};

use gobby_core::files_home::{FilesHome, FilesHomeError, Identity, Unlinked};
use uuid::Uuid;

#[derive(Debug)]
pub struct CapturedOutput {
    pub reference: String,
    pub identity: Identity,
    pub output: String,
    pub bytes_seen: u64,
    pub truncated: bool,
    pub input_error: Option<io::Error>,
}

pub struct OutputFiles;

impl OutputFiles {
    pub fn new(_home: FilesHome) -> Self {
        Self
    }

    pub fn capture(
        &self,
        _run_id: Uuid,
        _source: impl Read,
    ) -> Result<CapturedOutput, FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }

    pub fn unlink_if(
        &self,
        _run_id: Uuid,
        _expected: Identity,
    ) -> Result<Unlinked, FilesHomeError> {
        Err(FilesHomeError::Unsupported)
    }
}
