//! The `/api/auth/` routes and what they share: password verification, the login
//! limiter, request bodies and the `auth_sessions` store.
//!
//! [`AuthFamily`] claims Python's nine routes (`src/gobby/servers/routes/auth.py:133-200`,
//! `src/gobby/servers/routes/api_keys.py:116-187`,
//! `src/gobby/servers/routes/browser_sign_in.py:116-245`) and keeps the state they share for the
//! life of the process. Its default backend is Proxy, and under it no claim is consulted.

pub mod body;
pub mod bootstrap;
pub mod keys;
pub mod limiter;
pub mod liveness;
pub mod login;
pub mod password;
pub mod sessions;
pub mod sign_in;
pub mod status;

use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::body::Body;
use axum::http::request::Parts;
use axum::http::{Method, Request, Response};
use gobby_core::admission::{Admission, BrowserScope, Caller, ObjectScope};
use gobby_core::bootstrap::{DEFAULT_BIND_HOST, read_hub_database_bootstrap_file};
use gobby_core::database_concurrency::MIN_EXECUTOR_WORKERS;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::HookError;
use gobby_core::machine::read_machine_id_from_home;
use gobby_core::route_family::{
    BoxFut, Credential, Gate, Kind, PathMatch, PeerRule, RouteClaim, RouteFamily,
};
use tokio::sync::Semaphore;

use crate::front_door::admission::browser::BrowserTesting;
use crate::front_door::auth::{KeyIdentity, ResolvedKey};
use crate::front_door::browser_testing::LocalAddress;
use crate::front_door::{FrontDoorState, request_path, ws};
use crate::ui_serving::config::UiSettings;
use bootstrap::Bootstrap;
use keys::{KEYS_PATH, KeyRequest, KeyRoutes};
use limiter::{KeyConfig, LoginLimiter, MonotonicClock, SystemClock};
use login::{Login, verification_permits};
use password::{Argon2idKdf, PasswordKdf};
use sign_in::{CONSUME_PATH, MINT_PATH, SignIn, SignInLinks, SignInRequest};
use status::{LOGOUT_PATH, STATUS_PATH, StatusRequest, StatusRoutes};

/// The nine routes. The revoke row's segment also takes `/api/auth/keys` and every path under it,
/// and the family passes on each that is not one key's.
static CLAIMS: [RouteClaim; 9] = [
    claim(Method::POST, PathMatch::Exact(login::PATH)),
    claim(Method::GET, PathMatch::Exact(STATUS_PATH)),
    claim(Method::POST, PathMatch::Exact(LOGOUT_PATH)),
    claim(Method::GET, PathMatch::Exact(KEYS_PATH)),
    claim(Method::POST, PathMatch::Exact(KEYS_PATH)),
    claim(Method::DELETE, PathMatch::Segment(KEYS_PATH)),
    claim(Method::POST, PathMatch::Exact(bootstrap::PATH)),
    claim(Method::POST, PathMatch::Exact(MINT_PATH)),
    claim(Method::GET, PathMatch::Exact(CONSUME_PATH)),
];

/// A row that runs once the refusal gate and authentication have passed the request on.
const fn claim(method: Method, path: PathMatch) -> RouteClaim {
    RouteClaim {
        method: Some(method),
        path,
        gate: Gate::AfterRefusal,
        credential: Credential::AfterAuthenticate,
        peer: PeerRule::Any,
        kind: Kind::Any,
    }
}

/// The one auth family the daemon registers.
pub static AUTH: AuthFamily = AuthFamily::new();

/// The auth routes as one route family, verifying passwords with `K` and timing failed logins
/// and pending sign-in links on `C`.
pub struct AuthFamily<K = Argon2idKdf, C = SystemClock> {
    kdf: K,
    clock: C,
    routes: OnceLock<AuthRoutes<K, C>>,
}

impl AuthFamily {
    /// The family over Argon2id and the system's monotonic clock.
    pub const fn new() -> Self {
        Self::with(Argon2idKdf, SystemClock)
    }
}

impl Default for AuthFamily {
    fn default() -> Self {
        Self::new()
    }
}

impl<K, C> AuthFamily<K, C> {
    /// The family over `kdf` and `clock`, whose handlers no start hook has built yet.
    pub const fn with(kdf: K, clock: C) -> Self {
        Self {
            kdf,
            clock,
            routes: OnceLock::new(),
        }
    }
}

