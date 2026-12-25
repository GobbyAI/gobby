use std::collections::BTreeMap;
use std::num::ParseIntError;
use std::sync::{Arc, Mutex, PoisonError};

use gobby_core::config::{ConfigSource, DaemonServedConfig};
#[cfg(any(unix, windows, test))]
use gobby_core::postgres::has_unrecognized_ssl_mode;
use gobby_core::postgres::{TlsFallback, connect_readwrite_without_grant_reporting_tls_fallback};
#[cfg(any(unix, windows, test))]
use gobby_core::postgres_pool::Pool;

use super::readiness::{ReadinessConfig, RedactedSecret};

const TARGET: &str = "gobby.daemon";

#[derive(PartialEq, Eq)]
enum Diagnostic {
    #[cfg(any(unix, windows, test))]
    UnrecognizedSslMode,
    TlsFallback(TlsFallback),
    TailscaleNodeNameUnavailable,
    InvalidPort {
        key: String,
        error: ParseIntError,
        default: u16,
    },
    UnresolvedSecretMarker {
        key: String,
    },
}

/// Conditions gathered by this start before the daemon's routed logging is available.
#[derive(Clone, Default)]
pub(crate) struct StartupDiagnostics {
    pending: Arc<Mutex<Vec<Diagnostic>>>,
}

impl StartupDiagnostics {
    pub(crate) fn tailscale_node_name_unavailable(&self) {
        self.record(Diagnostic::TailscaleNodeNameUnavailable);
    }

    #[cfg(any(unix, windows, test))]
    pub(crate) fn build_serve_pool(&self, url: &str) -> anyhow::Result<Pool> {
        let pool = crate::native_pools::build_serve(url)?;
        if has_unrecognized_ssl_mode(url) {
            self.record(Diagnostic::UnrecognizedSslMode);
        }
        Ok(pool)
    }

    pub(crate) fn connect_postgres(&self, url: &str) -> anyhow::Result<postgres::Client> {
        let diagnostics = self.clone();
        connect_readwrite_without_grant_reporting_tls_fallback(url, move |reason| {
            diagnostics.record(Diagnostic::TlsFallback(reason));
        })
    }

    pub(crate) fn readiness_config(
        &self,
        revision: i64,
        test_mode: bool,
        values: BTreeMap<String, String>,
        password: Option<RedactedSecret>,
    ) -> ReadinessConfig {
        ReadinessConfig::from_values_with_source(
            revision,
            test_mode,
            values,
            password,
            |revision, values| ReadinessSource {
                source: DaemonServedConfig::new(revision, values),
                diagnostics: self,
            },
        )
    }

    fn record(&self, diagnostic: Diagnostic) {
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if !pending.contains(&diagnostic) {
            pending.push(diagnostic);
        }
    }

    pub(crate) fn emit(&self) {
        let pending =
            std::mem::take(&mut *self.pending.lock().unwrap_or_else(PoisonError::into_inner));
        for diagnostic in pending {
            match diagnostic {
                #[cfg(any(unix, windows, test))]
                Diagnostic::UnrecognizedSslMode => tracing::debug!(
                    target: TARGET,
                    "unrecognized PostgreSQL sslmode value `<redacted>`; using parser default"
                ),
                Diagnostic::TlsFallback(error) => tracing::debug!(
                    target: TARGET,
                    "PostgreSQL sslmode=prefer TLS attempt failed; retrying without TLS: {error}"
                ),
                Diagnostic::TailscaleNodeNameUnavailable => tracing::warn!(
                    target: "gobby.mcp",
                    "/mcp exposure host not admitted; Tailscale node name unavailable"
                ),
                Diagnostic::InvalidPort {
                    key,
                    error,
                    default,
                } => tracing::warn!(
                    target: TARGET,
                    "invalid port for config key {key:?}: {error}; using default {default}"
                ),
                Diagnostic::UnresolvedSecretMarker { key } => tracing::warn!(
                    target: TARGET,
                    "failed to resolve config key {key:?}: grant-issuance bug: unresolved secret marker reached the client"
                ),
            }
        }
    }
}

struct ReadinessSource<'a> {
    source: DaemonServedConfig,
    diagnostics: &'a StartupDiagnostics,
}

impl ConfigSource for ReadinessSource<'_> {
    fn config_value(&mut self, key: &str) -> Option<String> {
        self.source.config_value(key)
    }

    fn resolve_value(&mut self, value: &str) -> anyhow::Result<String> {
        self.source.resolve_value(value)
    }

    fn warn_invalid_port(&mut self, key: &str, error: ParseIntError, default: u16) {
        self.diagnostics.record(Diagnostic::InvalidPort {
            key: key.to_owned(),
            error,
            default,
        });
    }

    fn warn_failed_resolution(&mut self, key: &str, _error: &anyhow::Error) {
        // DaemonServedConfig only fails resolution on unresolved secret markers.
        self.diagnostics.record(Diagnostic::UnresolvedSecretMarker {
            key: key.to_owned(),
        });
    }
}

#[cfg(test)]
mod tests;
