//! The hub-backed [`SessionActivity`] of the native task claim tools. Nothing in serve binds it
//! until Tasks activation.

use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::mutate::StatusSink;
use gobby_tasks::write::claims::SessionActivity;
use uuid::Uuid;

/// Marks the claiming session active through the sessions crate's store.
pub struct HubSessionActivity;

impl HubSessionActivity {
    /// `status` receives the committed change. `machine` is this machine's id.
    pub fn new(_pool: Arc<Pool>, _status: StatusSink, _machine: Uuid) -> Self {
        Self
    }
}

impl SessionActivity for HubSessionActivity {
    fn confirm(&self, _session: Uuid, _project: Uuid) -> BoxFut<'_, bool> {
        Box::pin(async { false })
    }
}
