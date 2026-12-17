//! Dormant local Git and registry operations behind the worktree hook ports.

use std::path::Path;

use uuid::Uuid;

use super::{CreateCheckout, Effect, Record, RemoveCheckout, WorktreeFailure};

/// Project and machine identities obtained during admission.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Owner {
    pub project: Uuid,
    pub machine: Uuid,
    pub session: Option<Uuid>,
}

/// The repository and checkout directory selected by the admitted project.
#[derive(Clone, Copy)]
pub struct LocalScope<'a> {
    pub owner: Owner,
    pub repository: &'a Path,
    pub checkout_root: &'a Path,
}

/// Hold a current ownership and occupancy decision until the filesystem effect completes.
pub trait Registry {
    type Permit<'a>
    where
        Self: 'a;

    fn acquire<'a>(
        &'a self,
        owner: Owner,
        path: &Path,
        expected: Option<Uuid>,
    ) -> Effect<Self::Permit<'a>>;

    fn clean_cargo(&self, owner: Owner, record: &Record) -> Effect<()>;
    fn insert(&self, owner: Owner, request: &CreateCheckout<'_>) -> Effect<Uuid>;
    fn delete(&self, owner: Owner, record: &Record) -> Effect<()>;
}

pub struct LocalWorktrees<'a, R> {
    pub scope: LocalScope<'a>,
    pub registry: &'a R,
}

impl<R: Registry> LocalWorktrees<'_, R> {
    pub fn create_checkout(&self, _request: &CreateCheckout<'_>) -> Effect<()> {
        Err(unavailable())
    }

    pub fn clear_missing_registration(&self, _record: &Record, _commit: &str) -> Effect<()> {
        Err(unavailable())
    }

    pub fn replace_record(
        &self,
        _existing: Option<&Record>,
        _request: &CreateCheckout<'_>,
    ) -> Effect<Uuid> {
        Err(unavailable())
    }

    pub fn rollback_checkout(&self, _request: &CreateCheckout<'_>) -> Effect<()> {
        Err(unavailable())
    }

    pub fn remove_checkout(&self, _request: &RemoveCheckout<'_>) -> Effect<()> {
        Err(unavailable())
    }
}

fn unavailable() -> WorktreeFailure {
    WorktreeFailure("native worktree effects unavailable".into())
}

#[cfg(test)]
#[path = "native/tests.rs"]
mod tests;
