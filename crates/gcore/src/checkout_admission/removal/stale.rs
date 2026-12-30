//! Verify and clear a single stale worktree registration before branch removal.

mod metadata;

use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::{deployment::resolve_links, git_child::GitExit};

use super::{
    DirectRef, Repository, Unavailable, Witness, direct_oid, git, local_ref, parent_identity,
    verify_tree_absent,
};

/// The admitted workspace row's branch deletion authority.
#[derive(Debug, Clone, Copy)]
pub enum BranchDeletion<'a> {
    /// Keep the branch when clearing the registration.
    Keep,
    /// The selected direct local merge target.
    MergedInto(&'a str),
    /// The caller explicitly authorized deletion of the recorded branch.
    Force,
}

/// Why a missing worktree could not be prepared for branch deletion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StaleWorktreeError {
    RegistrationMismatch,
    Unmerged,
    Changed,
    RegistrationParked(uuid::Uuid),
    RemovalUnsettled,
    Unavailable,
}

impl From<Unavailable> for StaleWorktreeError {
    fn from(_: Unavailable) -> Self {
        Self::Unavailable
    }
}

impl From<std::io::Error> for StaleWorktreeError {
    fn from(_: std::io::Error) -> Self {
        Self::Unavailable
    }
}

/// A read-only snapshot to persist before clearing the selected registration.
#[derive(Debug)]
pub struct PreparedMissingWorktree {
    pub witness: Witness,
    pub intent: StaleRemovalIntent,
}

/// The selected stale record and requested operation, persisted with the existing witness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaleRemovalIntent {
    expected_registration: Option<String>,
    #[serde(default)]
    metadata: Option<metadata::Registration>,
    delete_branch: bool,
}

/// Capture the selected stale registration and its branch proof without changing Git.
///
/// The caller holds the workspace and checkout claim, and supplies the branch from its admitted
/// workspace row. Persist the witness and intent together before running the removal. Returns
/// `Ok(None)` once the path, its registration, and its branch are all absent.
pub fn prepare_missing_worktree(
    path: &Path,
    source: &Path,
    branch: &str,
    policy: BranchDeletion<'_>,
) -> Result<Option<PreparedMissingWorktree>, StaleWorktreeError> {
    use StaleWorktreeError::{Changed, RegistrationMismatch, Unmerged};

    if !path.is_absolute() || !missing(path) {
        return Err(RegistrationMismatch);
    }
    let parent = parent_identity(path)?;
    let repository = Repository::observe(source)?;
    let name = local_ref(branch)?;
    let oid = direct_oid(source, &name)?;
    let listing = inventory(source)?;
    let selected = registration(&listing, path, &name, oid.as_deref().unwrap_or_default())?;
    let Some(oid) = oid else {
        verify_tree_absent(path, source, &name)?;
        if direct_oid(source, &name)?.is_some() {
            return Err(Changed);
        }
        return Ok(None);
    };
    let base = match policy {
        BranchDeletion::MergedInto(target) => Some(DirectRef::observe(source, target)?),
        BranchDeletion::Keep | BranchDeletion::Force => None,
    };
    let witness = Witness {
        parent,
        checkout: None,
        source: repository,
        branch: Some(DirectRef { name, oid }),
        base,
    };
    if let BranchDeletion::MergedInto(target) = policy {
        if !witness.recorded_merge(source, target)? {
            return Err(Unmerged);
        }
    }

    let metadata = if selected.is_some() {
        let common = metadata::Common::hold(source, witness.source.ids[3])?;
        let branch = witness
            .branch
            .as_ref()
            .ok_or(StaleWorktreeError::Unavailable)?;
        Some(common.registration(path, &branch.name)?)
    } else {
        witness
            .check_retained_branch(path, source)
            .map_err(|_| Changed)?;
        None
    };
    Ok(Some(PreparedMissingWorktree {
        witness,
        intent: StaleRemovalIntent {
            expected_registration: selected.map(str::to_owned),
            metadata,
            delete_branch: !matches!(policy, BranchDeletion::Keep),
        },
    }))
}

impl StaleRemovalIntent {
    /// Resume a persisted removal using its original witness and exact registration.
    /// If Git removes or replaces the administration parent before replay, the
    /// retry refuses and leaves any private quarantine in place.
    pub fn finish(
        &self,
        witness: &Witness,
        path: &Path,
        source: &Path,
        before_write: impl Fn() -> bool,
    ) -> Result<(), StaleWorktreeError> {
        self.remove_registration(witness, path, source, &before_write)?;
        if self.delete_branch {
            witness
                .delete_branch(path, source, before_write)
                .map_err(|_| StaleWorktreeError::RemovalUnsettled)?;
        }
        Ok(())
    }

