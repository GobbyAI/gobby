//! The Tasks route family under `/api/tasks`: the four task reads, the create, update,
//! delete and dependency edge writes, and the claim once an assignment notifier is bound.
//!
//! Every other request under the prefix is proxied unchanged whatever the
//! family's backend. A caller a browser cookie confines to
//! one project is served the reads only: the writes declare no browser scope yet, so under a
//! native class B owner they answer that caller 403.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use axum::Router;
use axum::http::request::Parts;
use axum::http::{Method, StatusCode};
use gobby_core::admission::{BrowserScope, ObjectScope};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::lifecycle::HookError;
use gobby_core::family::{FamilyContext, FramePublisher};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, ProxiedCheck, RouteFamily};

use crate::closure::{ClosureEvaluator, ClosureEvaluatorPort};
use crate::{AssignmentNotifierPort, CheckoutProbePort, http};

const PREFIX: &str = "/api/tasks";

/// The HTTP ownership enabled by each intermediate Tasks cut commit.
#[derive(Clone, Copy)]
pub enum TasksActivation {
    Reads,
    Writes,
    Close,
}

/// The Tasks family and the services its start hook takes from the context.
pub struct TasksFamily {
    activation: Option<TasksActivation>,
    pool: Mutex<Option<Arc<Pool>>>,
    publisher: Mutex<Option<Arc<dyn FramePublisher>>>,
    assignment: Mutex<Option<Arc<AssignmentNotifierPort>>>,
    probe: Mutex<Option<Arc<CheckoutProbePort>>>,
    closure_evaluator: Mutex<Option<Arc<dyn ClosureEvaluator>>>,
    home: Mutex<Option<PathBuf>>,
}

/// The complete family with a Proxy default for explicit route assembly.
pub static TASKS: TasksFamily = TasksFamily::new();

impl Default for TasksFamily {
    fn default() -> Self {
        Self::new()
    }
}

impl TasksFamily {
    pub const fn new() -> Self {
        Self::with_activation(None)
    }

    pub const fn production(activation: TasksActivation) -> Self {
        Self::with_activation(Some(activation))
    }

    const fn with_activation(activation: Option<TasksActivation>) -> Self {
        Self {
            activation,
            pool: Mutex::new(None),
            publisher: Mutex::new(None),
            assignment: Mutex::new(None),
            probe: Mutex::new(None),
            closure_evaluator: Mutex::new(None),
            home: Mutex::new(None),
        }
    }

    /// Whether the family answers the request. It takes claim only once its start has bound the
    /// assignment notifier.
    fn owns(&self, method: &Method, path: &str) -> bool {
        if read(method, path).is_some() {
            return true;
        }
        if http::claim::matches(method, path) {
            return matches!(self.activation, None | Some(TasksActivation::Close))
                && self.assignment().is_some();
        }
        match self.activation {
            None | Some(TasksActivation::Close) => write(method, path),
            Some(TasksActivation::Reads) => false,
            Some(TasksActivation::Writes) => {
                write(method, path) && !(method == Method::POST && path.ends_with("/close"))
            }
        }
    }

