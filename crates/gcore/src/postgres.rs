//! PostgreSQL foundation adapter boundary and hub connection helpers.
//!
//! This module is available with the `postgres` feature. Gobby-owned schemas are
//! externally managed; adapter code must validate required objects without
//! creating, altering, or dropping them. This module is intentionally
//! schema-agnostic; consumers supply any table or index validation.

use anyhow::Context;
use openssl::ssl::{SslConnector, SslConnectorBuilder, SslMethod, SslVerifyMode};
use postgres::{
    Client, NoTls,
    config::{Host, SslMode},
};
use postgres_openssl::MakeTlsConnector;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc;
use std::time::Duration;

pub use crate::libpq::{InvalidDatabaseUrl, TlsConnectorUnavailable};

mod sslmode;
pub use sslmode::has_unrecognized_ssl_mode;
pub(crate) use sslmode::normalize_sslmode_for_parser;

const GOBBY_APPLICATION_NAME: &str = "gobby-cli";
const MANAGED_APPLICATION_NAME_PREFIX: &str = "gobby-agent-";
/// Bound for one whole connect attempt when the URL sets no `connect_timeout`.
pub(crate) const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Connect to the PostgreSQL hub in read-only mode.
///
/// Sets `default_transaction_read_only = on` to guard against accidental writes.
pub fn connect_readonly(database_url: &str) -> anyhow::Result<Client> {
    let mut client = connect(database_url)?;
    client
        .execute("SET default_transaction_read_only = on", &[])
        .context("failed to set PostgreSQL connection read-only")?;
    Ok(client)
}

/// Connect to the PostgreSQL hub with write access.
pub fn connect_readwrite(database_url: &str) -> anyhow::Result<Client> {
    connect(database_url)
}

/// [`connect_readwrite`] with the URL's own credentials only: a refused password is returned
/// as it is, with no grant rehandshake against a running daemon.
pub fn connect_readwrite_without_grant(database_url: &str) -> anyhow::Result<Client> {
    connect_once(database_url)
}

/// Check the exact columns used by the lookup, including column-only grants.
/// A missing table resolves to NULL without issuing a failing read.
pub(crate) fn can_read_config_value(conn: &mut Client) -> anyhow::Result<bool> {
    let row = conn.query_one(
        "SELECT has_column_privilege(store, 'key', 'SELECT')
             AND has_column_privilege(store, 'value', 'SELECT')
         FROM (SELECT to_regclass('config_store') AS store) AS resolved",
        &[],
    )?;
    Ok(row.try_get::<_, Option<bool>>(0)?.unwrap_or(false))
}

/// Read a raw config value from the Gobby `config_store` table.
///
/// Returns the raw stored value (which may be JSON-encoded). Callers should
/// decode JSON string encoding and resolve `unresolved secret marker` or `${VAR}` values
/// in their own config layer.
///
/// Returns `None` for missing keys. Does not write.
pub fn read_config_value(conn: &mut Client, key: &str) -> anyhow::Result<Option<String>> {
    let row = conn
        .query_opt("SELECT value FROM config_store WHERE key = $1", &[&key])
        .with_context(|| format!("failed to read config_store key {key:?}"))?;
    row.map(|r| {
        r.try_get("value")
            .with_context(|| format!("config_store key {key:?} value was not text"))
    })
    .transpose()
}

/// Read the committed global runtime configuration revision.
pub fn read_config_revision(conn: &mut Client) -> anyhow::Result<i64> {
    conn.query_one("SELECT revision FROM config_state WHERE id = true", &[])
        .context("failed to read runtime configuration revision")?
        .try_get("revision")
        .context("runtime configuration revision was not an integer")
}

/// Result of a single schema object check (table, index, column, etc.).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaCheck {
    /// Object name (for example, `symbols` or `bm25_symbols_idx`).
    pub object_name: String,
    /// What was checked (for example, `table exists` or `column type`).
    pub check_kind: String,
    /// Whether the check passed.
    pub passed: bool,
    /// Detail on failure.
    pub detail: Option<String>,
}