/// The handlers over one process's state: one failed-login limiter and one set of verification
/// permits behind login and `keys/bootstrap`, and one set of pending links behind both sign-in
/// routes.
struct AuthRoutes<K, C> {
    login: Login<K, C>,
    bootstrap: Bootstrap<K, C>,
    status: StatusRoutes,
    keys: KeyRoutes,
    sign_in: SignIn<C>,
    /// Bootstrap's `bind_host`, which the failed-login key reads.
    bind_host: String,
}

impl<K, C> AuthRoutes<K, C>
where
    K: PasswordKdf + Clone + Send + Sync + 'static,
    C: MonotonicClock + Clone + 'static,
{
    /// The handlers over the context's pool and home. It opens no connection, and a context with
    /// no pool gives the answers of a daemon with no hub database.
    ///
    /// The permits number the resolved executor's workers. A start that resolved no budget has no
    /// such number, so they number the fewest the resolver accepts, for the life of the process.
    /// Python has no such start: `init_runtime_capacity` resolves the number or fails
    /// (`src/gobby/runner_init/storage.py:99-112`).
    ///
    /// A home whose machine id cannot be read leaves it empty, which names no machine.
    ///
    /// # Errors
    ///
    /// The home's bootstrap file cannot be read, so the daemon's bind host is unknown.
    fn from_context(ctx: &FamilyContext, kdf: &K, clock: &C) -> anyhow::Result<Self> {
        let home = ctx.home();
        let bootstrap_path = gobby_core::bootstrap::runtime_bootstrap_path(home);
        let bind_host = read_hub_database_bootstrap_file(&bootstrap_path)?.map_or_else(
            || DEFAULT_BIND_HOST.to_owned(),
            |bootstrap| bootstrap.bind_host,
        );
        let machine_id = read_machine_id_from_home(home).unwrap_or_default();
        let pool = ctx.serve_pool();
        let permits = ctx.budget().map_or_else(
            || Arc::new(Semaphore::new(MIN_EXECUTOR_WORKERS as usize)),
            verification_permits,
        );
        let limiter = Arc::new(LoginLimiter::with_clock(clock.clone()));
        let links = Arc::new(SignInLinks::with_clock(clock.clone()));
        let kdf = Arc::new(kdf.clone());
        Ok(Self {
            login: Login::new(
                pool.clone(),
                Arc::clone(&permits),
                Arc::clone(&limiter),
                Arc::clone(&kdf),
            ),
            bootstrap: Bootstrap::new(pool.clone(), permits, limiter, kdf),
            status: StatusRoutes::new(pool.clone(), Some(home.to_owned()), bootstrap_path),
            keys: KeyRoutes::new(pool.clone(), machine_id.clone()),
            sign_in: SignIn::new(pool, links, home.to_owned(), machine_id),
            bind_host,
        })
    }

    /// Answer a request one of the rows claimed, or pass it on: a `DELETE` that names no one key,
    /// and the sign-in pair while Python owns class B cookies, since a managed link's session is
    /// one only its owner can verify.
    async fn serve(
        &self,
        state: &FrontDoorState,
        peer: SocketAddr,
        request: Request<Body>,
    ) -> Result<Request<Body>, Box<Response<Body>>> {
        let path = request_path::of(&request).into_owned();
        let (parts, body) = request.into_parts();
        let registry = match &state.browser_testing {
            BrowserTesting::Native { registry, .. } => Some(registry.as_ref()),
            BrowserTesting::Python => None,
        };
        let settings = UiSettings::from_values(&state.context.config_epoch().active_values);
        let config = Some(KeyConfig {
            settings: &settings,
            bind_host: &self.bind_host,
        });
        let headers = &parts.headers;
        let stamp = stamp(&parts);
        let key = KeyRequest { headers, stamp };
        let observed = Some(peer.ip());
        let answer = match (parts.method.as_str(), path.as_str(), registry) {
            ("POST", login::PATH, _) => self.login.serve(observed, config, headers, body).await,
            ("POST", bootstrap::PATH, _) => {
                self.bootstrap.serve(observed, config, headers, body).await
            }
            ("GET", STATUS_PATH, _) => {
                let class_b = matches!(
                    parts.extensions.get::<Admission>(),
                    Some(Admission::Admitted(Caller::BrowserConfined(_)))
                );
                let request = StatusRequest {
                    headers,
                    peer: observed,
                    stamped: stamp.is_some(),
                    class_b,
                };
                self.status.status(request).await
            }
            ("POST", LOGOUT_PATH, registry) => self.status.logout(headers, registry).await,
            ("GET", KEYS_PATH, _) => self.keys.list(key).await,
            ("POST", KEYS_PATH, _) => self.keys.mint(key, body).await,
            ("DELETE", path, _) => match key_id(path) {
                Some(key_id) => self.keys.revoke(key, key_id).await,
                None => return Ok(Request::from_parts(parts, body)),
            },
            ("POST", MINT_PATH, Some(_)) => self.sign_in.mint(sign_in_request(&parts, peer)).await,
            ("GET", CONSUME_PATH, Some(registry)) => {
                let request = sign_in_request(&parts, peer);
                self.sign_in
                    .consume(request, parts.uri.query(), registry)
                    .await
            }
            _ => return Ok(Request::from_parts(parts, body)),
        };
        Err(Box::new(answer))
    }
}

