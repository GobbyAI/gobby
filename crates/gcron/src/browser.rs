//! The Cron routes a confined browser caller reaches.
//!
//! The five reads address a job or a run, which the handlers resolve within the
//! confinement's project, so another project's object reads as a 404. The five writes are
//! refused, and every other path, the protected-runs admin read included, has no scope.

use axum::http::Method;
use gobby_core::admission::{BrowserScope, ObjectScope};

use crate::http::Route;

/// The browser scope of the Cron family's business routes.
pub struct CronScope;

impl BrowserScope for CronScope {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        Some(match Route::matches(method, path)? {
            Route::ListJobs | Route::GetJob(_) | Route::ListRuns(_) => {
                ObjectScope::Object { kind: "cron_job" }
            }
            Route::GetRun(_) | Route::Output(_) => ObjectScope::Object { kind: "cron_run" },
            Route::Create
            | Route::Patch(_)
            | Route::Delete(_)
            | Route::Toggle(_)
            | Route::Run(_)
            | Route::GetJobByName
            | Route::OperatorCreate
            | Route::OperatorRuns(_)
            | Route::Park(_)
            | Route::Wake(_) => ObjectScope::Refuse,
        })
    }
}
