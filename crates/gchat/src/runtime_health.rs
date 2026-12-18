//! The web chat runtime's per-provider health, as `WebChatRuntimeManager.health` reports it.

use std::sync::{Mutex, MutexGuard, PoisonError};

/// Python's initial Codex health, before any start.
const CODEX_NOT_CONFIGURED: &str = "Codex app-server client not configured";
const CLAUDE_MISSING: &str = "claude CLI not found in PATH";
const UNKNOWN: &str = "unknown";

/// A daemon-owned web chat backend whose health is latched at its start and stop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManagedBackend {
    Codex,
    Grok,
    Droid,
    Agy,
}

impl ManagedBackend {
    fn slot(self) -> usize {
        self as usize
    }

    /// Python's start failure when neither a client nor the CLI was found.
    fn missing_cli(self) -> &'static str {
        match self {
            Self::Codex => "codex CLI not found in PATH",
            Self::Grok => "Grok CLI not found in PATH",
            Self::Droid => "droid CLI not found in PATH",
            Self::Agy => "agy CLI not found in PATH",
        }
    }

    /// Codex and the ACP backends return early from a start once available; droid and agy
    /// probe again on every start.
    fn keeps_available(self) -> bool {
        matches!(self, Self::Codex | Self::Grok)
    }
}

/// One provider's availability and startup error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendHealth {
    pub available: bool,
    pub startup_error: Option<String>,
}

impl BackendHealth {
    fn available() -> Self {
        Self {
            available: true,
            startup_error: None,
        }
    }

    fn unavailable(startup_error: Option<&str>) -> Self {
        Self {
            available: false,
            startup_error: startup_error.map(str::to_owned),
        }
    }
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
        let idle = BackendHealth::unavailable(None);
        Self {
            backends: Mutex::new([
                BackendHealth::unavailable(Some(CODEX_NOT_CONFIGURED)),
                idle.clone(),
                idle.clone(),
                idle,
            ]),
        }
    }
}

impl ProviderHealthState {
    fn lock(&self) -> MutexGuard<'_, [BackendHealth; 4]> {
        self.backends.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Record one finished backend start; `ready` says whether its client or CLI was found.
    pub fn started(&self, backend: ManagedBackend, ready: bool) {
        let mut backends = self.lock();
        let slot = &mut backends[backend.slot()];
        if backend.keeps_available() && slot.available {
            return;
        }
        *slot = if ready {
            BackendHealth::available()
        } else {
            BackendHealth::unavailable(Some(backend.missing_cli()))
        };
    }

    /// Record one backend stop.
    pub fn stopped(&self, backend: ManagedBackend) {
        self.lock()[backend.slot()] = BackendHealth::unavailable(None);
    }

    /// One provider's health for the providers list. Claude's `PATH` lookup and the
    /// Antigravity version gate run on every call, as in Python.
    pub fn health(&self, provider: &str, probe: &dyn HealthProbe) -> BackendHealth {
        let backend = match provider {
            "claude" if probe.on_path("claude") => return BackendHealth::available(),
            "claude" => return BackendHealth::unavailable(Some(CLAUDE_MISSING)),
            "codex" => ManagedBackend::Codex,
            "grok" => ManagedBackend::Grok,
            "droid" => ManagedBackend::Droid,
            "agy" => match probe.agy_unsupported() {
                Some(reason) => return BackendHealth::unavailable(Some(&reason)),
                None => ManagedBackend::Agy,
            },
            _ => return BackendHealth::unavailable(Some(UNKNOWN)),
        };
        self.lock()[backend.slot()].clone()
    }
}