    fn remove_registration(
        &self,
        witness: &Witness,
        path: &Path,
        source: &Path,
        before_write: impl FnOnce() -> bool,
    ) -> Result<(), StaleWorktreeError> {
        use StaleWorktreeError::{Changed, RemovalUnsettled, Unavailable};

        if !missing(path) {
            return Err(Changed);
        }
        witness.check_source(path, source).map_err(|_| Changed)?;
        let branch = witness.branch.as_ref().ok_or(Unavailable)?;
        let listing = inventory(source)?;
        let selected = registration(&listing, path, &branch.name, &branch.oid)?;
        if let Some(selected) = selected {
            if Some(selected) != self.expected_registration.as_deref() || !branch.matches(source)? {
                return Err(Changed);
            }
        } else {
            verify_tree_absent(path, source, &branch.name)?;
            if direct_oid(source, &branch.name)?.is_some() && !branch.matches(source)? {
                return Err(Changed);
            }
        }
        let Some(metadata) = &self.metadata else {
            return if self.expected_registration.is_none() && selected.is_none() {
                Ok(())
            } else {
                Err(Changed)
            };
        };
        let common = metadata::Common::hold(source, witness.source.ids[3])?;
        common.clear(metadata, path, &branch.name, selected.is_some(), || {
            witness.check_source(path, source).is_ok()
                && inventory(source).is_ok_and(|current| {
                    registration(&current, path, &branch.name, &branch.oid) == Ok(selected)
                })
                && before_write()
        })?;
        if selected.is_some() {
            witness
                .check_retained_branch(path, source)
                .map_err(|_| RemovalUnsettled)?;
        }
        Ok(())
    }
}

fn missing(path: &Path) -> bool {
    path.symlink_metadata()
        .is_err_and(|error| error.kind() == ErrorKind::NotFound)
}

fn inventory(source: &Path) -> Result<String, StaleWorktreeError> {
    let output = git(source, &["worktree", "list", "--porcelain", "-z"], None)?;
    if output.status != GitExit::Code(0) {
        return Err(StaleWorktreeError::RegistrationMismatch);
    }
    String::from_utf8(output.stdout).map_err(|_| StaleWorktreeError::RegistrationMismatch)
}

fn registration<'a>(
    listing: &'a str,
    path: &Path,
    branch: &str,
    head: &str,
) -> Result<Option<&'a str>, StaleWorktreeError> {
    use StaleWorktreeError::RegistrationMismatch;

    let path = resolve_links(path).map_err(|_| RegistrationMismatch)?;
    let mut selected = None;
    for (resolved, record) in worktree_records(listing)? {
        if resolved != path {
            continue;
        }
        if selected.is_some() {
            return Err(RegistrationMismatch);
        }
        let mut recorded_branch = None;
        let mut recorded_head = None;
        for field in record.split('\0').skip(1) {
            if matches!(field, "bare" | "detached" | "locked") || field.starts_with("locked ") {
                return Err(RegistrationMismatch);
            }
            if let Some(value) = field.strip_prefix("branch ")
                && recorded_branch.replace(value).is_some()
            {
                return Err(RegistrationMismatch);
            }
            if let Some(value) = field.strip_prefix("HEAD ")
                && recorded_head.replace(value).is_some()
            {
                return Err(RegistrationMismatch);
            }
        }
        if recorded_branch != Some(branch) || head.is_empty() || recorded_head != Some(head) {
            return Err(RegistrationMismatch);
        }
        selected = Some(record);
    }
    Ok(selected)
}

pub(super) fn proves_absence(
    listing: &str,
    path: &Path,
    branch: &str,
) -> Result<bool, StaleWorktreeError> {
    let path = resolve_links(path).map_err(|_| StaleWorktreeError::RegistrationMismatch)?;
    let checked_out = format!("branch {branch}");
    Ok(worktree_records(listing)?
        .into_iter()
        .all(|(registered, record)| {
            registered != path && !record.split('\0').any(|field| field == checked_out)
        }))
}

fn worktree_records(listing: &str) -> Result<Vec<(std::path::PathBuf, &str)>, StaleWorktreeError> {
    use StaleWorktreeError::RegistrationMismatch;

    let records = listing.strip_suffix("\0\0").ok_or(RegistrationMismatch)?;
    records
        .split("\0\0")
        .map(|record| {
            let raw = record
                .split_once('\0')
                .and_then(|(field, _)| field.strip_prefix("worktree "))
                .filter(|field| Path::new(field).is_absolute())
                .ok_or(RegistrationMismatch)?;
            let resolved = resolve_links(Path::new(raw)).map_err(|_| RegistrationMismatch)?;
            Ok((resolved, record))
        })
        .collect()
}

#[cfg(test)]
mod tests;
