//! The `runtime` route family: `/api/runtime/*` and `/api/config/*`, served by
//! gdaemon from Python's published state, with Python as the proxy target.

pub mod capabilities;
mod challenge;
pub mod config;
mod conninfo;
mod grant;
mod handshake;
pub mod managed;
pub mod secrets;
mod verify;

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use axum::Router;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use axum::http::{Method, StatusCode};
use axum::routing::{MethodFilter, MethodRouter, on, post};
use gobby_core::admission::{self, Admission, CallerClass};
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
];

/// The family's one public row (R29): a managed challenge, claimed only for an
/// unauthenticated request that carries no Authorization header. The front door's
/// challenge surface answers interactive proofs and unknown kinds before this row is reached.
const MANAGED_CHALLENGE_PATH: &str = "/api/runtime/handshake/challenge";

fn claims_managed_challenge(parts: &Parts) -> bool {
    parts.method == Method::POST
        && parts.uri.path() == MANAGED_CHALLENGE_PATH
        && matches!(admission::of(parts), Admission::Unauthenticated)
        && !parts.headers.contains_key(AUTHORIZATION)
}

/// State shared by every native handler of the family.
pub(crate) struct RuntimeState {
    pool: Arc<Pool>,
    home: PathBuf,
}

/// The `runtime` family over the shared gdaemon pool and the Gobby home.
pub struct RuntimeFamily {
    state: Arc<RuntimeState>,
}

impl RuntimeFamily {
    pub fn new(pool: Arc<Pool>, home: PathBuf) -> Self {
        Self {
            state: Arc::new(RuntimeState { pool, home }),
        }
    }

    /// The family with no hub pool, Python's handshake without a service
    /// (runtime_handshake.py:188-190, R31): the handshake answers 503
    /// `{"detail":"handshake service unavailable"}`.
    ///
    /// Stub (plan commit 12): until commit 13 makes the state's pool optional, the pool names
    /// an address nothing listens on.
    pub fn without_service(home: PathBuf) -> Self {
        let pool = Pool::build(
            "postgresql://unavailable@127.0.0.1:1/unavailable",
            gobby_core::postgres_pool::PoolSettings {
                max_size: 2,
                application_name: "gobby-gdaemon-runtime-without-service".into(),
                acquire_timeout: std::time::Duration::from_secs(1),
            },
        )
        .expect("a static conninfo builds a lazy pool");
        Self::new(Arc::new(pool), home)
    }
}

fn handler(row: &NativeRoute) -> MethodRouter<Arc<RuntimeState>> {
    let filter = MethodFilter::try_from(row.method.clone())
        .expect("native routes use standard HTTP methods");
    match row.path {
        "/api/config/effective" => on(filter, config::effective),
        "/api/runtime/config" => on(filter, grant::runtime_config),
        "/api/runtime/handshake" => on(filter, handshake::handshake),
        other => panic!("native route {other} has no handler"),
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
            (Some(segment), _) if segment.starts_with("{*") => {
                return actual.any(|rest| !rest.is_empty());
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
        let routes = NATIVE_ROUTES.iter().fold(
            Router::new().route(MANAGED_CHALLENGE_PATH, post(challenge::answer_managed)),
            |routes, row| routes.route(row.path, handler(row)),
        );
        routes.with_state(self.state.clone())
    }
    fn claims(&self, parts: &Parts) -> bool {
        if claims_managed_challenge(parts) {
            return true;
        }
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
        assert!(!path_matches("/api/x/{*rest}", "/api/x/"));
        assert!(!path_matches("/api/x/effective", "/api/x/other"));
    }
}
