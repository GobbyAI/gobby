//! The Projects family's service state, built from the shared family context.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use gobby_core::admission::NodeAdmissionAuthority;
use gobby_core::family::FamilyContext;
use gobby_core::postgres_pool::Pool;

/// Handles the Projects family takes from the [`FamilyContext`].
pub struct ProjectServices {
    serve_pool: Option<Arc<Pool>>,
    home: PathBuf,
    node_admission: Option<Arc<dyn NodeAdmissionAuthority>>,
    hub_machine_id: Option<String>,
}

impl ProjectServices {
    /// Builds the service state from the context's handles. It opens no connection: the
    /// pool is carried as the context holds it. The node-admission authority is the one
    /// the context carries, when the hub installed one. The hub's machine is read once from
    /// the home; a home without one, or an unconfigured empty home, leaves it unknown, so no
    /// node question is admitted.
    pub fn from_context(ctx: &FamilyContext) -> Self {
        let home = ctx.home();
        let hub_machine_id = if home.as_os_str().is_empty() {
            None
        } else {
            gobby_core::machine::read_machine_id_from_home(home).ok()
        };
        Self {
            serve_pool: ctx.serve_pool(),
            home: ctx.home().to_path_buf(),
            node_admission: ctx
                .extension::<Arc<dyn NodeAdmissionAuthority>>()
                .map(|authority| (*authority).clone()),
            hub_machine_id,
        }
    }

    /// The hub's node-admission authority, when the context carries one.
    pub fn node_admission(&self) -> Option<Arc<dyn NodeAdmissionAuthority>> {
        self.node_admission.clone()
    }

    /// The machine the hub runs on, when the home holds its machine id.
    pub fn hub_machine_id(&self) -> Option<&str> {
        self.hub_machine_id.as_deref()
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
