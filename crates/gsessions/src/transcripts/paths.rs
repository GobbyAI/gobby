use std::io;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug)]
pub enum DiscoveryContext {
    Hook,
    Recovery,
}

#[derive(Clone, Copy, Debug)]
pub struct DiscoveryOptions<'a> {
    pub context: DiscoveryContext,
    pub cwd: Option<&'a Path>,
    pub max_age_days: u32,
}

pub fn find_transcript_on_disk(
    _home: &Path,
    _source: &str,
    _external_id: &str,
    _options: DiscoveryOptions<'_>,
) -> io::Result<Option<PathBuf>> {
    Ok(None)
}

pub fn find_supplemental_transcripts(_source: &str, _path: &Path) -> Vec<PathBuf> {
    Vec::new()
}
