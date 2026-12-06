//! Web UI serving: the settings every UI path reads, the family that owns the dev server, and
//! the HTTP proxy and the HMR socket to it.

pub mod config;
pub mod dev_proxy;
pub mod hmr;
mod lifecycle;
pub mod web_dir;

use std::ffi::OsStr;
use std::path::PathBuf;

use axum::Router;
use gobby_core::family::FamilyContext;
use gobby_core::family::lifecycle::{Activation, HookError, StopFailure, StopMode};
use gobby_core::route_family::{BoxFut, RouteFamily};
use gobby_core::vite_process::Environment;

use crate::front_door::FrontDoorState;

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
}

impl UiFamily {
    /// The family in this process's own surroundings.
    pub const fn new() -> Self {
        Self {
            surroundings: None,
            vite: ViteLifecycle::new(),
        }
    }

    /// The family in `surroundings`.
    pub const fn with(surroundings: Surroundings) -> Self {
        Self {
            surroundings: Some(surroundings),
            vite: ViteLifecycle::new(),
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

    fn start<'a>(&'a self, ctx: &'a FamilyContext) -> BoxFut<'a, Result<(), HookError>> {
        Box::pin(async move { self.vite.start(ctx) })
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

fn string_env(environment: &Environment, key: &str) -> Option<String> {
    environment
        .get(OsStr::new(key))
        .and_then(|value| value.to_str())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests;