/// Run a consumer-supplied schema validator for attached-mode checks.
///
/// The callback receives a mutable connection because `postgres::Client`
/// query methods require `&mut self`. `gobby-core` does not know which tables
/// to check and never runs migrations. Validators have the signature
/// `FnOnce(&mut Client) -> Vec<SchemaCheck>`.
pub fn validate_schema(
    conn: &mut Client,
    validator: impl FnOnce(&mut Client) -> Vec<SchemaCheck>,
) -> Vec<SchemaCheck> {
    run_schema_validator(conn, validator)
}

/// Return whether a DSN names a daemon-issued, project-scoped agent principal.
///
/// Both the login role and application name encode the same managed execution
/// UUID. Requiring both prevents an operator DSN with a caller-selected
/// application name from being mistaken for an RLS-scoped connection.
pub fn is_managed_agent_connection(database_url: &str) -> bool {
    let Ok(config) = connection_config(database_url) else {
        return false;
    };
    let Some(execution_id) = config
        .get_application_name()
        .and_then(|name| name.strip_prefix(MANAGED_APPLICATION_NAME_PREFIX))
        .and_then(|value| uuid::Uuid::parse_str(value).ok())
    else {
        return false;
    };
    let Some(role_suffix) = config
        .get_user()
        .and_then(|name| name.strip_prefix("gobby_agent_"))
    else {
        return false;
    };
    let Some((compact_id, generation)) = role_suffix.rsplit_once('_') else {
        return false;
    };
    generation.parse::<u32>().is_ok_and(|value| value > 0)
        && compact_id == execution_id.simple().to_string()
}

fn connection_config(database_url: &str) -> anyhow::Result<postgres::Config> {
    let normalized_url = normalize_sslmode_for_parser(database_url);
    let mut config = normalized_url
        .parse::<postgres::Config>()
        .context(InvalidDatabaseUrl)?;
    let managed_name = config
        .get_application_name()
        .and_then(|name| name.strip_prefix(MANAGED_APPLICATION_NAME_PREFIX))
        .is_some_and(|execution_id| uuid::Uuid::parse_str(execution_id).is_ok());
    if !managed_name {
        config.application_name(GOBBY_APPLICATION_NAME);
    }
    if config.get_connect_timeout().is_none() {
        config.connect_timeout(DEFAULT_CONNECT_TIMEOUT);
    }
    crate::loopback::dial_postgres_localhost_as_loopback(&mut config);
    Ok(config)
}

/// A driver error's printable class, with no server message or connection details.
pub fn driver_error_class(driver: &postgres::Error) -> String {
    let code = driver
        .code()
        .map(postgres::error::SqlState::code)
        .filter(|code| {
            code.len() == 5
                && code
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
        });
    if let Some(code) = code {
        return format!("SQLSTATE {code}");
    }
    let io = std::error::Error::source(driver)
        .and_then(|source| source.downcast_ref::<std::io::Error>());
    let kind = if driver.is_closed() {
        "closed connection"
    } else {
        match io.map(std::io::Error::kind) {
            Some(std::io::ErrorKind::TimedOut) => "timeout",
            Some(_) => "I/O error",
            None => "other driver error",
        }
    };
    kind.to_owned()
}

