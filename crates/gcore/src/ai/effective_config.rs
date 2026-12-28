use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime};

use serde::Deserialize;
use thiserror::Error;

#[cfg(feature = "postgres")]
use crate::ai_context::PostgresAiConfigSource;
use crate::ai_context::{AiConfigSource, NoPrimaryAiConfigSource};
use crate::config::{ConfigSource, DaemonOrPrimary, DaemonServedConfig, contains_secret_marker};

pub const EFFECTIVE_CONFIG_PATH: &str = "/api/config/effective";

const EFFECTIVE_CONFIG_TIMEOUT: Duration = Duration::from_secs(5);
const EFFECTIVE_CONFIG_SHARE_TTL: Duration = Duration::from_secs(30);
const EFFECTIVE_CONFIG_LOCK_STALE_AFTER: Duration = Duration::from_secs(10);
const POSTGRES_DSN_KEY: &str = "databases.postgres.dsn";
const MANAGED_EXECUTION_BOOTSTRAP_ENV: &str = "GOBBY_MANAGED_EXECUTION_BOOTSTRAP";

pub type EffectiveConfigLayers = DaemonServedConfig;
pub type EffectiveLocalAiSource = AiConfigSource<DaemonOrPrimary<NoPrimaryAiConfigSource>>;

#[cfg(feature = "postgres")]
pub type EffectivePostgresAiSource<'a> = AiConfigSource<
    DaemonOrPrimary<
        PostgresAiConfigSource<'a, fn(&str, &mut postgres::Client) -> anyhow::Result<String>>,
    >,
>;

