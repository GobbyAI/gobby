//! The fixed `delete-lines` proof grammar of a Targets entry, ported from Python's
//! `gobby.plans.production_size.parse_delete_lines_proof`. Text only: no blob is read.

/// One parsed `delete-lines` proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteLinesProof {
    pub path: String,
    pub base_blob: String,
    /// Inclusive line ranges as canonical decimal text (no zero, no leading zero). Python's
    /// integers are unbounded, so a bound may exceed every fixed-width integer type.
    pub ranges: Vec<(String, String)>,
}

/// A `delete-lines` proof that does not parse; the text is Python's exception message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct DeleteLinesProofError(String);

/// Parse one Targets entry in the fixed `delete-lines` proof grammar.
pub fn parse_delete_lines_proof(line: &str) -> Result<DeleteLinesProof, DeleteLinesProofError> {
    Err(DeleteLinesProofError(format!(
        "unimplemented: {}",
        line.len()
    )))
}