/// Classify a failure crossing a PostgreSQL boundary without formatting its sources.
pub fn error_class(error: &(dyn std::error::Error + 'static)) -> String {
    let mut cause = Some(error);
    while let Some(error) = cause {
        if let Some(driver) = error.downcast_ref::<postgres::Error>() {
            return driver_error_class(driver);
        }
        if let Some(io) = error.downcast_ref::<std::io::Error>() {
            return format!("I/O {:?}", io.kind());
        }
        cause = error.source();
    }
    "internal error".to_owned()
}

fn is_password_authentication_failure(error: &anyhow::Error) -> bool {
    error.chain().any(|source| {
        source
            .downcast_ref::<postgres::Error>()
            .and_then(postgres::Error::as_db_error)
            .is_some_and(|db_error| db_error.code() == &postgres::error::SqlState::INVALID_PASSWORD)
    })
}

fn indexed_path_lost_after_rehandshake(error: anyhow::Error) -> anyhow::Error {
    error.context("indexed path lost after grant rehandshake")
}

fn connect_after_grant_rehandshake(original: anyhow::Error) -> anyhow::Result<Client> {
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => {
            return Err(indexed_path_lost_after_rehandshake(original.context(
                format!("grant rehandshake skipped: cannot resolve working directory: {error}"),
            )));
        }
    };
    let Some(root) = crate::project::find_project_root(&cwd) else {
        return Err(indexed_path_lost_after_rehandshake(original.context(
            format!(
                "grant rehandshake skipped: no project root above {}",
                cwd.display()
            ),
        )));
    };
    let acquired = match crate::grant::AcquireRequest::from_process(&root)
        .and_then(|request| crate::grant::rehandshake(&request))
    {
        Ok(acquired) => acquired,
        Err(error) => {
            return Err(indexed_path_lost_after_rehandshake(
                original.context(format!("grant rehandshake failed: {error}")),
            ));
        }
    };
    let crate::grant::PostgresCapability::Direct { dsn, .. } =
        &acquired.bundle.capabilities.postgres
    else {
        return Err(indexed_path_lost_after_rehandshake(original.context(
            "grant rehandshake succeeded but the refreshed grant has no direct postgres capability",
        )));
    };
    connect_once(dsn).map_err(indexed_path_lost_after_rehandshake)
}

fn connect(database_url: &str) -> anyhow::Result<Client> {
    match connect_once(database_url) {
        Ok(client) => Ok(client),
        Err(error) if is_password_authentication_failure(&error) => {
            connect_after_grant_rehandshake(error)
        }
        Err(error) => Err(error),
    }
}

fn connect_once(database_url: &str) -> anyhow::Result<Client> {
    connect_readwrite_without_grant_reporting_tls_fallback(database_url, |_| {})
}

/// Connect without grant recovery and report any TLS fallback from the bounded connect thread.
pub fn connect_readwrite_without_grant_reporting_tls_fallback(
    database_url: &str,
    on_tls_fallback: impl FnOnce(TlsFallback) + Send + 'static,
) -> anyhow::Result<Client> {
    connect_with_name(database_url, None, on_tls_fallback)
}

/// Open a dedicated connection under the admitted hub deployment's application name.
/// The startup gate recognizes this name from the beginning of the connection.
pub fn connect_readwrite_for_hub(
    database_url: &str,
    fence: &crate::write_fence::WriteFence,
    purpose: &str,
) -> anyhow::Result<Client> {
    let application = format!(
        "{}{purpose}",
        crate::deployment::hub_application_prefix(fence.token())
    );
    connect_with_name(database_url, Some(&application), |_| {})
}

fn connect_with_name(
    database_url: &str,
    application: Option<&str>,
    on_tls_fallback: impl FnOnce(TlsFallback) + Send + 'static,
) -> anyhow::Result<Client> {
    let requested_ssl_mode = requested_ssl_mode(database_url);
    let mut config = connection_config(database_url)?;
    if let Some(application) = application {
        config.application_name(application);
    }
    let mode = requested_ssl_mode.unwrap_or_else(|| requested_ssl_mode_from_config(&config));
    connect_bounded(config, mode, on_tls_fallback)
}

