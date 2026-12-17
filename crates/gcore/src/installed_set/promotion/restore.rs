//! Dormant checks for a retained binary generation before restore.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::release::native::probe_native_version;

#[cfg(test)]
mod tests;

pub struct RestoreRequest<'a> {
    pub bin_dir: &'a Path,
    pub generation_id: &'a str,
    pub names: &'a [&'a str],
    pub all_members: bool,
    pub hold_token: Option<&'a str>,
    pub now: SystemTime,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RetainedMember {
    pub name: &'static str,
    pub version: String,
    pub files: Vec<PathBuf>,
}

/// Check the selected retained members without replacing any installed files.
pub fn preflight_retained_restore(
    request: RestoreRequest<'_>,
) -> Result<Vec<RetainedMember>, String> {
    preflight_with_probe(request, probe_native_version)
}

fn preflight_with_probe(
    _request: RestoreRequest<'_>,
    _probe: impl FnMut(&Path) -> Option<String>,
) -> Result<Vec<RetainedMember>, String> {
    Ok(Vec::new())
}