/// The `{key_id}` of `/api/auth/keys/{key_id}`: one segment that is not empty, as Starlette
/// matches it.
fn key_id(path: &str) -> Option<&str> {
    path.strip_prefix(KEYS_PATH)?
        .strip_prefix('/')
        .filter(|key_id| !key_id.is_empty() && !key_id.contains('/'))
}

/// The API key authentication resolved for the request, if any.
fn stamp(parts: &Parts) -> Option<&KeyIdentity> {
    parts
        .extensions
        .get::<ResolvedKey>()
        .map(|ResolvedKey(identity)| identity)
}

/// What the sign-in routes read from a request the front door passed on. The front door wrote
/// `X-Forwarded-Proto` itself, from the connection.
fn sign_in_request(parts: &Parts, peer: SocketAddr) -> SignInRequest<'_> {
    SignInRequest {
        headers: &parts.headers,
        stamp: stamp(parts),
        peer: Some(peer.ip()),
        local: parts
            .extensions
            .get::<LocalAddress>()
            .map(|LocalAddress(local)| *local),
        https: parts
            .headers
            .get("x-forwarded-proto")
            .is_some_and(|scheme| scheme == "https"),
    }
}

/// The routes a class B caller is served: status and logout alone under `/api/auth/`
/// (`src/gobby/servers/browser_sessions.py:81-84`). Neither takes a selector or names an object.
struct AuthScope;

impl BrowserScope for AuthScope {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        matches!(
            (method.as_str(), path),
            ("GET", STATUS_PATH) | ("POST", LOGOUT_PATH)
        )
        .then_some(ObjectScope::ProjectSelector)
    }
}

impl<K, C> RouteFamily<FrontDoorState> for AuthFamily<K, C>
where
    K: PasswordKdf + Clone + Send + Sync + 'static,
    C: MonotonicClock + Clone + 'static,
{
    fn name(&self) -> &'static str {
        "auth"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(&AuthScope)
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        &CLAIMS
    }

    /// The WebSocket-port listener serves upgrades alone, so no plain request is claimed there.
    fn claim_enabled(&self, state: &FrontDoorState) -> bool {
        !state.ws_listener
    }

    /// Passes on an upgrade, since no auth route is a WebSocket, and every request while the
    /// start hook has built no handlers.
    fn serve_claim<'a>(
        &'a self,
        state: &'a FrontDoorState,
        peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            match self.routes.get() {
                Some(routes) if !ws::is_upgrade(request.headers()) => routes
                    .serve(state, peer, request)
                    .await
                    .map_err(|answer| *answer),
                _ => Ok(request),
            }
        })
    }

    /// Builds the handlers from the context. The hook runs only for a Native or Compare entry; a
    /// later start keeps the first state.
    fn start<'a>(&'a self, ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            if self.routes.get().is_none() {
                let routes =
                    AuthRoutes::from_context(ctx, &self.kdf, &self.clock).map_err(|error| {
                        HookError::Ordinary {
                            message: format!("{error:#}"),
                        }
                    })?;
                self.routes.get_or_init(|| routes);
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests;