/// Run one connect attempt under a bound that covers the whole handshake.
///
/// `postgres::Config::connect_timeout` is handed to `connect_socket` alone in
/// the pinned tokio-postgres 0.7.17: TLS negotiation and the startup and
/// authentication exchange in `connect_raw` are unbounded. A server that
/// accepts the TCP connection and then never answers therefore parks the
/// caller forever. In #22412 a `gcode` refresh resolved `localhost` to `::1`,
/// the kernel handed the socket ephemeral source port 60891 — the hub's own
/// port — and the SYN found itself: a TCP self-connection that is ESTABLISHED
/// at once and answers nothing. That connect sat for five hours while the
/// refresh's first connection kept the project index advisory lock, so every
/// `gcode` run on the machine read a stale index until the process was killed.
///
/// The attempt runs on its own thread and the caller waits `connect_timeout`
/// (5 s by default) for its result, so the bound covers DNS, TCP, TLS and the
/// startup handshake for every `sslmode`. Successful connects are unchanged:
/// `postgres::Config::connect` builds the client and its runtime exactly as
/// before, and both move back here intact. A hub that legitimately needs more
/// room raises `connect_timeout` in its URL, which now buys the whole attempt
/// rather than the TCP phase alone.
///
/// The sync `postgres::Client` owns the runtime it was built on and cannot be
/// assembled from the async parts (`postgres::Client::new` is crate-private),
/// so a connect that outlives the bound cannot be cancelled: its thread stays
/// parked on one socket for the life of the process. Every caller of this
/// module is a short-lived CLI process, so the parked thread dies with the
/// process instead of accumulating; long-running services use the async pool.
fn connect_bounded(
    config: postgres::Config,
    mode: RequestedSslMode,
    on_tls_fallback: impl FnOnce(TlsFallback) + Send + 'static,
) -> anyhow::Result<Client> {
    let bound = config
        .get_connect_timeout()
        .copied()
        .unwrap_or(DEFAULT_CONNECT_TIMEOUT);
    let endpoint = endpoint_label(&config);
    let probe_config = config.clone();
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("gobby-postgres-connect".to_string())
        .spawn(move || {
            let _ = sender.send(connect_for_mode(&config, mode, on_tls_fallback));
        })
        .context("failed to start the bounded PostgreSQL hub connect")?;

    match receiver.recv_timeout(bound) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => Err(anyhow::anyhow!(handshake_timeout_message(
            &endpoint,
            bound,
            mode,
            &probe_tcp_after_timeout(probe_config),
        ))),
        Err(mpsc::RecvTimeoutError::Disconnected) => Err(anyhow::anyhow!(
            "the connect to the Gobby PostgreSQL hub at {endpoint} ended without a result"
        )),
    }
}

/// Current TCP reachability of the hub, probed once after a handshake timeout.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TcpProbe {
    Reachable,
    Unreachable(String),
    #[cfg(any(unix, test))]
    NotApplicable,
    Unknown(String),
}

/// Bound for the whole diagnostic probe, name resolution included. The probe runs
/// only on the already-failed path.
const TCP_PROBE_TIMEOUT: Duration = Duration::from_secs(1);

/// The sync client exposes no connect phases, so a timed-out connect is followed by
/// one bare TCP connect to the same endpoint. It reports reachability now, not the
/// phase the original attempt stalled in.
fn probe_tcp_after_timeout(config: postgres::Config) -> TcpProbe {
    probe_within(TCP_PROBE_TIMEOUT, move || probe_tcp(&config))
}

/// Name resolution has no deadline of its own, so the probe runs on a thread and
/// the caller waits at most `budget`. A probe still running then is abandoned and
/// ends with the process, as in `connect_bounded`.
fn probe_within(budget: Duration, probe: impl FnOnce() -> TcpProbe + Send + 'static) -> TcpProbe {
    let (sender, receiver) = mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("gobby-postgres-probe".to_string())
        .spawn(move || {
            // The receiver is gone once the budget has passed; nothing is left to tell.
            let _ = sender.send(probe());
        });
    if let Err(error) = spawned {
        return TcpProbe::Unknown(format!("probe thread failed to start: {error}"));
    }
    match receiver.recv_timeout(budget) {
        Ok(probe) => probe,
        Err(mpsc::RecvTimeoutError::Timeout) => TcpProbe::Unknown(format!(
            "probe did not finish within {:.1}s",
            budget.as_secs_f64()
        )),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            TcpProbe::Unknown("probe ended without a result".to_string())
        }
    }
}

