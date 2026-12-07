//! Web UI serving: the settings every UI path reads, the family that owns the dev server, and
//! the HTTP proxy and the HMR socket to it.

pub mod config;
pub mod dev_proxy;
mod dispatch;
pub mod hmr;
mod lifecycle;
mod static_files;
pub mod web_dir;

use std::ffi::OsStr;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::OnceLock;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, Response};
use gobby_core::admission::{BrowserScope, ObjectScope};
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::{Activation, HookError, StopFailure, StopMode};
use gobby_core::route_family::{BoxFut, RouteClaim, RouteFamily};
use gobby_core::vite_process::Environment;

use crate::front_door::FrontDoorState;
use crate::startup::StartForm;

use self::config::UiSettings;
use self::dispatch::Mount;
use self::lifecycle::ViteLifecycle;

pub static UI: UiFamily = UiFamily::new();

/// What the family takes from a process, beside its context.
#[derive(Clone, Debug)]
pub struct Surroundings {
    /// What Vite and its install inherit. It also decides where `npm` is found and whether a
    /// server that `ui.pid` names may be stopped.
    pub environment: Environment,
    /// The folder the process runs in, when it can be read.
    pub cwd: Option<PathBuf>,
}

/// The web UI as a route family. It owns the Vite server of a UI in dev mode.
pub struct UiFamily {
    /// This process's own when `None`.
    surroundings: Option<Surroundings>,
    vite: ViteLifecycle,
    mount: OnceLock<Option<Mount>>,
}

impl UiFamily {
    /// The family in this process's own surroundings.
    pub const fn new() -> Self {
        Self {
            surroundings: None,
            vite: ViteLifecycle::new(),
            mount: OnceLock::new(),
        }
    }

    /// The family in `surroundings`.
    pub const fn with(surroundings: Surroundings) -> Self {
        Self {
            surroundings: Some(surroundings),
            vite: ViteLifecycle::new(),
            mount: OnceLock::new(),
        }
    }
}

impl Default for UiFamily {
    fn default() -> Self {
        Self::new()
    }
}

impl RouteFamily<FrontDoorState> for UiFamily {
    fn name(&self) -> &'static str {
        "ui"
    }

    fn prefixes(&self) -> &'static [&'static str] {
        &[]
    }

    fn claims_yield_to_route_table(&self) -> bool {
        true
    }

    fn router(&self) -> Router<FrontDoorState> {
        Router::new()
    }

    fn start_rank(&self) -> u8 {
        u8::MAX
    }

    fn route_claims(&self) -> &'static [RouteClaim] {
        dispatch::CLAIMS
    }

    fn claim_enabled(&self, _state: &FrontDoorState) -> bool {
        self.mount.get().is_some_and(Option::is_some)
    }

    fn claim_preflight(
        &self,
        _state: &FrontDoorState,
        method: Option<&Method>,
        path: &str,
    ) -> bool {
        self.mount
            .get()
            .and_then(Option::as_ref)
            .is_some_and(|mount| mount.owns_preflight(method, path))
    }

    fn serve_claim<'a>(
        &'a self,
        _state: &'a FrontDoorState,
        _peer: SocketAddr,
        request: Request<Body>,
    ) -> BoxFut<'a, Result<Request<Body>, Response<Body>>> {
        Box::pin(async move {
            match self.mount.get().and_then(Option::as_ref) {
                Some(mount) => mount.serve(request).await,
                None => Ok(request),
            }
        })
    }

    fn browser_scope(&self) -> Option<&dyn BrowserScope> {
        Some(self)
    }

    fn start<'a>(&'a self, ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            self.vite.start(ctx)?;
            let settings = UiSettings::from_values(&ctx.config_epoch().active_values);
            let mount = if let Some(port) = self.vite.ui_port().filter(|_| settings.enabled) {
                let form = ctx
                    .extension::<StartForm>()
                    .map_or(StartForm::Worker, |form| *form);
                let surroundings = self.surroundings.clone().unwrap_or_else(|| Surroundings {
                    environment: std::env::vars_os().collect(),
                    cwd: std::env::current_dir().ok(),
                });
                tokio::task::spawn_blocking(move || {
                    Mount::resolve(&settings, &surroundings, form, port)
                })
                .await
                .map_err(|error| HookError::Ordinary {
                    message: error.to_string(),
                })?
            } else {
                None
            };
            let _ = self.mount.set(mount);
            Ok(())
        })
    }

    fn activate<'a>(
        &'a self,
        activation: &'a mut Activation<'_>,
    ) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move {
            self.vite.activate(activation, self.surroundings.as_ref());
            Ok(())
        })
    }

    fn deactivate<'a>(&'a self, _mode: StopMode) -> BoxFut<'a, Result<(), StopFailure>> {
        Box::pin(async move {
            self.vite.deactivate().await;
            Ok(())
        })
    }
}

impl BrowserScope for UiFamily {
    fn object_scope(&self, method: &Method, path: &str) -> Option<ObjectScope> {
        // Python's UI serves GET and HEAD and no OPTIONS; a daemon-owned path is handed
        // back to the relay unserved.
        if dispatch::daemon_owned(path) || matches!(*method, Method::GET | Method::HEAD) {
            Some(ObjectScope::ProjectSelector)
        } else {
            None
        }
    }
}

fn string_env(environment: &Environment, key: &str) -> Option<String> {
    environment
        .get(OsStr::new(key))
        .and_then(|value| value.to_str())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests;
