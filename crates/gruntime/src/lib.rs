//! The `runtime` route family: `/api/runtime/*` and `/api/config/*`, served by
//! gdaemon from Python's published state, with Python as the proxy target.

mod activation;
pub mod active_credentials;
mod active_reads;
pub mod capabilities;
mod challenge;
pub mod classifier;
pub mod config;
mod config_documents;
mod config_patch;
pub mod config_publication;
pub mod config_write;
mod conninfo;
pub mod embedding_switch;
mod endpoint_evidence;
mod grant;
mod grant_lifetime;
mod handshake;
pub mod json;
pub mod maintenance_grant;
pub mod managed;
pub mod notice;
mod presentation;
pub mod preview;
pub mod probe;
mod prompt_variables;
pub mod prompts;
pub mod pystr;
pub mod pyyaml;
pub mod reserved_names;
mod secret_routes;
pub mod secret_write;
pub mod secrets;
pub mod signed;
mod signed_family;
#[cfg(unix)]
pub mod spawn_grant;
pub mod validation;
mod verify;
pub mod yaml;

pub use config_patch::invalid_value_body;

pub use config_patch::{ConfigPatchAuthority, ConfigPatchDecision, ConfigPatcher};
pub use grant::{Fence as GrantFence, read_fence as read_grant_fence};
pub use presentation::{GrantRevocationLookupError, grant_principal_revoked};
pub use secret_routes::{OfflineSecretDeletion, delete_offline_secret, save_offline_secret};
pub use signed_family::{RUNTIME_SIGNED, RuntimeSignedFamily};

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// Construct the daemon's credential issuer using its canonical managed runtime directory.
pub fn managed_credentials_for_home(
    pool: Arc<gobby_core::postgres_pool::Pool>,
    hub_url: String,
    machine: uuid::Uuid,
    home: &std::path::Path,
) -> managed::ManagedCredentials {
    managed::ManagedCredentials::new(
        pool,
        hub_url,
        machine,
        handshake::managed_runtime_root(home),
    )
}

use axum::Router;
use axum::http::header::AUTHORIZATION;
use axum::http::request::Parts;
use axum::http::{Method, StatusCode};
use axum::routing::{MethodFilter, MethodRouter, on, post};
use gobby_core::admission::{self, Admission, CallerClass};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::family::{FamilyContext, lifecycle::HookError};
use gobby_core::postgres_pool::Pool;
use gobby_core::route_family::{BoxFut, ForwardScreen, ProxiedCheck, RouteFamily};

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
        path: "/api/config/schema",
        callers: CONFIG_READ_CALLERS,
        gate: None,
    },
    NativeRoute {
        method: Method::GET,
        path: PUBLIC_CONFIG_VALUES_PATH,
        callers: CONFIG_READ_CALLERS,
        gate: None,
    },
    NativeRoute {
        method: Method::PATCH,
        path: PUBLIC_CONFIG_VALUES_PATH,
        callers: &[
            CallerClass::ApiKey,
            CallerClass::Browser,
            CallerClass::BreakGlass,
            CallerClass::Agent,
        ],
        gate: Some(|parts| {
            parts.extensions.get::<NativeConfigPatch>().is_some()
                || admission::of(parts)
                    .class()
                    .is_some_and(|class| OPERATOR_CALLERS.contains(&class))
        }),
    },
    NativeRoute {
        method: Method::GET,
        path: "/api/config/ui-settings",
        callers: CONFIG_READ_CALLERS,
        gate: None,
    },
    NativeRoute {
        method: Method::GET,
        path: "/api/config/tool-approvals/global",
        callers: CONFIG_READ_CALLERS,
        gate: None,
    },
    NativeRoute {
        method: Method::GET,
        path: "/api/config/effective",
        callers: &[CallerClass::ApiKey],
        gate: None,
    },
    NativeRoute {
        method: Method::GET,
        path: config_documents::TEMPLATE_PATH,
        callers: OPERATOR_CALLERS,
        gate: None,
    },
    NativeRoute {
        method: Method::POST,
        path: config_documents::EXPORT_PATH,
        callers: OPERATOR_CALLERS,
        gate: None,
    },
    NativeRoute {
        method: Method::PUT,
        path: config_documents::TEMPLATE_PATH,
        callers: OPERATOR_CALLERS,
        gate: None,
    },
    NativeRoute {
        method: Method::POST,
        path: config_documents::IMPORT_PATH,
        callers: OPERATOR_CALLERS,
        gate: None,
    },
    NativeRoute {
        method: Method::GET,
        path: CONFIG_PATH,
        callers: &[CallerClass::ApiKey, CallerClass::Agent],
        gate: None,
    },
    NativeRoute {
        method: Method::POST,
        path: HANDSHAKE_PATH,
        callers: &[
            CallerClass::ApiKey,
            CallerClass::Agent,
            CallerClass::AgentRenewal,
        ],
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
    NativeRoute {
        method: Method::PUT,
        path: activation::PATH,
        callers: OPERATOR_CALLERS,
        gate: Some(activation::names_one_segment),
    },
];