fn probe_tcp(config: &postgres::Config) -> TcpProbe {
    let port = config.get_ports().first().copied().unwrap_or(5432);
    let address = if let Some(hostaddr) = config.get_hostaddrs().first() {
        Some(SocketAddr::new(*hostaddr, port))
    } else {
        match config.get_hosts().first() {
            Some(Host::Tcp(host)) => match (host.as_str(), port).to_socket_addrs() {
                Ok(mut addresses) => addresses.next(),
                Err(error) => {
                    return TcpProbe::Unreachable(format!("address resolution failed: {error}"));
                }
            },
            #[cfg(unix)]
            Some(Host::Unix(_)) => return TcpProbe::NotApplicable,
            None => None,
        }
    };
    let Some(address) = address else {
        return TcpProbe::Unreachable("no TCP address to probe".to_string());
    };
    match TcpStream::connect_timeout(&address, TCP_PROBE_TIMEOUT) {
        Ok(_) => TcpProbe::Reachable,
        Err(error) => TcpProbe::Unreachable(error.to_string()),
    }
}

fn handshake_timeout_message(
    endpoint: &str,
    bound: Duration,
    mode: RequestedSslMode,
    probe: &TcpProbe,
) -> String {
    let probe = match probe {
        TcpProbe::Reachable if mode == RequestedSslMode::Disable => {
            "reachable, stalled after TCP (startup or authentication)".to_string()
        }
        TcpProbe::Reachable => {
            "reachable, stalled after TCP (TLS negotiation, startup or authentication)".to_string()
        }
        TcpProbe::Unreachable(error) => format!("unreachable ({error})"),
        #[cfg(any(unix, test))]
        TcpProbe::NotApplicable => "not_applicable (unix socket)".to_string(),
        TcpProbe::Unknown(reason) => format!("unknown ({reason})"),
    };
    format!(
        "the Gobby PostgreSQL hub at {endpoint} did not answer the startup handshake \
         within {:.1}s; tcp_probe_after_timeout={probe}",
        bound.as_secs_f64(),
    )
}

/// Host and port of the configured hub, with no user, password or database.
pub(crate) fn endpoint_label(config: &postgres::Config) -> String {
    let host = config
        .get_hosts()
        .first()
        .map(|host| match host {
            Host::Tcp(host) => host.clone(),
            #[cfg(unix)]
            Host::Unix(path) => path.display().to_string(),
        })
        .or_else(|| {
            config
                .get_hostaddrs()
                .first()
                .map(|hostaddr| hostaddr.to_string())
        })
        .unwrap_or_else(|| "unknown host".to_string());
    let port = config.get_ports().first().copied().unwrap_or(5432);
    format!("{host}:{port}")
}

/// Credential-free reason a synchronous connection is retrying without TLS.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TlsFallback {
    ConnectorUnavailable,
    ConnectionFailed,
}

impl std::fmt::Display for TlsFallback {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ConnectorUnavailable => {
                std::fmt::Display::fmt(&TlsConnectorUnavailable, formatter)
            }
            Self::ConnectionFailed => {
                formatter.write_str("failed to connect to the Gobby PostgreSQL hub")
            }
        }
    }
}

