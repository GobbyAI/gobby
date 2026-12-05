//! The `runtime` route family: `/api/runtime/*` and `/api/config/*`, served by
//! gdaemon from Python's published state, with Python as the proxy target.

pub mod capabilities;
pub mod classifier;
pub mod config;
pub mod config_write;
pub mod embedding_switch;
mod grant;
mod handshake;
pub mod json;
pub mod preview;
pub mod probe;
mod prompt_variables;
pub mod prompts;
pub mod pystr;
mod secret_routes;
pub mod secret_write;
pub mod secrets;
pub mod validation;
mod verify;
pub mod yaml;

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use axum::Router;
use axum::http::request::Parts;
use axum::http::{Method, StatusCode};
use axum::routing::{MethodFilter, MethodRouter, on};
use gobby_core::admission::{self, CallerClass};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{ProxiedCheck, RouteFamily};

/// One natively served route. `path` uses axum 0.8 route syntax; `callers` are the
/// admitted caller classes the family serves it for.
pub struct NativeRoute {
    pub method: Method,
    pub path: &'static str,
    pub callers: &'static [CallerClass],
    pub gate: Option<fn(&Parts) -> bool>,
}

/// Every route the family serves; requests matching no row reach Python.
pub const NATIVE_ROUTES: &[NativeRoute] = &[
    NativeRoute {
        method: Method::GET,
        path: "/api/config/effective",
        callers: &[CallerClass::ApiKey],
        gate: None,
    },
    NativeRoute {
        method: Method::GET,
        path: "/api/runtime/config",
        callers: &[CallerClass::ApiKey],
        gate: Some(grant::interactive_gate),
    },
    NativeRoute {
        method: Method::POST,
        path: "/api/runtime/handshake",
        callers: &[CallerClass::ApiKey],
        gate: None,
    },
    NativeRoute {
        method: Method::GET,
        path: "/api/config/prompts",
        callers: OPERATOR_CALLERS,
        gate: None,
    },
    NativeRoute {
        method: Method::GET,
        path: "/api/config/prompts/{*path}",
        callers: OPERATOR_CALLERS,
        gate: None,
    },
    NativeRoute {
        method: Method::PUT,
        path: "/api/config/prompts/{*path}",
        callers: OPERATOR_CALLERS,
        gate: None,
    },
    NativeRoute {
        method: Method::DELETE,
        path: "/api/config/prompts/{*path}",
        callers: OPERATOR_CALLERS,
        gate: None,
    },
    NativeRoute {
        method: Method::GET,
        path: "/api/config/secrets",
        callers: OPERATOR_CALLERS,
        gate: None,
    },
    NativeRoute {
        method: Method::POST,
        path: "/api/config/secrets",
        callers: OPERATOR_CALLERS,
        gate: None,
    },
    NativeRoute {
        method: Method::DELETE,
        path: "/api/config/secrets/{name}",
        callers: OPERATOR_CALLERS,
        gate: Some(secret_routes::names_one_segment),
    },
    NativeRoute {
        method: Method::POST,
        path: "/api/config/validation-detection/preview",
        callers: OPERATOR_CALLERS,
        gate: None,
    },
];

/// The prompt, secret and preview rows serve the operator: an API key or an unconfined
/// browser session. Every other class, agents included, is forwarded to Python.
const OPERATOR_CALLERS: &[CallerClass] = &[CallerClass::ApiKey, CallerClass::Browser];

/// State shared by every native handler of the family.
pub(crate) struct RuntimeState {
    pool: Arc<Pool>,
    home: PathBuf,
    /// The daemon's project, resolved from the working directory at construction.
    project: Option<String>,
}

/// The `runtime` family over the shared gdaemon pool and the Gobby home.
pub struct RuntimeFamily {
    state: Arc<RuntimeState>,
}

impl RuntimeFamily {
    /// The family over `pool` and `home`. The daemon project is resolved once, from
    /// the process working directory, as Python's daemon resolves it at start.
    pub fn new(pool: Arc<Pool>, home: PathBuf) -> Self {
        let project = std::env::current_dir()
            .ok()
            .and_then(|cwd| prompts::daemon_project(&cwd));
        Self {
            state: Arc::new(RuntimeState {
                pool,
                home,
                project,
            }),
        }
    }
}

