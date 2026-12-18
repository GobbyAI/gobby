//! The web chat runtime's per-provider health, as `WebChatRuntimeManager.health` reports it.

use std::sync::{Mutex, MutexGuard, PoisonError};

/// A daemon-owned web chat backend whose health is latched at its start and stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManagedBackend {
    Codex,
    Grok,
    Droid,
    Agy,
}

/// One provider's availability and startup error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendHealth {
    pub available: bool,
    pub startup_error: Option<String>,
}

/// Host reads Python makes on every health call.
pub trait HealthProbe {
    /// Whether `binary` resolves on `PATH`.
    fn on_path(&self, binary: &str) -> bool;
    /// The Antigravity version gate's refusal reason, or `None` when the installed version is
    /// supported.
    fn agy_unsupported(&self) -> Option<String>;
}

/// The latched health of each managed backend.
pub struct ProviderHealthState {
    backends: Mutex<[BackendHealth; 4]>,
}

impl Default for ProviderHealthState {
    fn default() -> Self {
        let idle = BackendHealth {
            available: false,
            startup_error: None,
        };
        Self {
            backends: Mutex::new([idle.clone(), idle.clone(), idle.clone(), idle]),
        }
    }
}

impl ProviderHealthState {
    fn lock(&self) -> MutexGuard<'_, [BackendHealth; 4]> {
        self.backends.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record one finished backend start; `ready` says whether its client or CLI was found.
    pub fn started(&self, _backend: ManagedBackend, _ready: bool) {}

    /// Record one backend stop.
    pub fn stopped(&self, _backend: ManagedBackend) {}

    /// One provider's health for the providers list.
    pub fn health(&self, _provider: &str, _probe: &dyn HealthProbe) -> BackendHealth {
        self.lock()[0].clone()
    }
}