#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum EffectiveConfigError {
    #[error("daemon effective config request failed: {kind}")]
    Transport { kind: EffectiveConfigTransportKind },
    #[error("daemon effective config request failed with HTTP {status}")]
    HttpStatus { status: u16 },
    #[error("daemon effective config protocol failure at HTTP {status}: {reason}")]
    Protocol { status: u16, reason: &'static str },
    #[error("daemon effective config contract failure for key {key:?}: {reason}")]
    Contract { key: String, reason: &'static str },
    #[error("daemon effective config local configuration failure: {reason}")]
    LocalConfiguration { reason: &'static str },
}

#[derive(Debug, Clone, Copy, Error, PartialEq, Eq)]
pub enum EffectiveConfigTransportKind {
    #[error("daemon could not be reached (timeout)")]
    Timeout,
    #[error("daemon could not be reached (unreachable)")]
    Unreachable,
    #[error("daemon could not be reached (other transport error)")]
    Other,
}

#[derive(Debug, Clone)]
pub enum EffectiveConfigState {
    Available(EffectiveConfigLayers),
    Failed(EffectiveConfigError),
}

#[derive(Deserialize)]
struct EffectiveConfigEnvelope {
    revision: i64,
    config: BTreeMap<String, String>,
}

static EFFECTIVE_CONFIG_STATE: OnceLock<EffectiveConfigState> = OnceLock::new();

pub fn daemon_mode_layers() -> Result<EffectiveConfigLayers, EffectiveConfigError> {
    layers_from_state(effective_config_state())
}

pub fn daemon_mode_layers_at(
    base_url: &str,
    gobby_home: &Path,
) -> Result<EffectiveConfigLayers, EffectiveConfigError> {
    if let Some(path) = std::env::var_os(MANAGED_EXECUTION_BOOTSTRAP_ENV) {
        let grant = crate::grant::load_grant_file(Path::new(&path)).map_err(|error| {
            tracing::warn!(
                error_class = error.cli_code(),
                "managed grant file could not be loaded"
            );
            EffectiveConfigError::LocalConfiguration {
                reason: "managed grant file could not be loaded",
            }
        })?;
        let started = Instant::now();
        let mut acquisition_reachable = None;
        let settings = (|| {
            let mut request = crate::grant::AcquireRequest::from_process_for_project_id(
                &grant.principal.project_id,
            )?;
            request.home = Some(gobby_home);
            request.daemon_url = Some(base_url.to_owned());
            request.deadline = Some(EFFECTIVE_CONFIG_TIMEOUT);
            let acquired = crate::grant::acquire_with_reachability(&request).map_err(
                |(error, reachable)| {
                    acquisition_reachable = reachable;
                    error
                },
            )?;
            match acquired.settings {
                Some(settings) => Ok(settings),
                None if acquired.daemon_reachable => {
                    let bearer = crate::local_token::read_api_key_for(gobby_home).ok();
                    let remaining = EFFECTIVE_CONFIG_TIMEOUT.saturating_sub(started.elapsed());
                    if remaining.is_zero() {
                        return Err(crate::grant::GrantError::Timeout);
                    }
                    crate::grant::fetch_runtime_config(
                        base_url,
                        &acquired.bundle,
                        bearer.as_deref(),
                        remaining,
                    )
                }
                None => Err(crate::grant::GrantError::DaemonRequired),
            }
        })()
        .map_err(|error| {
            tracing::warn!(
                error_class = error.cli_code(),
                "managed runtime config fetch failed"
            );
            match error {
                crate::grant::GrantError::Timeout => EffectiveConfigError::Transport {
                    kind: EffectiveConfigTransportKind::Timeout,
                },
                crate::grant::GrantError::DaemonRequired => EffectiveConfigError::Transport {
                    kind: EffectiveConfigTransportKind::Unreachable,
                },
                // Acquisition retains a stale grant's schema error offline. For
                // config consumers, an unavailable refresh is a transport failure.
                crate::grant::GrantError::SchemaMismatch { .. }
                    if acquisition_reachable == Some(false) =>
                {
                    EffectiveConfigError::Transport {
                        kind: EffectiveConfigTransportKind::Unreachable,
                    }
                }
                _ => EffectiveConfigError::LocalConfiguration {
                    reason: "managed runtime config fetch failed",
                },
            }
        })?;
        validate_served_values(&settings.settings)?;
        return Ok(DaemonServedConfig::new(
            settings.config_revision,
            settings.settings,
        ));
    }
    shared_effective_config(base_url, gobby_home)
}

pub fn fetch_daemon_served_config_at(
    base_url: &str,
    token: Option<&str>,
) -> Result<DaemonServedConfig, EffectiveConfigError> {
    fetch_daemon_served_config_at_with_timeout(base_url, token, EFFECTIVE_CONFIG_TIMEOUT)
}

fn fetch_daemon_served_config_at_with_timeout(
    base_url: &str,
    token: Option<&str>,
    timeout: Duration,
) -> Result<DaemonServedConfig, EffectiveConfigError> {
    let (status, body) = fetch_config_body(base_url, EFFECTIVE_CONFIG_PATH, token, timeout)?;
    parse_served_body(&body).map_err(|error| match error {
        EffectiveConfigError::Protocol { reason, .. } => {
            EffectiveConfigError::Protocol { status, reason }
        }
        other => other,
    })
}

/// One slow effective-config fetch serves every concurrent gcode sync.
///
/// Each vector sync resolves this endpoint. A file lock queues the callers,
/// and a short-lived cache lets the waiters reuse the winner's response
/// instead of opening another daemon request.
fn shared_effective_config(
    base_url: &str,
    gobby_home: &Path,
) -> Result<DaemonServedConfig, EffectiveConfigError> {
    if let Some(config) = read_fresh_effective_cache(gobby_home) {
        return Ok(config);
    }
    let directory = gobby_home.join("grants");
    fs::create_dir_all(&directory).map_err(|_| EffectiveConfigError::LocalConfiguration {
        reason: "effective config cache directory could not be created",
    })?;
    let _lock = crate::grant::lock_with_deadline(
        &directory.join(".effective-config.lock"),
        EFFECTIVE_CONFIG_LOCK_STALE_AFTER,
        Instant::now() + EFFECTIVE_CONFIG_TIMEOUT,
    )
    .map_err(share_lock_error)?;
    if let Some(config) = read_fresh_effective_cache(gobby_home) {
        return Ok(config);
    }
    let token = crate::local_token::read_api_key_for(gobby_home).ok();
    let (status, body) = fetch_config_body(
        base_url,
        EFFECTIVE_CONFIG_PATH,
        token.as_deref(),
        EFFECTIVE_CONFIG_TIMEOUT,
    )?;
    let config = parse_served_body(&body).map_err(|error| match error {
        EffectiveConfigError::Protocol { reason, .. } => {
            EffectiveConfigError::Protocol { status, reason }
        }
        other => other,
    })?;
    let _ = fs::write(directory.join("effective-config.json"), body);
    Ok(config)
}

fn parse_served_body(body: &str) -> Result<DaemonServedConfig, EffectiveConfigError> {
    let envelope: EffectiveConfigEnvelope =
        serde_json::from_str(body).map_err(|_| EffectiveConfigError::Protocol {
            status: 200,
            reason: "response did not match the required config envelope",
        })?;
    validate_served_values(&envelope.config)?;
    Ok(DaemonServedConfig::new(envelope.revision, envelope.config))
}

fn read_fresh_effective_cache(gobby_home: &Path) -> Option<DaemonServedConfig> {
    let path = gobby_home.join("grants").join("effective-config.json");
    let modified = fs::metadata(&path).ok()?.modified().ok()?;
    if SystemTime::now().duration_since(modified).ok()? > EFFECTIVE_CONFIG_SHARE_TTL {
        return None;
    }
    let config = parse_served_body(&fs::read_to_string(path).ok()?).ok()?;
    if cached_revision_matches(gobby_home, config.revision()) {
        Some(config)
    } else {
        None
    }
}

/// `None` means this home has no Postgres DSN, so the mtime window is the only key.
#[cfg(not(feature = "postgres"))]
fn bootstrap_config_revision(_gobby_home: &Path) -> Option<anyhow::Result<i64>> {
    None
}

#[cfg(feature = "postgres")]
fn bootstrap_config_revision(gobby_home: &Path) -> Option<anyhow::Result<i64>> {
    match crate::bootstrap::postgres_database_url_from_bootstrap_file(
        &gobby_home.join("bootstrap.yaml"),
    ) {
        Ok(Some(url)) => Some(
            crate::postgres::connect_readonly(&url)
                .and_then(|mut conn| crate::postgres::read_config_revision(&mut conn)),
        ),
        Ok(None) => None,
        Err(error) => Some(Err(error)),
    }
}

fn cached_revision_matches(gobby_home: &Path, revision: i64) -> bool {
    match bootstrap_config_revision(gobby_home) {
        None => true,
        Some(Ok(current)) => current == revision,
        Some(Err(_)) => false,
    }
}

fn share_lock_error(error: crate::grant::GrantError) -> EffectiveConfigError {
    match error {
        crate::grant::GrantError::Timeout => EffectiveConfigError::Transport {
            kind: EffectiveConfigTransportKind::Timeout,
        },
        _ => EffectiveConfigError::Transport {
            kind: EffectiveConfigTransportKind::Other,
        },
    }
}

fn fetch_config_body(
    base_url: &str,
    path: &str,
    token: Option<&str>,
    timeout: Duration,
) -> Result<(u16, String), EffectiveConfigError> {
    let url = format!("{}{}", base_url.trim_end_matches('/'), path);
    // A client of the daemon follows no redirect: ureq keeps custom headers on one.
    // A 3xx then reaches the HttpStatus error below.
    let agent = ureq::AgentBuilder::new().redirects(0).build();
    let request =
        crate::local_token::apply_bearer_header_with_token(agent.get(&url).timeout(timeout), token);
    let response = match request.call() {
        Ok(response) => response,
        Err(ureq::Error::Status(status, _)) => {
            return Err(EffectiveConfigError::HttpStatus { status });
        }
        Err(ureq::Error::Transport(transport)) => {
            return Err(EffectiveConfigError::Transport {
                kind: classify_transport_error(&transport),
            });
        }
    };
    let status = response.status();
    if !(200..300).contains(&status) {
        return Err(EffectiveConfigError::HttpStatus { status });
    }
    let body = response
        .into_string()
        .map_err(|error| EffectiveConfigError::Transport {
            kind: classify_response_body_error(&error),
        })?;
    Ok((status, body))
}

fn classify_response_body_error(error: &io::Error) -> EffectiveConfigTransportKind {
    match error.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
            EffectiveConfigTransportKind::Timeout
        }
        io::ErrorKind::ConnectionAborted
        | io::ErrorKind::ConnectionRefused
        | io::ErrorKind::ConnectionReset
        | io::ErrorKind::NotConnected
        | io::ErrorKind::UnexpectedEof => EffectiveConfigTransportKind::Unreachable,
        _ => EffectiveConfigTransportKind::Other,
    }
}

