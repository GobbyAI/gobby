//! The Rules route family: `/api/rules` and `/api/variables`.

use std::sync::Arc;

use axum::Router;
use axum::extract::{FromRef, Request, State};
use axum::http::Method;
use axum::http::request::Parts;
use axum::routing::any;
use gobby_core::admission::{BrowserScope, ObjectScope};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::FamilyContext;
use gobby_core::route_family::RouteFamily;

use crate::registry::rules::{self, Route};

/// The native Rules family serves reads and checks authored-rule refusals.
pub struct RulesFamily;

/// The one Rules family the daemon registers.
pub static RULES: RulesFamily = RulesFamily;

struct RulesScope;

impl BrowserScope for RulesScope {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        match Route::matches(method, path)? {
            Route::CheckCreate
            | Route::Update
            | Route::Toggle
            | Route::BulkToggle
            | Route::Delete
            | Route::Audit
            | Route::Import
            | Route::VariableCreate
            | Route::VariableWrite(_) => Some(ObjectScope::Refuse),
            Route::Groups | Route::Tags | Route::List | Route::Get => {
                Some(ObjectScope::Object { kind: "rule" })
            }
            Route::VariablesList => Some(ObjectScope::Object { kind: "variable" }),
        }
    }
}

impl<S> RouteFamily<S> for RulesFamily
where
    S: Clone + Send + Sync + 'static,
    Arc<FamilyContext>: FromRef<S>,
{
    fn name(&self) -> &'static str {
        "rules"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/rules", "/api/variables"]
    }

    fn router(&self) -> Router<S> {
        let handler = any(
            |State(context): State<Arc<FamilyContext>>, request: Request| async move {
                rules::serve(&context, request).await
            },
        );
        Router::new()
            .route("/api/rules", handler.clone())
            .route("/api/rules/groups", handler.clone())
            .route("/api/rules/tags", handler.clone())
            .route("/api/rules/audit/entries", handler.clone())
            .route("/api/rules/{name}/detail", handler.clone())
            .route("/api/rules/{name}/toggle", handler.clone())
            .route("/api/rules/{name}", handler.clone())
            .route("/api/variables", handler.clone())
            .route("/api/variables/{reference}", handler.clone())
            .route("/api/variables/{reference}/toggle", handler.clone())
            .route("/api/variables/{reference}/restore-from-template", handler)
    }

    fn claims(&self, parts: &Parts) -> bool {
        Route::matches(&parts.method, parts.uri.path()).is_some()
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&RulesScope)
    }

    fn preflight_owned(&self, method: &Method, path: &str) -> bool {
        *method == Method::GET && Route::matches(method, path).is_some()
    }

    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
    }
}