fn connect_for_mode(
    config: &postgres::Config,
    mode: RequestedSslMode,
    on_tls_fallback: impl FnOnce(TlsFallback),
) -> anyhow::Result<Client> {
    match mode {
        RequestedSslMode::Disable => config
            .connect(NoTls)
            .context("failed to connect to the Gobby PostgreSQL hub"),
        RequestedSslMode::Prefer => match connect_with_tls_unverified(config) {
            Ok(client) => Ok(client),
            Err(error) => {
                log::debug!(
                    "PostgreSQL sslmode=prefer TLS attempt failed; retrying without TLS: {error}"
                );
                on_tls_fallback(if error.is::<TlsConnectorUnavailable>() {
                    TlsFallback::ConnectorUnavailable
                } else {
                    TlsFallback::ConnectionFailed
                });
                config
                    .connect(NoTls)
                    .context("failed to connect to the Gobby PostgreSQL hub")
            }
        },
        // libpq `sslmode=require` requires encryption without CA or hostname
        // verification. `verify-ca` keeps CA verification while allowing
        // hostname mismatch; `verify-full` keeps both checks strict.
        RequestedSslMode::Require => connect_with_tls_unverified(config),
        RequestedSslMode::VerifyCa => connect_with_tls_verify_ca(config),
        RequestedSslMode::VerifyFull => connect_with_tls_verification(config, true),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestedSslMode {
    Disable,
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

pub(crate) fn requested_ssl_mode_from_config(config: &postgres::Config) -> RequestedSslMode {
    match config.get_ssl_mode() {
        SslMode::Disable => RequestedSslMode::Disable,
        SslMode::Prefer => RequestedSslMode::Prefer,
        SslMode::Require => RequestedSslMode::Require,
        _ => RequestedSslMode::Prefer,
    }
}

pub(crate) fn requested_ssl_mode(database_url: &str) -> Option<RequestedSslMode> {
    let (_, mode) = sslmode::explicit_ssl_mode(database_url)?;
    if mode.is_none() {
        log::debug!("unrecognized PostgreSQL sslmode value `<redacted>`; using parser default");
    }
    mode
}

fn connect_with_tls_unverified(config: &postgres::Config) -> anyhow::Result<Client> {
    connect_with_tls(config, TlsConnectorMode::Unverified)
}

fn connect_with_tls_verify_ca(config: &postgres::Config) -> anyhow::Result<Client> {
    connect_with_tls(config, TlsConnectorMode::VerifyCa)
}

fn connect_with_tls_verification(
    config: &postgres::Config,
    verify: bool,
) -> anyhow::Result<Client> {
    let mode = if verify {
        TlsConnectorMode::VerifyFull
    } else {
        TlsConnectorMode::Unverified
    };
    connect_with_tls(config, mode)
}

fn connect_with_tls(config: &postgres::Config, mode: TlsConnectorMode) -> anyhow::Result<Client> {
    let connector = tls_connector(mode)?;
    config
        .connect(connector)
        .context("failed to connect to the Gobby PostgreSQL hub")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TlsConnectorMode {
    Unverified,
    VerifyCa,
    VerifyFull,
}

impl TlsConnectorMode {
    fn verify_mode(self) -> SslVerifyMode {
        match self {
            Self::Unverified => SslVerifyMode::NONE,
            Self::VerifyCa | Self::VerifyFull => SslVerifyMode::PEER,
        }
    }

    fn uses_default_verify_paths(self) -> bool {
        matches!(self, Self::VerifyCa | Self::VerifyFull)
    }

    fn disables_hostname_verification(self) -> bool {
        matches!(self, Self::VerifyCa)
    }
}

struct TlsConnectorBuilder {
    builder: SslConnectorBuilder,
    #[cfg(test)]
    verify_mode: SslVerifyMode,
    disables_hostname_verification: bool,
}

pub(crate) fn tls_connector(mode: TlsConnectorMode) -> anyhow::Result<MakeTlsConnector> {
    let builder = tls_connector_builder(mode).context(TlsConnectorUnavailable)?;
    let disables_hostname_verification = builder.disables_hostname_verification;
    let mut connector = MakeTlsConnector::new(builder.builder.build());
    if disables_hostname_verification {
        connector.set_callback(|config, _domain| {
            config.set_verify_hostname(false);
            Ok(())
        });
    }
    Ok(connector)
}

fn tls_connector_builder(mode: TlsConnectorMode) -> anyhow::Result<TlsConnectorBuilder> {
    let mut builder = SslConnector::builder(SslMethod::tls())?;
    if mode.uses_default_verify_paths() {
        builder
            .set_default_verify_paths()
            .context("failed to load PostgreSQL TLS default verify paths")?;
    }
    let verify_mode = mode.verify_mode();
    builder.set_verify(verify_mode);
    Ok(TlsConnectorBuilder {
        builder,
        #[cfg(test)]
        verify_mode,
        disables_hostname_verification: mode.disables_hostname_verification(),
    })
}

fn run_schema_validator<C>(
    conn: &mut C,
    validator: impl FnOnce(&mut C) -> Vec<SchemaCheck>,
) -> Vec<SchemaCheck> {
    validator(conn)
}

#[cfg(test)]
mod tests;
