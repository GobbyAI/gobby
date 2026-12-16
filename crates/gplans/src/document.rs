//! Byte decoding and fence masking for plan documents.

#[derive(Debug, PartialEq, Eq)]
pub struct PlanSource<'a> {
    pub source_hash: String,
    pub lines: Vec<&'a str>,
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct PlanDecodingError {
    pub line: usize,
    pub message: String,
}

pub fn decode_plan(_bytes: &[u8]) -> Result<PlanSource<'_>, PlanDecodingError> {
    Ok(PlanSource {
        source_hash: String::new(),
        lines: Vec::new(),
    })
}

pub fn compute_fence_mask(lines: &[&str]) -> (Vec<bool>, Option<usize>) {
    (vec![false; lines.len()], None)
}
