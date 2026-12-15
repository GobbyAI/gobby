//! Local script generation publication. No route registers this service yet.

use std::path::Path;

use crate::scanner::ScanFile;

#[derive(Debug, PartialEq, Eq)]
pub enum MaterializeError {
    Unavailable,
    Interrupted,
}

/// Publish the scripts from one snapshot into a new generation under a trusted cache root.
/// The trusted checkpoint sees the staged generation just before publication.
pub fn publish_literal_generation(
    _generation: &Path,
    _body: &str,
    _files: &[ScanFile<'_>],
    _before_publish: impl FnOnce(&Path) -> Result<(), MaterializeError>,
) -> Result<(), MaterializeError> {
    Err(MaterializeError::Unavailable)
}