fn classify_transport_error(transport: &ureq::Transport) -> EffectiveConfigTransportKind {
    if transport_error_is_timeout(transport) {
        return EffectiveConfigTransportKind::Timeout;
    }
    match transport.kind() {
        ureq::ErrorKind::Dns
        | ureq::ErrorKind::ConnectionFailed
        | ureq::ErrorKind::Io
        | ureq::ErrorKind::ProxyConnect => EffectiveConfigTransportKind::Unreachable,
        _ => EffectiveConfigTransportKind::Other,
    }
}

fn transport_error_is_timeout(transport: &ureq::Transport) -> bool {
    let mut source = StdError::source(transport);
    while let Some(error) = source {
        if let Some(error) = error.downcast_ref::<std::io::Error>()
            && matches!(
                error.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            )
        {
            return true;
        }
        source = error.source();
    }
    false
}

pub fn daemon_dsn() -> Result<Option<String>, EffectiveConfigError> {
    daemon_dsn_from_state(effective_config_state())
}

pub fn ai_source_from_daemon<P: ConfigSource>() -> anyhow::Result<AiConfigSource<DaemonOrPrimary<P>>>
{
    let daemon = daemon_mode_layers()?;
    Ok(AiConfigSource::with_primary(DaemonOrPrimary::Daemon(
        daemon,
    )))
}

