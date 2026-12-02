use std::collections::BTreeMap;

use gobby_core::config::QdrantConfig;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum CandidateVectorError {
    #[error("the memory vector collection is missing")]
    MissingCollection,
    #[error("the memory vector collection is unavailable")]
    Unavailable,
}

/// Fetch candidate vectors by ID without their payloads.
pub fn retrieve_candidate_vectors(
    _config: &QdrantConfig,
    _collection: &str,
    _ids: &[String],
) -> Result<BTreeMap<String, Vec<f32>>, CandidateVectorError> {
    Err(CandidateVectorError::Unavailable)
}
