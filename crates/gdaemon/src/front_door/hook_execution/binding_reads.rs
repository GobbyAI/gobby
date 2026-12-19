//! The hub reads hook project resolution runs on.

use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::BoxFut;
use gobby_ingress::cwd_marker_checkout::CwdMarker;
use gobby_ingress::project::{HookProjectReads, OwnedRow, ProjectError};
use gobby_ingress::project_checkouts::{CheckoutRow, checkouts_for_machine};
use gobby_sessions::hook_rows::{HookExternalSession, HookRows};
use gobby_sessions::model::SessionRow;
use std::path::Path;
use uuid::Uuid;

use super::project_json_marker;

/// The hub reads resolution runs on. A failed session read answers `None`, as Python's
/// do; the checkout read and the cwd read fail closed.
pub(super) struct BindingReads<'a> {
    pub(super) rows: &'a HookRows<'a>,
    pub(super) pool: &'a Pool,
}

impl HookProjectReads for BindingReads<'_> {
    fn session<'a>(&'a self, session_id: &'a str) -> BoxFut<'a, Option<OwnedRow>> {
        Box::pin(async move {
            let id = Uuid::parse_str(session_id).ok()?;
            owned(self.rows.get(id).await.ok().flatten())
        })
    }

    /// Documented difference: Python's process-wide registration cache has no binding
    /// here, so the cached read answers nothing and the hub reads below decide.
    fn cached_session<'a>(
        &'a self,
        _external_id: &'a str,
        _source: &'a str,
    ) -> BoxFut<'a, Option<OwnedRow>> {
        Box::pin(async { None })
    }

    /// Python's `find_active_by_external_id`: an ended session names no project here.
    fn active_session<'a>(
        &'a self,
        external_id: &'a str,
        source: &'a str,
    ) -> BoxFut<'a, Option<OwnedRow>> {
        Box::pin(async move {
            let row = self
                .rows
                .find_active_by_external_id(external_id, source, "terminal")
                .await;
            owned(row.ok().flatten())
        })
    }

    fn recover_session<'a>(
        &'a self,
        external_id: &'a str,
        source: &'a str,
    ) -> BoxFut<'a, Option<OwnedRow>> {
        Box::pin(async move {
            let row = self
                .rows
                .recover_session(HookExternalSession {
                    external_id,
                    source,
                    project_id: None,
                    session_type: Some("terminal"),
                })
                .await;
            owned(row.ok().flatten())
        })
    }

    fn checkout_rows(&self, machine: Uuid) -> BoxFut<'_, Result<Vec<CheckoutRow>, ProjectError>> {
        Box::pin(async move {
            checkouts_for_machine(self.pool, machine)
                .await
                .map_err(|error| ProjectError::ReadUnavailable(error.to_string()))
        })
    }

    /// Documented difference (ruling e764e5f9): no current project context binds here.
    fn current_context(&self) -> Option<String> {
        None
    }

    fn cwd_project(&self, cwd: &str) -> Result<CwdMarker, ProjectError> {
        project_json_marker(Path::new(cwd))
            .ok_or_else(|| ProjectError::NoProjectJson(cwd.to_owned()))
    }
}

fn owned(row: Option<SessionRow>) -> Option<OwnedRow> {
    row.map(|row| OwnedRow {
        project_id: Some(row.project_id.to_string()),
        machine_id: Some(row.machine_id.to_string()),
    })
}
