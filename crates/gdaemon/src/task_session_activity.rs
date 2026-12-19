//! The hub-backed [`SessionActivity`] of the native task claim tools. Nothing in serve binds it
//! until Tasks activation.

use std::sync::Arc;

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_sessions::hook_rows::HookRows;
use gobby_sessions::mutate::StatusSink;
use gobby_tasks::write::claims::SessionActivity;
use uuid::Uuid;

/// Marks the claiming session active through the sessions crate's store.
pub struct HubSessionActivity {
    pool: Arc<Pool>,
    status: StatusSink,
    machine: Uuid,
}

impl HubSessionActivity {
    /// `status` receives the committed change. `machine` is this machine's id.
    pub fn new(pool: Arc<Pool>, status: StatusSink, machine: Uuid) -> Self {
        Self {
            pool,
            status,
            machine,
        }
    }
}

impl SessionActivity for HubSessionActivity {
    fn confirm(&self, session: Uuid, project: Uuid) -> BoxFut<'_, bool> {
        Box::pin(async move {
            HookRows::new(&self.pool, &self.status, None, self.machine)
                .confirm_activity_in_project(session, project)
                .await
                .unwrap_or_else(|_| {
                    // The error can carry database text, so it stays out of the log.
                    tracing::error!(%session, "Failed to confirm session activity");
                    false
                })
        })
    }
}