fn handler(row: &NativeRoute) -> MethodRouter<Arc<RuntimeState>> {
    let filter = MethodFilter::try_from(row.method.clone())
        .expect("native routes use standard HTTP methods");
    match (&row.method, row.path) {
        (_, "/api/config/effective") => on(filter, config::effective),
        (_, "/api/runtime/config") => on(filter, grant::runtime_config),
        (_, "/api/runtime/handshake") => on(filter, handshake::handshake),
        (_, "/api/config/prompts") => on(filter, prompts::list),
        (&Method::GET, "/api/config/prompts/{*path}") => on(filter, prompts::detail_route),
        (&Method::PUT, "/api/config/prompts/{*path}") => on(filter, prompts::save),
        (&Method::DELETE, "/api/config/prompts/{*path}") => on(filter, prompts::reset),
        (&Method::GET, "/api/config/secrets") => on(filter, secret_routes::list),
        (&Method::POST, "/api/config/secrets") => on(filter, secret_routes::save),
        (_, "/api/config/secrets/{name}") => on(filter, secret_routes::delete),
        (_, "/api/config/validation-detection/preview") => on(filter, preview::preview),
        (method, other) => panic!("native route {method} {other} has no handler"),
    }
}

/// Whether `path` matches an axum 0.8 route `pattern`: `{name}` matches one
/// non-empty segment and `{*rest}` a non-empty remainder.
fn path_matches(pattern: &str, path: &str) -> bool {
    let mut wanted = pattern.split('/');
    let mut actual = path.split('/');
    loop {
        match (wanted.next(), actual.next()) {
            (None, None) => return true,
            // The remainder starts at the segment this arm already consumed.
            (Some(segment), part) if segment.starts_with("{*") => {
                return part.is_some_and(|part| !part.is_empty() || actual.next().is_some());
            }
            (Some(segment), Some(part)) if segment.starts_with('{') => {
                if part.is_empty() {
                    return false;
                }
            }
            (Some(segment), Some(part)) if segment == part => {}
            _ => return false,
        }
    }
}

impl<S: Clone + Send + Sync + 'static> RouteFamily<S> for RuntimeFamily {
    fn name(&self) -> &'static str {
        "runtime"
    }
    fn prefixes(&self) -> &'static [&'static str] {
        &["/api/runtime", "/api/config"]
    }
    fn router(&self) -> Router<S> {
        let routes = NATIVE_ROUTES.iter().fold(Router::new(), |routes, row| {
            routes.route(row.path, handler(row))
        });
        routes.with_state(self.state.clone())
    }
    fn claims(&self, parts: &Parts) -> bool {
        let Some(caller) = admission::of(parts).class() else {
            return false;
        };
        NATIVE_ROUTES.iter().any(|row| {
            row.method == parts.method
                && path_matches(row.path, parts.uri.path())
                && row.callers.contains(&caller)
                && row.gate.is_none_or(|gate| gate(parts))
        })
    }

    fn check_proxied<'a>(
        &'a self,
        parts: &'a Parts,
        request: &'a [u8],
        status: StatusCode,
        response: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = ProxiedCheck> + Send + 'a>> {
        Box::pin(verify::check(&self.state, parts, request, status, response))
    }
}

#[cfg(test)]
mod tests {
    use super::path_matches;

    #[test]
    fn placeholders_match_one_segment_or_a_remainder() {
        assert!(path_matches("/api/x/{id}", "/api/x/abc"));
        assert!(!path_matches("/api/x/{id}", "/api/x/"));
        assert!(!path_matches("/api/x/{id}", "/api/x/abc/def"));
        assert!(path_matches("/api/x/{*rest}", "/api/x/a/b"));
        assert!(path_matches("/api/x/{*rest}", "/api/x/a%2Fb"));
        assert!(path_matches("/api/x/{*rest}", "/api/x//"));
        assert!(!path_matches("/api/x/{*rest}", "/api/x/"));
        assert!(!path_matches("/api/x/{*rest}", "/api/x"));
        assert!(!path_matches("/api/x/effective", "/api/x/other"));
    }
}
