//! The production [`CreateEffects`] of a native worktree create: the isolation marker, the
//! Cargo target link and the code-index pin.
//!
//! Dormant: nothing installs it yet, and neither effect does anything yet.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_agents::effects::CreateEffects;
use gobby_core::{postgres_pool::Pool, route_family::BoxFut};
use uuid::Uuid;

pub struct CheckoutCreateEffects;

impl CheckoutCreateEffects {
    pub fn new(_home: PathBuf, _pool: Arc<Pool>) -> Self {
        Self
    }
}

impl CreateEffects for CheckoutCreateEffects {
    fn isolation_marker(
        &self,
        _project: Uuid,
        _source_root: &Path,
        _checkout: &Path,
        _base_commit: &str,
    ) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn pin(&self, _checkout: &Path) -> BoxFut<'_, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}