/// The document, prompt, secret and preview rows serve the operator: an API key or an unconfined
/// browser session. Every other class, agents included, is forwarded to Python.
const OPERATOR_CALLERS: &[CallerClass] = &[CallerClass::ApiKey, CallerClass::Browser];

/// The public config reads (R23). Confined browsers join with their project selector (row 14).
const CONFIG_READ_CALLERS: &[CallerClass] = &[
    CallerClass::ApiKey,
    CallerClass::BreakGlass,
    CallerClass::Browser,
];

pub(crate) const HANDSHAKE_PATH: &str = "/api/runtime/handshake";
const CONFIG_PATH: &str = "/api/runtime/config";

/// The exact raw path of the native public configuration patch.
pub const PUBLIC_CONFIG_VALUES_PATH: &str = "/api/config/values";

/// Server-owned marker set when the front door selects the exact Native route.
#[derive(Clone)]
pub struct NativeConfigPatch;

/// R25's refusal arm: a refused admission on the handshake or on `GET /api/runtime/config` is the
/// family's, so the door answers the refusal and never proxies it. Only an attached admission is
/// read; a request the door never admitted is not claimed.
fn claims_refusal(parts: &Parts) -> bool {
    let route = (&parts.method, parts.uri.path());
    (route == (&Method::POST, HANDSHAKE_PATH) || route == (&Method::GET, CONFIG_PATH))
        && matches!(
            parts.extensions.get::<Admission>(),
            Some(Admission::Rejected(_))
        )
}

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

/// State shared by every native handler of the family. No pool is Python's server without the
/// services the hub backs; each route answers that as Python's does.
pub(crate) struct RuntimeState {
    pool: Option<Arc<Pool>>,
    home: PathBuf,
    context: OnceLock<FamilyContext>,
    config_write_wait: Duration,
    /// What a generation-endpoint activation probes through.
    host: probe::Host,
    /// The daemon's project, resolved from the working directory at construction.
    project: Option<String>,
}

impl RuntimeState {
    /// The hub pool. Without one, the prompt, secret and preview routes fail as their
    /// hub read fails in Python, through the route's own error answer.
    fn hub(&self) -> Result<&Arc<Pool>, managed::HubOutage> {
        self.pool.as_ref().ok_or(managed::HubOutage)
    }
}

/// The `runtime` family over the shared gdaemon pool and the Gobby home.
pub struct RuntimeFamily {
    state: Arc<RuntimeState>,
}

impl RuntimeFamily {
    /// Default maximum wait for a committed config revision to be published.
    pub const DEFAULT_CONFIG_WRITE_WAIT: Duration = Duration::from_secs(65);

    /// The family over `pool` and `home`. The daemon project is resolved once, from
    /// the process working directory, as Python's daemon resolves it at start.
    pub fn new(pool: Arc<Pool>, home: PathBuf) -> Self {
        Self::with_config_write_wait(pool, home, Self::DEFAULT_CONFIG_WRITE_WAIT)
    }

    /// Creates the runtime family with an explicit configuration publication wait.
    pub fn with_config_write_wait(
        pool: Arc<Pool>,
        home: PathBuf,
        config_write_wait: Duration,
    ) -> Self {
        let host = probe::Host::process(home.clone());
        Self::build(Some(pool), home, config_write_wait, host)
    }

    /// The family over `pool` and `home` whose generation-endpoint activation probes
    /// through `host`.
    pub fn with_host(pool: Arc<Pool>, home: PathBuf, host: probe::Host) -> Self {
        Self::build(Some(pool), home, Self::DEFAULT_CONFIG_WRITE_WAIT, host)
    }

    /// The family with no hub pool, Python's handshake without a service
    /// (runtime_handshake.py:188-190, R31): the handshake answers 503
    /// `{"detail":"handshake service unavailable"}`.
    pub fn without_service(home: PathBuf) -> Self {
        let host = probe::Host::process(home.clone());
        Self::build(None, home, Self::DEFAULT_CONFIG_WRITE_WAIT, host)
    }

