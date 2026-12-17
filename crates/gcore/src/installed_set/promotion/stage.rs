//! Private staging for workspace binary promotion.

use std::path::{Path, PathBuf};

#[cfg(test)]
mod tests;

pub struct StageRequest<'a> {
    pub member: &'a str,
    pub source: &'a Path,
    pub bin_dir: &'a Path,
    pub version: &'a str,
    pub allow_unstamped_ghook: bool,
}

#[derive(Debug)]
pub struct StagedCandidate {
    path: PathBuf,
    runtime_stamp: Option<Vec<u8>>,
}

impl StagedCandidate {
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn runtime_stamp(&self) -> Option<&[u8]> {
        self.runtime_stamp.as_deref()
    }
}

pub fn stage_candidate(
    request: StageRequest<'_>,
    prepare: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<StagedCandidate, String> {
    stage_with(request, |_| Ok(()), |_| Ok((0, Vec::new())), prepare)
}

fn stage_with(
    _request: StageRequest<'_>,
    _sign: impl FnOnce(&Path) -> Result<(), String>,
    _probe_stamp: impl FnOnce(&Path) -> Result<(i32, Vec<u8>), String>,
    _prepare: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<StagedCandidate, String> {
    Err("workspace binary staging unavailable".into())
}
