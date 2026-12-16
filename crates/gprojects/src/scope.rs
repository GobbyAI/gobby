//! The Projects family's browser scope: which routes a caller confined to one project
//! may reach, and the kind of object each one addresses.
//!
//! Python serves a confined caller the GET rows of the inventory. The family serves HEAD
//! and OPTIONS on no row, and refuses every non-GET row to such a caller.

use axum::http::Method;
use gobby_core::admission::{BrowserScope, ObjectScope};

use crate::inventory::ROUTES;

/// The GET rows that address one object, with the kind of object each one serves. A GET
/// row that is not listed here is scoped by the project and session selectors.
const OBJECT_GETS: &[(&str, &str)] = &[
    ("/api/projects", "project"),
    ("/api/projects/{project_id}", "project"),
    ("/api/projects/{project_id}/checkouts", "project"),
    ("/api/files/projects", "project"),
    (
        "/api/chat/attachments/{attachment_id}/content",
        "attachment",
    ),
    (
        "/api/hub/chat/attachments/{attachment_id}/content",
        "attachment",
    ),
];

/// The scope of the Projects routes.
pub struct ProjectsScope;

impl BrowserScope for ProjectsScope {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        let row = route(method, path)?;
        if row.method != "GET" {
            return Some(ObjectScope::Refuse);
        }
        Some(
            match OBJECT_GETS.iter().find(|(pattern, _)| *pattern == row.path) {
                Some(&(_, kind)) => ObjectScope::Object { kind },
                None => ObjectScope::ProjectSelector,
            },
        )
    }
}

pub(crate) fn route(method: &Method, path: &str) -> Option<&'static crate::inventory::RouteRow> {
    ROUTES
        .iter()
        .find(|row| row.method == method.as_str() && segments_match(row.path, path))
}

/// True when `path` has the shape of `pattern`: the same number of segments, each literal
/// segment equal, and each `{param}` segment exactly one non-empty segment.
fn segments_match(pattern: &str, path: &str) -> bool {
    let pattern: Vec<&str> = pattern.split('/').collect();
    let path: Vec<&str> = path.split('/').collect();
    pattern.len() == path.len()
        && pattern.iter().zip(&path).all(|(want, got)| {
            if want.starts_with('{') && want.ends_with('}') {
                !got.is_empty()
            } else {
                want == got
            }
        })
}
