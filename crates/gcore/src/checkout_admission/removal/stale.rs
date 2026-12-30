use std::path::Path;

use super::Witness;

#[derive(Debug, Clone, Copy)]
pub enum BranchDeletion<'a> {
    MergedInto(&'a str),
    Force,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleWorktreeError {
    RegistrationMismatch,
    Unmerged,
    Changed,
    Unavailable,
}

pub fn prepare_missing_worktree(
    _path: &Path,
    _source: &Path,
    _branch: &str,
    policy: BranchDeletion<'_>,
    _force_remove: bool,
    _before_write: impl Fn() -> bool,
) -> Result<Option<Witness>, StaleWorktreeError> {
    match policy {
        BranchDeletion::MergedInto(target) if target.is_empty() => {
            Err(StaleWorktreeError::Unmerged)
        }
        _ => Err(StaleWorktreeError::Unavailable),
    }
}

fn registration<'a>(
    _listing: &'a str,
    _path: &Path,
    _branch: &str,
    _head: &str,
) -> Result<Option<&'a str>, StaleWorktreeError> {
    Err(StaleWorktreeError::Unavailable)
}

#[cfg(test)]
mod tests;
