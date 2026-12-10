//! The Tasks route family: the four task reads under `/api/tasks`.
//!
//! Every other request under the prefix, writes included, is proxied unchanged whatever the
//! family's backend, and the default backend is Proxy.

use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::http::Method;
use axum::http::request::Parts;
use gobby_core::admission::{BrowserScope, ObjectScope};
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::HookError;
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, RouteFamily};

use crate::http;

const PREFIX: &str = "/api/tasks";

/// The Tasks family and the serve pool its start hook takes from the context.
pub struct TasksFamily {
    pool: Mutex<Option<Arc<Pool>>>,
}

/// The one Tasks family the daemon registers.
pub static TASKS: TasksFamily = TasksFamily::new();

impl Default for TasksFamily {
    fn default() -> Self {
        Self::new()
    }
}

impl TasksFamily {
    pub const fn new() -> Self {
        Self {
            pool: Mutex::new(None),
        }
    }

    fn pool(&self) -> Option<Arc<Pool>> {
        self.pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// A path the family reads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Read {
    List,
    /// A task, its comments or its dependency tree.
    Object,
}

/// The read `path` names, for a method the family answers on it: GET with the read, HEAD and
/// OPTIONS with Python's 405.
fn read(method: &Method, path: &str) -> Option<Read> {
    if ![Method::GET, Method::HEAD, Method::OPTIONS].contains(method) {
        return None;
    }
    let rest = path.strip_prefix(PREFIX)?;
    if rest.is_empty() {
        return Some(Read::List);
    }
    let (task, child) = match rest.strip_prefix('/')?.split_once('/') {
        Some((task, child)) => (task, Some(child)),
        None => (rest.strip_prefix('/')?, None),
    };
    (!task.is_empty() && matches!(child, None | Some("comments" | "dependencies")))
        .then_some(Read::Object)
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for TasksFamily {
    fn name(&self) -> &'static str {
        "tasks"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[PREFIX]
    }

    /// The read routes over the pool the latest start took. Each table keeps the pool its
    /// own start gave it.
    fn router(&self) -> Router<S> {
        http::router(self.pool())
    }

    fn claims(&self, parts: &Parts) -> bool {
        read(&parts.method, parts.uri.path()).is_some()
    }

    fn preflight_owned(&self, method: &Method, path: &str) -> bool {
        read(method, path).is_some()
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&TasksScope)
    }

    fn start<'a>(&'a self, ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            *self.pool.lock().unwrap_or_else(PoisonError::into_inner) = ctx.serve_pool();
            Ok(())
        })
    }
}

/// What the reads serve to a caller confined to one project.
struct TasksScope;

impl BrowserScope for TasksScope {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        Some(match read(method, path)? {
            Read::List => ObjectScope::ProjectSelector,
            Read::Object => ObjectScope::Object { kind: "task" },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_four_reads_are_owned() {
        let owned = |method: Method, path: &str| {
            read(&method, path).map(|read| if read == Read::List { "list" } else { "object" })
        };
        for (path, expected) in [
            ("/api/tasks", Some("list")),
            ("/api/tasks/%239", Some("object")),
            ("/api/tasks/1.2/comments", Some("object")),
            ("/api/tasks/1.2/dependencies", Some("object")),
            ("/api/tasks/", None),
            ("/api/tasks/1.2/", None),
            ("/api/tasks//comments", None),
            ("/api/tasks/1.2/claim", None),
            ("/api/tasks/1.2/comments/7", None),
            ("/api/tasksx", None),
        ] {
            for method in [Method::GET, Method::HEAD, Method::OPTIONS] {
                assert_eq!(owned(method.clone(), path), expected, "{method} {path}");
            }
            for method in [Method::POST, Method::PATCH, Method::PUT, Method::DELETE] {
                assert_eq!(owned(method.clone(), path), None, "{method} {path}");
            }
        }
    }
}
