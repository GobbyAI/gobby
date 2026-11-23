//! The Projects family's service state, built from the shared family context.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::family::FamilyContext;
use gobby_core::postgres_pool::Pool;

/// Handles the Projects family takes from the [`FamilyContext`].
pub struct ProjectServices {
    serve_pool: Option<Arc<Pool>>,
    home: PathBuf,
}

impl ProjectServices {
    /// Builds the service state from the context's handles. It opens no connection: the
    /// pool is carried as the context holds it.
    pub fn from_context(ctx: &FamilyContext) -> Self {
        Self {
            serve_pool: ctx.serve_pool(),
            home: ctx.home().to_path_buf(),
        }
    }

    /// True when a serve pool is present.
    pub fn has_datastore(&self) -> bool {
        self.serve_pool.is_some()
    }

    /// The serve pool, when one is present.
    pub fn serve_pool(&self) -> Option<&Arc<Pool>> {
        self.serve_pool.as_ref()
    }

    /// The daemon's home directory.
    pub fn home(&self) -> &Path {
        &self.home
    }
}
