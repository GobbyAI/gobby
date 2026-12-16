//! Daemon-local scratch attachments for terminal proxy messages.

use std::path::Path;

use gobby_core::files_home::{Cancel, FilesHomeError};
use serde_json::Value;
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum CliAttachmentError {
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Storage(#[from] FilesHomeError),
}

pub fn prepare_cli_attachments(
    _gobby_home: &Path,
    _session_id: Uuid,
    _batch_id: Uuid,
    content: &str,
    _attachments: &[Value],
    _cancel: &Cancel,
) -> Result<String, CliAttachmentError> {
    Ok(content.into())
}