pub fn ai_source_without_primary() -> anyhow::Result<EffectiveLocalAiSource> {
    ai_source_from_daemon()
}

/// Like [`ai_source_from_daemon`], but keeps the primary attached in daemon
/// mode for keys the daemon never serves. Unresolved secret markers fail typed
/// as grant-issuance bugs instead of unwrapping client-side.
pub fn ai_source_with_secret_primary<P: ConfigSource>(
    primary: impl FnOnce() -> anyhow::Result<P>,
) -> anyhow::Result<AiConfigSource<DaemonOrPrimary<P>>> {
    let daemon = daemon_mode_layers()?;
    Ok(AiConfigSource::with_primary(
        DaemonOrPrimary::DaemonWithSecrets(daemon, primary()?),
    ))
}

#[cfg(feature = "postgres")]
fn reject_secret_value(value: &str, _conn: &mut postgres::Client) -> anyhow::Result<String> {
    crate::config::reject_secret_marker(value)?;
    Ok(value.to_string())
}

#[cfg(feature = "postgres")]
pub fn ai_source_for_conn(
    conn: &mut postgres::Client,
) -> anyhow::Result<EffectivePostgresAiSource<'_>> {
    ai_source_with_secret_primary(|| {
        Ok(PostgresAiConfigSource::new(
            conn,
            reject_secret_value as fn(&str, &mut postgres::Client) -> anyhow::Result<String>,
        ))
    })
}

fn effective_config_state() -> &'static EffectiveConfigState {
    EFFECTIVE_CONFIG_STATE.get_or_init(|| {
        let Ok(gobby_home) = crate::gobby_home() else {
            return EffectiveConfigState::Failed(EffectiveConfigError::LocalConfiguration {
                reason: "Gobby home could not be resolved",
            });
        };
        let daemon_url = match crate::daemon_url::daemon_url() {
            Ok(url) => url,
            Err(_) => {
                return EffectiveConfigState::Failed(EffectiveConfigError::LocalConfiguration {
                    reason: "daemon_url must be a string",
                });
            }
        };
        match daemon_mode_layers_at(&daemon_url, &gobby_home) {
            Ok(layers) => EffectiveConfigState::Available(layers),
            Err(error) => EffectiveConfigState::Failed(error),
        }
    })
}

fn layers_from_state(
    state: &EffectiveConfigState,
) -> Result<EffectiveConfigLayers, EffectiveConfigError> {
    match state {
        EffectiveConfigState::Available(layers) => Ok(layers.clone()),
        EffectiveConfigState::Failed(error) => Err(error.clone()),
    }
}

#[cfg(test)]
fn daemon_mode_layers_for(
    daemon_layers: impl FnOnce() -> Result<EffectiveConfigLayers, EffectiveConfigError>,
) -> Result<EffectiveConfigLayers, EffectiveConfigError> {
    daemon_layers()
}

fn daemon_dsn_from_state(
    state: &EffectiveConfigState,
) -> Result<Option<String>, EffectiveConfigError> {
    let mut daemon = layers_from_state(state)?;
    Ok(daemon
        .config_value(POSTGRES_DSN_KEY)
        .map(|dsn| dsn.trim().to_string())
        .filter(|dsn| !dsn.is_empty()))
}

fn validate_served_values(values: &BTreeMap<String, String>) -> Result<(), EffectiveConfigError> {
    for (key, value) in values {
        if contains_secret_marker(value) {
            return Err(EffectiveConfigError::Contract {
                key: key.clone(),
                reason: "value contains an unresolved secret reference",
            });
        }
        if value.contains("${") {
            return Err(EffectiveConfigError::Contract {
                key: key.clone(),
                reason: "value contains an unresolved environment reference",
            });
        }
    }
    Ok(())
}

#[cfg(test)]
fn ai_source_from_daemon_layers<P: ConfigSource>(
    layers: Result<EffectiveConfigLayers, EffectiveConfigError>,
) -> anyhow::Result<AiConfigSource<DaemonOrPrimary<P>>> {
    Ok(AiConfigSource::with_primary(DaemonOrPrimary::Daemon(
        layers?,
    )))
}

#[cfg(test)]
mod tests;
