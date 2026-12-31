//! The project a source-control GET with no `project_id` reads.
//!
//! Python answers such a request from the first project, by name, that holds a checkout on
//! this machine, skipping soft-deleted, hidden and checkout-free projects (`_resolve_project`
//! in src/gobby/servers/routes/source_control_git.py). A project-confined browser caller is
//! served only when its own project is that one; the family forwards it as the selector so the
//! backend does not resolve again.

use std::sync::Arc;

use axum::http::request::Parts;
use axum::http::uri::{PathAndQuery, Uri};
use axum::http::{Method, StatusCode};
use gobby_core::admission::{
    ADMISSION_UNAVAILABLE, Admission, BROWSER_PROJECT_MISMATCH, Caller, Refusal, query_pairs,
};
use gobby_core::postgres_pool::Pool;

use super::admission::is_read_row;

/// Python's `ProjectManager.list` order with its route filters: `HIDDEN_PROJECT_NAMES`
/// (src/gobby/servers/routes/projects.py) and `CHECKOUT_FREE_PROJECT_IDS`
/// (src/gobby/storage/projects.py), then the checkout on this machine.
const FIRST_LOCAL_PROJECT: &str = "\
    SELECT p.id::text FROM projects p \
    JOIN project_checkouts c ON c.project_id = p.id AND c.machine_id = $1::text::uuid \
    WHERE p.deleted_at IS NULL \
      AND p.name NOT IN ('_orphaned', '_migrated', '_global') \
      AND p.id NOT IN ( \
        '00000000-0000-0000-0000-000000000000', \
        '00000000-0000-0000-0000-000000000001', \
        '00000000-0000-0000-0000-000000000002', \
        '00000000-0000-0000-0000-000000060887') \
    ORDER BY p.name \
    LIMIT 1";

/// The checkouts the family reads: the hub pool, as the daemon on `machine_id`.
pub(crate) struct Checkouts {
    #[cfg(unix)]
    pub(super) merge_resolver: Option<crate::merge::MergeResolverSlot>,
    pub(super) pool: Arc<Pool>,
    pub(super) machine_id: String,
}

impl Checkouts {
    #[cfg(unix)]
    pub(crate) fn with_merge_resolver(
        mut self,
        resolver: Option<crate::merge::MergeResolverSlot>,
    ) -> Self {
        self.merge_resolver = resolver;
        self
    }
    pub(crate) fn new(pool: Arc<Pool>, machine_id: String) -> Self {
        Self {
            pool,
            machine_id,
            #[cfg(unix)]
            merge_resolver: None,
        }
    }

    /// The first checkout-owning project on this machine, `None` when no project owns one, or
    /// `Err` when the hub could not be read.
    pub(super) async fn first_local_project(&self) -> Result<Option<String>, ()> {
        let client = self.pool.get().await.map_err(drop)?;
        let row = client
            .query_opt(FIRST_LOCAL_PROJECT, &[&self.machine_id])
            .await
            .map_err(drop)?;
        row.map(|row| row.try_get::<_, String>(0).map_err(drop))
            .transpose()
    }
}

/// The project that confines a GET row's caller when the request names no `project_id`.
fn selectorless_confinement(parts: &Parts) -> Option<String> {
    if parts.method != Method::GET || !is_read_row(parts.uri.path()) {
        return None;
    }
    let Some(Admission::Admitted(Caller::BrowserConfined(confinement))) =
        parts.extensions.get::<Admission>()
    else {
        return None;
    };
    let named = parts
        .uri
        .query()
        .map(query_pairs)
        .unwrap_or_default()
        .iter()
        .any(|(key, _)| key == "project_id");
    (!named).then(|| confinement.project_id.clone())
}

/// Resolve the project of a confined caller's selectorless GET, once, and forward it as
/// `project_id`. Every other request passes unchanged. Fails closed: with no checkouts to read
/// or a failed read the answer is 503 `admission_unavailable`, and a project other than the
/// caller's, or none, is 403 `Browser project mismatch`.
pub(crate) async fn confined_project(
    checkouts: Option<&Checkouts>,
    parts: &mut Parts,
) -> Result<(), Refusal> {
    let Some(confined) = selectorless_confinement(parts) else {
        return Ok(());
    };
    let resolved = match checkouts {
        Some(checkouts) => checkouts.first_local_project().await,
        None => Err(()),
    };
    match resolved.map_err(|()| unavailable())? {
        Some(project) if project == confined => {
            parts.uri = with_selector(&parts.uri, &project).ok_or_else(unavailable)?;
            Ok(())
        }
        Some(_) | None => Err(Refusal {
            status: StatusCode::FORBIDDEN,
            code: None,
            message: BROWSER_PROJECT_MISMATCH.into(),
        }),
    }
}

fn unavailable() -> Refusal {
    Refusal::new(StatusCode::SERVICE_UNAVAILABLE, Some(ADMISSION_UNAVAILABLE))
}

/// `uri` with `project_id=<project>` appended to its query.
fn with_selector(uri: &Uri, project: &str) -> Option<Uri> {
    let target = match uri.query() {
        Some(query) if !query.is_empty() => {
            format!("{}?{query}&project_id={project}", uri.path())
        }
        _ => format!("{}?project_id={project}", uri.path()),
    };
    let mut parts = uri.clone().into_parts();
    parts.path_and_query = Some(PathAndQuery::try_from(target).ok()?);
    Uri::from_parts(parts).ok()
}
