//! The worktree lane: the native ports a WorktreeCreate or WorktreeRemove hook runs against.
//! Dormant: the door's composition stores the lane and lends its ports; until then the slot
//! stays Unbound and the door answers as it does today.
//!
//! The lane owns the hub's `worktrees` registry, the provider hook setup and the code index
//! pin. No install asset source exists yet, so the hook setup carries no provider and a create
//! installs no provider hooks (activation condition AC-L6-1).

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::deployment::resolve_user_path;
use gobby_core::postgres_pool::Pool;
use uuid::Uuid;

use super::LaneHandles;
use crate::checkout_create_effects::CheckoutCreateEffects;
use crate::hook_handlers::composer::worktree_ports::NativeWorktrees;
use crate::hook_handlers::worktree::native::{LocalScope, Owner};
use crate::hook_handlers::worktree::setup::ProviderHookSetup;
use crate::hook_handlers::worktree::{Recovery, WorktreePorts};

mod hooks;
mod pin;
mod registry;
#[cfg(test)]
mod tests;

/// The worktree lane's owned parts, built once from the lane handles.
pub struct WorktreeLane {
    /// The managed checkout root: the Gobby home's `worktrees` folder, links resolved.
    root: PathBuf,
    registry: registry::PgWorktreeRegistry,
    hooks: ProviderHookSetup<hooks::ProjectHooks>,
    /// Pins a new checkout, reading whether indexing runs on every call.
    pin: CheckoutCreateEffects,
    /// The folder of create recovery witnesses, under the Gobby home with links resolved.
    witnesses: PathBuf,
}

/// Builds the lane from serve's handles.
pub fn bind(handles: &LaneHandles) -> WorktreeLane {
    WorktreeLane::new(Arc::clone(&handles.pool), &handles.home, handles.hub)
}

impl WorktreeLane {
    fn new(pool: Arc<Pool>, home: &Path, hub: Uuid) -> Self {
        let home = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
        Self {
            root: resolve_user_path(&home.join("worktrees")),
            registry: registry::PgWorktreeRegistry::new(Arc::clone(&pool), home.clone(), hub),
            hooks: hooks::setup(),
            witnesses: home.join("hooks/worktree-create-recovery"),
            pin: CheckoutCreateEffects::new(home, pool),
        }
    }

    /// The recovery facts of a delivery the spool admitted under `spool_key`. A delivery with
    /// no spool key can never recover a create.
    pub fn recovery<'a>(
        &'a self,
        spool_key: Option<&'a str>,
        detached_replay: bool,
    ) -> Option<Recovery<'a>> {
        spool_key.map(|spool_key| Recovery {
            spool_key,
            detached_replay,
            witnesses: &self.witnesses,
        })
    }

    /// The ports for one delivery. `admitted` carries the admitted owner and its repository;
    /// with none, the delivery came from a node and the hub owns every effect.
    pub fn ports<'a>(&'a self, admitted: Option<(Owner, &'a Path)>) -> impl WorktreePorts + 'a {
        NativeWorktrees {
            scope: admitted.map(|(owner, repository)| LocalScope {
                owner,
                repository,
                checkout_root: &self.root,
            }),
            registry_enabled: true,
            registry: &self.registry,
            hooks: &self.hooks,
            index: &self.pin,
        }
    }
}