    /// The daemon project is resolved once, from the process working directory, as
    /// Python's daemon resolves it at start.
    fn build(
        pool: Option<Arc<Pool>>,
        home: PathBuf,
        config_write_wait: Duration,
        host: probe::Host,
    ) -> Self {
        let project = std::env::current_dir()
            .ok()
            .and_then(|cwd| prompts::daemon_project(&cwd));
        Self {
            state: Arc::new(RuntimeState {
                pool,
                home,
                context: OnceLock::new(),
                config_write_wait,
                host,
                project,
            }),
        }
    }
}

fn handler(row: &NativeRoute) -> MethodRouter<Arc<RuntimeState>> {
    let filter = MethodFilter::try_from(row.method.clone())
        .expect("native routes use standard HTTP methods");
    match (&row.method, row.path) {
        (&Method::GET, "/api/config/schema") => on(filter, config::schema),
        (&Method::GET, PUBLIC_CONFIG_VALUES_PATH) => on(filter, active_reads::values),
        (&Method::PATCH, PUBLIC_CONFIG_VALUES_PATH) => on(filter, config_patch::patch),
        (&Method::GET, config_documents::TEMPLATE_PATH)
        | (&Method::POST, config_documents::EXPORT_PATH) => on(filter, config_documents::export),
        (&Method::PUT, config_documents::TEMPLATE_PATH)
        | (&Method::POST, config_documents::IMPORT_PATH) => on(filter, config_documents::replace),
        (&Method::GET, "/api/config/ui-settings") => on(filter, active_reads::ui_settings),
        (&Method::GET, "/api/config/tool-approvals/global") => {
            on(filter, active_reads::global_approvals)
        }
        (_, "/api/config/effective") => on(filter, config::effective),
        (_, CONFIG_PATH) => on(filter, grant::runtime_config),
        (_, HANDSHAKE_PATH) => on(filter, handshake::handshake),
        (_, "/api/config/prompts") => on(filter, prompts::list),
        (&Method::GET, "/api/config/prompts/{*path}") => on(filter, prompts::detail_route),
        (&Method::PUT, "/api/config/prompts/{*path}") => on(filter, prompts::save),
        (&Method::DELETE, "/api/config/prompts/{*path}") => on(filter, prompts::reset),
        (&Method::GET, "/api/config/secrets") => on(filter, secret_routes::list),
        (&Method::POST, "/api/config/secrets") => on(filter, secret_routes::save),
        (_, "/api/config/secrets/{name}") => on(filter, secret_routes::delete),
        (_, "/api/config/validation-detection/preview") => on(filter, preview::preview),
        (_, activation::PATH) => on(filter, activation::activate),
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
    fn start<'a>(&'a self, context: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        self.state.context.get_or_init(|| context.clone());
        Box::pin(async { Ok(()) })
    }

    fn name(&self) -> &'static str {
        "runtime"
    }
    fn default_backend(&self) -> RouteBackend {
        RouteBackend::Native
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
        if claims_managed_challenge(parts) || claims_refusal(parts) {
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
    /// Python's save ignores `project_id` and writes the global secret, so a save is checked
    /// before any forward and only a plainly global one reaches Python.
    fn forward_screen(&self, method: &Method, path: &str) -> Option<ForwardScreen> {
        secret_routes::is_save_route(method, path)
            .then_some(secret_routes::screen_forward as ForwardScreen)
    }

    fn check_proxied<'a>(
        &'a self,
        parts: &'a Parts,
        request: &'a [u8],
        status: StatusCode,
        response: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = ProxiedCheck> + Send + 'a>> {
        if admission::of(parts)
            .class()
            .is_some_and(|class| OPERATOR_CALLERS.contains(&class))
        {
            match (&parts.method, parts.uri.path()) {
                (&Method::PATCH, PUBLIC_CONFIG_VALUES_PATH) => {
                    return Box::pin(config_patch::check_proxied(
                        &self.state,
                        request,
                        status,
                        response,
                    ));
                }
                (&Method::POST, config_documents::EXPORT_PATH) => {
                    return Box::pin(config_documents::check_export(
                        &self.state,
                        status,
                        response,
                    ));
                }
                (&Method::PUT, config_documents::TEMPLATE_PATH)
                | (&Method::POST, config_documents::IMPORT_PATH) => {
                    return Box::pin(config_documents::check_replacement(
                        &self.state,
                        request,
                        status,
                        response,
                    ));
                }
                (&Method::PUT, path) if path_matches(activation::PATH, path) => {
                    return Box::pin(activation::check_proxied(
                        &self.state,
                        parts,
                        request,
                        status,
                        response,
                    ));
                }
                _ => {}
            }
        }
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
