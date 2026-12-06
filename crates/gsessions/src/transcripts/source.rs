use std::path::Path;

#[derive(Debug, PartialEq, Eq)]
pub struct TranscriptSource {
    pub effective: String,
    pub detected: Option<String>,
}

pub fn detect_source_from_path(_path: &Path) -> Option<&'static str> {
    None
}

pub fn resolve_effective_source(
    _stored_source: Option<&str>,
    _path: Option<&Path>,
    _lines: &[&str],
) -> Option<TranscriptSource> {
    None
}
