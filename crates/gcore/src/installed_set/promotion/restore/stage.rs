//! Private staging of admitted retained files before version probing.

use std::path::Path;

use super::RetainedMember;
use crate::installed_set::promotion::stage::StagingDirectory;

#[cfg(test)]
mod tests;

/// Owns detached restore files and removes the stage when dropped.
pub struct RestoreStage {
    directory: StagingDirectory,
    members: Vec<RetainedMember>,
}

impl RestoreStage {
    pub fn directory(&self) -> &Path {
        self.directory.path()
    }

    pub fn members(&self) -> &[RetainedMember] {
        &self.members
    }
}

pub(super) fn stage_checked_restore(
    _bin_dir: &Path,
    _generation_id: &str,
    _members: Vec<RetainedMember>,
    _probe: impl FnMut(&Path) -> Option<String>,
) -> Result<RestoreStage, String> {
    Err("restore staging unavailable".to_owned())
}