    fn pool(&self) -> Option<Arc<Pool>> {
        self.pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn assignment(&self) -> Option<Arc<AssignmentNotifierPort>> {
        self.assignment
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The evaluator for the family's close and implicit ancestor writes.
    pub fn closure_evaluator(&self) -> Option<Arc<dyn ClosureEvaluator>> {
        self.closure_evaluator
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

/// The native writes: create, update, delete, the two dependency edge routes, comment create
/// and delete, and the release-claim, escalate, de-escalate and reopen transitions.
fn write(method: &Method, path: &str) -> bool {
    let Some(rest) = path.strip_prefix(PREFIX) else {
        return false;
    };
    let segments: Option<Vec<&str>> = match rest.strip_prefix('/') {
        None if rest.is_empty() => Some(Vec::new()),
        None => None,
        Some(rest) => Some(rest.split('/').collect()),
    };
    let Some(segments) = segments else {
        return false;
    };
    if segments.iter().any(|segment| segment.is_empty()) {
        return false;
    }
    matches!(
        (method, segments.as_slice()),
        (
            &Method::POST,
            [] | [
                _,
                "dependencies"
                    | "comments"
                    | "release-claim"
                    | "escalate"
                    | "de-escalate"
                    | "reopen"
                    | "close"
            ]
        ) | (&Method::PATCH, [_])
            | (&Method::DELETE, [_] | [_, "dependencies" | "comments", _])
    )
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for TasksFamily {
    fn name(&self) -> &'static str {
        "tasks"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[PREFIX]
    }

    fn default_backend(&self) -> RouteBackend {
        match self.activation {
            Some(_) => RouteBackend::Native,
            None => RouteBackend::Proxy,
        }
    }

    /// The read and write routes over the pool the latest start took. Each table keeps the pool its
    /// own start gave it.
    fn router(&self) -> Router<S> {
        let publisher = self
            .publisher
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        http::router(http::Handles {
            pool: self.pool(),
            publisher,
            assignment: self.assignment(),
            probe: self
                .probe
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
            closure: self.closure_evaluator(),
            home: self
                .home
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        })
    }

    fn claims(&self, parts: &Parts) -> bool {
        self.owns(&parts.method, parts.uri.path())
    }

    fn check_proxied<'a>(
        &'a self,
        parts: &'a Parts,
        request: &'a [u8],
        status: StatusCode,
        response: &'a [u8],
    ) -> BoxFut<'a, ProxiedCheck> {
        Box::pin(http::check_proxied_close(
            self.pool(),
            parts,
            request,
            status,
            response,
        ))
    }

    fn preflight_owned(&self, method: &Method, path: &str) -> bool {
        self.owns(method, path)
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&TasksScope)
    }

    fn start<'a>(&'a self, ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            *self.pool.lock().unwrap_or_else(PoisonError::into_inner) = ctx.serve_pool();
            *self
                .publisher
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(ctx.publisher());
            *self
                .assignment
                .lock()
                .unwrap_or_else(PoisonError::into_inner) =
                ctx.extension::<AssignmentNotifierPort>();
            *self.probe.lock().unwrap_or_else(PoisonError::into_inner) =
                ctx.extension::<CheckoutProbePort>();
            *self
                .closure_evaluator
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = ctx
                .extension::<ClosureEvaluatorPort>()
                .map(|port| Arc::clone(&port.0));
            *self.home.lock().unwrap_or_else(PoisonError::into_inner) =
                Some(ctx.home().to_path_buf());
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

    #[test]
    fn create_delete_edge_and_comment_writes_are_owned() {
        for (method, path, expected) in [
            (Method::POST, "/api/tasks", true),
            (Method::DELETE, "/api/tasks/%239", true),
            (Method::POST, "/api/tasks/1.2/dependencies", true),
            (Method::DELETE, "/api/tasks/1.2/dependencies/%233", true),
            (Method::PATCH, "/api/tasks/%239", true),
            (Method::PUT, "/api/tasks/%239", false),
            (Method::DELETE, "/api/tasks", false),
            (Method::POST, "/api/tasks/%239", false),
            (Method::DELETE, "/api/tasks/", false),
            (Method::DELETE, "/api/tasks/1.2/dependencies", false),
            (Method::DELETE, "/api/tasks/1.2/dependencies/", false),
            (Method::POST, "/api/tasks/1.2/comments", true),
            (Method::DELETE, "/api/tasks/1.2/comments/7", true),
            (Method::DELETE, "/api/tasks/1.2/comments", false),
            (Method::PATCH, "/api/tasks/1.2/comments/7", false),
            (Method::POST, "/api/tasks/1.2/claim", false),
            (Method::POST, "/api/tasksx", false),
        ] {
            assert_eq!(write(&method, path), expected, "{method} {path}");
        }
    }
}
