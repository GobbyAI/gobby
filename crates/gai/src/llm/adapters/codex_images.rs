use std::path::{Path, PathBuf};

use super::super::generation::GenerationError;
use super::super::images::PreparedImage;

pub(super) fn materialize(
    _prepared: &[PreparedImage],
    _cwd: &Path,
) -> Result<Vec<PathBuf>, GenerationError> {
    // RED: staging has not been implemented yet.
    Ok(Vec::new())
}

#[cfg(test)]
#[path = "codex_images/tests.rs"]
mod tests;
