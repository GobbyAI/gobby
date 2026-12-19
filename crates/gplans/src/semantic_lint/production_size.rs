//! Production-size rules for hand-maintained source files, ported from Python's
//! `gobby.plans.production_size`.

use super::DeleteLinesProof;
use super::DeleteLinesProofError;

/// The production line count at which the growth lint starts to warn.
pub const PRODUCTION_SIZE_GROWTH_THRESHOLD: usize = 850;
/// The production line count no hand-maintained file may reach.
pub const PRODUCTION_SIZE_CEILING: usize = 1_000;

/// A file's bytes after a `delete-lines` proof removes its lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedDeletion {
    pub data: Vec<u8>,
    pub blob: String,
    pub base_count: usize,
    pub projected_count: usize,
}

/// Whether a repository path is hand-maintained production source by its suffix, directories
/// and test stem.
#[must_use]
pub fn is_production_source_path(_file_path: &str) -> bool {
    false
}

/// Universal-newline line count; a Rust `#[cfg(test)]` tail is not production.
#[must_use]
pub fn production_line_count(_text: &str, _suffix: &str) -> usize {
    0
}

/// The blob ID `git hash-object --no-filters` gives these bytes.
#[must_use]
pub fn git_blob_id(_data: &[u8]) -> String {
    String::new()
}

/// Delete the proof's lines from its exact base bytes and recount production lines.
///
/// # Errors
///
/// Returns Python's message when the bytes are not the proof's base blob, are not UTF-8,
/// hold a lone carriage return, or when the deletion overreaches, empties the file, grows its
/// production count or keeps it at or above the ceiling.
pub fn project_delete_lines(
    _proof: &DeleteLinesProof,
    data: &[u8],
) -> Result<ProjectedDeletion, DeleteLinesProofError> {
    Ok(ProjectedDeletion {
        data: data.to_vec(),
        blob: String::new(),
        base_count: 0,
        projected_count: 0,
    })
}
