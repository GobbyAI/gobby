//! The hub's `worktrees` registry and the repository reads the native worktree ports make, at
//! Python's SQL (`storage/worktrees.py`, `worktrees/occupancy.py`) and Python's project
//! resolution. Rows are this hub's only: the machine is always the hub's.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

use crate::hook_handlers::composer::worktree_ports::WorktreeServices;
use crate::hook_handlers::worktree::native::{Owner, Registry};
use crate::hook_handlers::worktree::{
    CreateCheckout, CreateProject, Effect, PinnedBase, Record, WorktreeFailure,
};

/// RED: the stubs read nothing, so the struct holds nothing; GREEN adds the pool, home and hub
/// with their reads.
pub(super) struct PgWorktreeRegistry;

impl PgWorktreeRegistry {
    pub(super) fn new(_pool: Arc<Pool>, _home: PathBuf, _hub: Uuid) -> Self {
        Self
    }
}

fn unbound() -> WorktreeFailure {
    WorktreeFailure("worktree registry unbound".into())
}

impl Registry for PgWorktreeRegistry {
    type Permit<'a> = ();

    fn acquire<'a>(&'a self, _: Owner, _: &Path, _: Option<Uuid>) -> Effect<Self::Permit<'a>> {
        Err(unbound())
    }

    fn clean_cargo(&self, _: Owner, _: &Record) -> Effect<()> {
        Err(unbound())
    }

    fn replace(&self, _: Owner, _: Option<&Record>, _: &CreateCheckout<'_>) -> Effect<Uuid> {
        Err(unbound())
    }
}

impl WorktreeServices for PgWorktreeRegistry {
    fn project<'a>(&'a self, _: Option<&'a Path>) -> BoxFut<'a, Effect<Option<CreateProject>>> {
        Box::pin(async { Err(unbound()) })
    }

    fn base<'a>(&'a self, _: &'a CreateProject) -> BoxFut<'a, Effect<PinnedBase>> {
        Box::pin(async { Err(unbound()) })
    }

    fn branch<'a>(&'a self, _: Uuid, _: &'a str) -> BoxFut<'a, Option<Record>> {
        Box::pin(async { None })
    }

    fn checkout_head<'a>(
        &'a self,
        _: &'a CreateProject,
        _: &'a Record,
    ) -> BoxFut<'a, Effect<Option<String>>> {
        Box::pin(async { Err(unbound()) })
    }

    fn branch_tip<'a>(
        &'a self,
        _: &'a CreateProject,
        _: &'a str,
    ) -> BoxFut<'a, Effect<Option<String>>> {
        Box::pin(async { Err(unbound()) })
    }

    fn delete(&self, _: Uuid) -> BoxFut<'_, Effect<()>> {
        Box::pin(async { Err(unbound()) })
    }

    fn copy_metadata<'a>(&'a self, _: &'a CreateCheckout<'a>) -> BoxFut<'a, Effect<()>> {
        Box::pin(async { Err(unbound()) })
    }

    fn repo<'a>(&'a self, _: &'a Path) -> BoxFut<'a, Option<PathBuf>> {
        Box::pin(async { None })
    }

    fn foreign<'a>(&'a self, _: &'a Path) -> BoxFut<'a, Effect<bool>> {
        Box::pin(async { Err(unbound()) })
    }

    fn record<'a>(&'a self, _: &'a Path) -> BoxFut<'a, Effect<Option<Record>>> {
        Box::pin(async { Err(unbound()) })
    }

    fn registration_gone<'a>(&'a self, _: &'a Path, _: &'a Record) -> BoxFut<'a, Effect<bool>> {
        Box::pin(async { Err(unbound()) })
    }

    fn occupied<'a>(
        &'a self,
        _: &'a Path,
        _: Option<Uuid>,
        _: Option<Uuid>,
    ) -> BoxFut<'a, Effect<bool>> {
        Box::pin(async { Err(unbound()) })
    }
}
