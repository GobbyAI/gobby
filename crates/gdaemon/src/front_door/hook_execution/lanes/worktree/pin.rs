//! The code index pin of a new checkout, through the native create's effects: whether indexing
//! runs is read on every call.

use std::path::Path;

use gobby_agents::effects::CreateEffects;
use gobby_core::route_family::BoxFut;

use crate::checkout_create_effects::CheckoutCreateEffects;
use crate::hook_handlers::composer::worktree_ports::CheckoutPin;
use crate::hook_handlers::worktree::{Effect, WorktreeFailure};

impl CheckoutPin for CheckoutCreateEffects {
    fn pin<'a>(&'a self, path: &'a Path) -> BoxFut<'a, Effect<()>> {
        Box::pin(async move {
            CreateEffects::pin(self, path)
                .await
                .map_err(WorktreeFailure)
        })
    }
}
