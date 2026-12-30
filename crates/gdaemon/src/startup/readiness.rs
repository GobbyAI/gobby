//! Native datastore readiness: PostgreSQL, Qdrant and FalkorDB answer before the daemon admits,
//! retried until [`DEADLINE`]; every failure is sanitized text with no credential or URL secret.

use std::{collections::BTreeMap, fmt, future::Future, net::IpAddr, sync::Arc, time::Duration};

use anyhow::{anyhow, ensure};
use deadpool_postgres::tokio_postgres::IsolationLevel;
use gobby_core::config::{
    DaemonServedConfig, FalkorConfig, contains_secret_marker, decode_config_value,
    resolve_falkordb_config, resolve_qdrant_config,
};
use gobby_core::falkor::GraphClient;
use gobby_core::postgres_pool::{Pool, PoolError};
use gobby_core::qdrant::{StatusCode, display_url, healthz};
use gobby_runtime::secrets::SecretStore;
use tokio::time::Instant;

use crate::lifecycle::worker_queue::{CAPACITY_KEY, QueueCapacity};

/// The daemon's log target: the start's stderr prints no record outside the `gobby` namespace.
const TARGET: &str = "gobby.daemon";
/// How long readiness keeps retrying before the last attempt's error ends the start.
pub const DEADLINE: Duration = Duration::from_secs(30);
/// The pause between two attempts.
pub const RETRY: Duration = Duration::from_secs(1);
/// The largest configuration revision Python accepts, `2^53 - 1`.
const MAX_CONFIG_REVISION: i64 = (1 << 53) - 1;
/// The Qdrant and FalkorDB probes' connect and I/O bound.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

const TEST_MODE_KEY: &str = "test_mode";
const QDRANT_URL_KEY: &str = "databases.qdrant.url";
const FALKOR_HOST_KEY: &str = "databases.falkordb.host";
const FALKOR_PORT_KEY: &str = "databases.falkordb.port";
const FALKOR_PASSWORD_KEY: &str = "databases.falkordb.password";
const FALKOR_GRAPH_KEY: &str = "databases.falkordb.graph_name";
/// The keys readiness reads; no other key of `config_store` is fetched.
const KEYS: [&str; 6] = [
    TEST_MODE_KEY,
    QDRANT_URL_KEY,
    FALKOR_HOST_KEY,
    FALKOR_PORT_KEY,
    FALKOR_PASSWORD_KEY,
    FALKOR_GRAPH_KEY,
];
const NATIVE_FAILURE_KEYS: [&str; 3] = {
    use crate::front_door::hook_runtime::pre_dispatch_failure::{
        DEADLINE_KEY, QUEUE_CAPACITY_KEY, WRITERS_KEY,
    };
    [WRITERS_KEY, QUEUE_CAPACITY_KEY, DEADLINE_KEY]
};
const DEFAULT_FALKOR_HOST: &str = "127.0.0.1";
const DEFAULT_GRAPH: &str = "gobby_kg";
const SECRET_REFERENCE_PREFIX: &str = "$secret:";
const FALKOR_INVALID: &str = "FalkorDB configuration is invalid";
/// What `Debug` prints in place of a FalkorDB host that is not an IP address or host name.
const INVALID_HOST_SHOWN: &str = "<invalid FalkorDB host>";
const SCHEMA_MISSING: &str = "hub schema is missing or unreadable; run gobby start";
const READ_FAILED: &str = "configuration read failed; see the daemon log";
const PG_FAILED: &str = "Managed PostgreSQL readiness check failed: ";

/// A plaintext secret whose `Debug` prints `<redacted>`; it has no `Display`.
pub struct RedactedSecret(String);

impl RedactedSecret {
    pub fn new(plaintext: String) -> Self {
        Self(plaintext)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The plaintext, for the one connection that needs it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RedactedSecret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted>")
    }
}

/// A configuration read or readiness check that ended the start. Its `Display` is sanitized
/// text: no secret and no raw configured value, though some messages carry a revision, a
/// display URL or a validated host. `gdaemon serve` prints it after `Fatal error: ` and exits 1,
/// as Python's runner does (runner_lifecycle.py:342-348).
#[derive(Debug)]
pub struct ReadinessFailure(pub String);

impl fmt::Display for ReadinessFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ReadinessFailure {}

/// The resolved configuration readiness checks.
pub struct ReadinessConfig {
    /// True only when the stored `test_mode` is the JSON boolean `true`; the check is then skipped.
    pub test_mode: bool,
    /// The configured Qdrant URL, unchanged.
    pub qdrant_url: Option<String>,
    pub falkor_host: String,
    pub falkor_port: u16,
    pub falkor_password: Option<RedactedSecret>,
    pub graph: String,
}

impl ReadinessConfig {
    /// Applies Python's defaults to absent keys and runs gcore's FalkorDB and Qdrant resolvers.
    pub fn from_values(
        revision: i64,
        test_mode: bool,
        values: BTreeMap<String, String>,
        falkor_password: Option<RedactedSecret>,
    ) -> Self {
        Self::from_values_with_source(
            revision,
            test_mode,
            values,
            falkor_password,
            DaemonServedConfig::new,
        )
    }

    pub(super) fn from_values_with_source<S: gobby_core::config::ConfigSource>(
        revision: i64,
        test_mode: bool,
        mut values: BTreeMap<String, String>,
        falkor_password: Option<RedactedSecret>,
        source: impl FnOnce(i64, BTreeMap<String, String>) -> S,
    ) -> Self {
        values.remove(FALKOR_PASSWORD_KEY);
        values.remove(TEST_MODE_KEY);
        // The resolver gives no FalkorDB config without a usable host, so an absent host takes the
        // default. So does an unusable one, which only reaches here when test_mode skips the check.
        let host = values.get(FALKOR_HOST_KEY).map(String::as_str);
        if !usable(FALKOR_HOST_KEY, host) {
            values.insert(FALKOR_HOST_KEY.to_owned(), DEFAULT_FALKOR_HOST.to_owned());
        }
        let graph = values.get(FALKOR_GRAPH_KEY).cloned();
        let mut source = source(revision, values);
        let qdrant_url = resolve_qdrant_config(&mut source).and_then(|qdrant| qdrant.url);
        // With a usable host the resolver always answers; port 0 would only fail the probe.
        let (falkor_host, falkor_port) = resolve_falkordb_config(&mut source).map_or_else(
            || (DEFAULT_FALKOR_HOST.to_owned(), 0),
            |falkor| (falkor.host, falkor.port),
        );
        Self {
            test_mode,
            qdrant_url,
            falkor_host,
            falkor_port,
            falkor_password,
            graph: graph.unwrap_or_else(|| DEFAULT_GRAPH.to_owned()),
        }
    }
}

impl fmt::Debug for ReadinessConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // An invalid host may carry a credential or other secret, so only a bare host is shown.
        let host = if bare_host(&self.falkor_host) {
            self.falkor_host.as_str()
        } else {
            INVALID_HOST_SHOWN
        };
        formatter
            .debug_struct("ReadinessConfig")
            .field("test_mode", &self.test_mode)
            .field("qdrant_url", &self.qdrant_url.as_deref().map(display_url))
            .field("falkor_host", &host)
            .field("falkor_port", &self.falkor_port)
            .field("falkor_password", &self.falkor_password)
            .field("graph", &self.graph)
            .finish()
    }
}

/// Reads `test_mode` from its raw stored text: true only for the JSON boolean `true`.
pub fn stored_test_mode(raw: Option<&str>) -> bool {
    raw.and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
        == Some(serde_json::Value::Bool(true))
}

/// Refuses an unusable FalkorDB host, port or graph name, or Qdrant URL; a stored null is present.
pub fn check_present_values(values: &BTreeMap<String, Option<String>>) -> Result<(), &'static str> {
    for (key, value) in values {
        let refusal = match key.as_str() {
            FALKOR_HOST_KEY | FALKOR_PORT_KEY | FALKOR_GRAPH_KEY => FALKOR_INVALID,
            QDRANT_URL_KEY => "Qdrant configuration is invalid",
            _ => continue,
        };
        if !usable(key, value.as_deref()) {
            tracing::error!(
                target: TARGET,
                "readiness: the configured value of {key} cannot be used"
            );
            return Err(refusal);
        }
    }
    Ok(())
}

/// A present value the resolvers use as given: not blank, no secret marker, a port that is a `u16`
/// and a host that is a bare host.
fn usable(key: &str, value: Option<&str>) -> bool {
    value.is_some_and(|text| {
        !text.trim().is_empty()
            && !contains_secret_marker(text)
            && (key != FALKOR_PORT_KEY || text.parse::<u16>().is_ok())
            && (key != FALKOR_HOST_KEY || bare_host(text))
    })
}

/// An IP address `IpAddr` parses, or a host name: 1 to 253 characters before one optional
/// trailing dot, in dot-separated labels of 1 to 63 ASCII letters, digits, '-' or '_', none
/// starting or ending with '-'. A port, a scheme or brackets make the value neither. An IPv6
/// address is taken bare, because the FalkorDB client resolves the (host, port) pair, where a
/// bracketed host does not parse.
fn bare_host(host: &str) -> bool {
    host.parse::<IpAddr>().is_ok() || host_name(host)
}

fn host_name(host: &str) -> bool {
    let name = host.strip_suffix('.').unwrap_or(host);
    (1..=253).contains(&name.len()) && name.split('.').all(host_label)
}

fn host_label(label: &str) -> bool {
    (1..=63).contains(&label.len())
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// The probed address as text, an IPv6 host in brackets so its port is unambiguous.
fn falkor_address(host: &str, port: u16) -> String {
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V6(address)) => format!("[{address}]:{port}"),
        _ => format!("{host}:{port}"),
    }
}

/// Reads the configuration readiness checks.
pub trait ReadinessConfigReader {
    fn read(&self) -> impl Future<Output = anyhow::Result<ReadinessConfig>> + Send;
}

/// Reads `config_store` on the serve pool and opens the FalkorDB password reference.
pub struct StoredConfigReader {
    pool: Arc<Pool>,
    secrets: SecretStore,
    diagnostics: Option<super::diagnostics::StartupDiagnostics>,
    native_gateway: Option<Arc<crate::front_door::hook_runtime::gateway_slot::GatewaySlot>>,
    queue_capacity: Option<QueueCapacity>,
}

impl StoredConfigReader {
    pub fn new(pool: Arc<Pool>, secrets: SecretStore) -> Self {
        Self {
            pool,
            secrets,
            diagnostics: None,
            native_gateway: None,
            queue_capacity: None,
        }
    }

    /// Stores the worker's queue size of this start in `capacity`.
    pub fn with_queue_capacity(mut self, capacity: QueueCapacity) -> Self {
        self.queue_capacity = Some(capacity);
        self
    }

    pub(crate) fn with_native_gateway(
        mut self,
        gateway: Option<Arc<crate::front_door::hook_runtime::gateway_slot::GatewaySlot>>,
    ) -> Self {
        self.native_gateway = gateway;
        self
    }

    #[cfg(any(unix, windows))]
    pub(crate) fn with_startup_diagnostics(
        mut self,
        diagnostics: super::diagnostics::StartupDiagnostics,
    ) -> Self {
        self.diagnostics = Some(diagnostics);
        self
    }

    /// The revision and the [`KEYS`] rows in one read-only snapshot, released before it returns.
    async fn stored_rows(&self) -> Result<(Option<i64>, BTreeMap<String, String>), ProbeError> {
        let mut client = self.pool.get().await.map_err(ProbeError::Pool)?;
        let transaction = client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await?;
        let revision = transaction
            .query_opt("SELECT revision FROM config_state WHERE id = true", &[])
            .await?
            .map(|row| row.try_get::<_, i64>("revision"))
            .transpose()?;
        let query = "SELECT key, value FROM config_store WHERE key = ANY($1)";
        let mut rows = BTreeMap::new();
        let mut keys = KEYS.to_vec();
        if self.native_gateway.is_some() {
            keys.extend(NATIVE_FAILURE_KEYS);
        }
        if self.queue_capacity.is_some() {
            keys.push(CAPACITY_KEY);
        }
        for row in transaction.query(query, &[&keys]).await? {
            rows.insert(row.try_get("key")?, row.try_get("value")?);
        }
        transaction.commit().await?;
        Ok((revision, rows))
    }

    /// Opens the password reference with Python's refusals; `None` when no secret row holds it.
    async fn password(
        &self,
        stored: Option<Option<String>>,
    ) -> anyhow::Result<Option<RedactedSecret>> {
        let Some(value) = stored else { return Ok(None) };
        let name = value
            .as_deref()
            .and_then(|value| value.strip_prefix(SECRET_REFERENCE_PREFIX))
            .ok_or_else(|| {
                anyhow!("Secret configuration key '{FALKOR_PASSWORD_KEY}' has no reference")
            })?;
        ensure!(
            !name.is_empty(),
            "Secret configuration key '{FALKOR_PASSWORD_KEY}' has an empty reference"
        );
        self.secrets
            .secret(name)
            .await
            .map(|plaintext| plaintext.map(RedactedSecret::new))
            .map_err(|error| {
                tracing::error!(
                    target: TARGET,
                    "readiness: FalkorDB password reference could not be opened ({error})"
                );
                anyhow!("FalkorDB credentials could not be opened; run `gobby install`")
            })
    }
}

impl ReadinessConfigReader for StoredConfigReader {
    async fn read(&self) -> anyhow::Result<ReadinessConfig> {
        let (revision, mut rows) = self.stored_rows().await.map_err(|error| {
            let class = postgres_error_class(&error);
            tracing::error!(target: TARGET, "readiness: configuration read failed ({class})");
            let schema = class.starts_with("SQLSTATE 42");
            anyhow!(if schema { SCHEMA_MISSING } else { READ_FAILED })
        })?;
        let revision =
            revision.ok_or_else(|| anyhow!("Configuration revision state is missing"))?;
        ensure!(
            (0..=MAX_CONFIG_REVISION).contains(&revision),
            "Configuration revision is outside the safe domain: {revision}"
        );
        let test_mode = stored_test_mode(rows.remove(TEST_MODE_KEY).as_deref());
        let writer_settings = if self.native_gateway.is_some() {
            use crate::front_door::hook_runtime::pre_dispatch_failure::FailureWriterSettings;

            let invalid = |key| anyhow!("Invalid Native pre-dispatch writer setting {key}");
            let mut settings = serde_json::Map::new();
            for key in NATIVE_FAILURE_KEYS {
                if let Some(raw) = rows.remove(key) {
                    let value = serde_json::from_str(&raw).map_err(|_| invalid(key))?;
                    settings.insert(key.to_owned(), value);
                }
            }
            Some(FailureWriterSettings::from_values(&settings).map_err(invalid)?)
        } else {
            None
        };
        if let Some(capacity) = &self.queue_capacity {
            capacity
                .store(rows.remove(CAPACITY_KEY).as_deref())
                .map_err(|text| anyhow!(text))?;
        }
        let mut decoded: BTreeMap<String, Option<String>> = rows
            .iter()
            .map(|(key, raw)| (key.clone(), decode_config_value(raw)))
            .collect();
        let password = if test_mode {
            decoded.remove(FALKOR_PASSWORD_KEY);
            None
        } else {
            check_present_values(&decoded).map_err(|text| anyhow!(text))?;
            self.password(decoded.remove(FALKOR_PASSWORD_KEY)).await?
        };
        if let Some(gateway) = &self.native_gateway
            && let Some(settings) = writer_settings
            && gateway.failure_writer.get().is_none()
        {
            use crate::front_door::hook_runtime::pre_dispatch_failure::FailureWriter;

            let writer = FailureWriter::new(Arc::clone(&self.pool), settings)?;
            let _ = gateway.failure_writer.set(Arc::new(writer));
        }
        let values = decoded
            .into_iter()
            .filter_map(|(key, value)| value.map(|value| (key, value)))
            .collect();
        Ok(match &self.diagnostics {
            Some(diagnostics) => {
                diagnostics.readiness_config(revision, test_mode, values, password)
            }
            None => ReadinessConfig::from_values(revision, test_mode, values, password),
        })
    }
}

/// The error of the PostgreSQL probe and of the configuration read; `Debug` prints its class.
pub enum ProbeError {
    Pool(PoolError),
    Database(deadpool_postgres::tokio_postgres::Error),
}

impl From<deadpool_postgres::tokio_postgres::Error> for ProbeError {
    fn from(error: deadpool_postgres::tokio_postgres::Error) -> Self {
        Self::Database(error)
    }
}

impl fmt::Debug for ProbeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "ProbeError({:?})", postgres_error_class(self))
    }
}

/// The fixed text for a probe or read error's class, never its Display chain.
pub fn postgres_error_class(error: &ProbeError) -> String {
    match error {
        ProbeError::Database(error) => database_error_class(error),
        ProbeError::Pool(error) => pool_error_class(error).to_owned(),
    }
}

pub(crate) fn database_error_class(error: &deadpool_postgres::tokio_postgres::Error) -> String {
    match error.code() {
        Some(code) => format!("SQLSTATE {}", code.code()),
        None if error.is_closed() => "connection closed".into(),
        None => "database error".into(),
    }
}

pub(crate) fn pool_error_class(error: &PoolError) -> &'static str {
    match error {
        PoolError::Unavailable { .. } => "pool unavailable",
        PoolError::RuntimeRoleUnavailable { .. } => "runtime role unavailable",
        PoolError::AcquireTimeout => "pool timeout",
        PoolError::CheckoutCutoff { .. } => "hook cutoff expired",
        _ => "pool error",
    }
}

/// One attempt's probes.
pub trait ReadinessProbes {
    /// `SELECT 1 AS ready` on the serve pool; `Ok(false)` when it returned no row.
    fn postgres(&self) -> impl Future<Output = Result<bool, ProbeError>> + Send;
    /// True when `GET {url}/healthz` answered 200.
    fn qdrant(&self, url: &str) -> impl Future<Output = bool> + Send;
    /// True when FalkorDB accepted the password and answered `RETURN 1`.
    fn falkor(&self, config: &ReadinessConfig, graph: &str) -> impl Future<Output = bool> + Send;
}

/// The probes against the configured services.
pub struct ProductionProbes {
    pool: Arc<Pool>,
}

impl ProductionProbes {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }
}

impl ReadinessProbes for ProductionProbes {
    async fn postgres(&self) -> Result<bool, ProbeError> {
        let client = self.pool.get().await.map_err(ProbeError::Pool)?;
        Ok(client.query_opt("SELECT 1 AS ready", &[]).await?.is_some())
    }

    /// The client is built, used and dropped on the blocking pool; its error is never formatted.
    async fn qdrant(&self, url: &str) -> bool {
        let url = url.to_owned();
        let status = tokio::task::spawn_blocking(move || healthz(&url, PROBE_TIMEOUT)).await;
        matches!(status, Ok(Ok(StatusCode::OK)))
    }

    /// The client's error is dropped unformatted.
    async fn falkor(&self, config: &ReadinessConfig, graph: &str) -> bool {
        let secret = config.falkor_password.as_ref();
        let falkor = FalkorConfig {
            host: config.falkor_host.clone(),
            port: config.falkor_port,
            password: secret.map(|secret| secret.expose().to_owned()),
        };
        let graph = graph.to_owned();
        let answered = tokio::task::spawn_blocking(move || {
            GraphClient::from_config_with_timeouts(&falkor, &graph, PROBE_TIMEOUT, PROBE_TIMEOUT)
                .ok()?
                .query("RETURN 1 AS ok", None)
                .ok()
        })
        .await;
        matches!(answered, Ok(Some(_)))
    }
}

/// Runs readiness with Python's 30 s deadline.
pub async fn run_readiness(
    config: &ReadinessConfig,
    probes: &impl ReadinessProbes,
) -> Result<(), String> {
    run_readiness_with_deadline(config, probes, DEADLINE).await
}

/// Skips for `test_mode`, runs the host, Qdrant and credential pre-checks, then attempts until
/// one passes or `deadline` has passed. The error is sanitized text, as a [`ReadinessFailure`] is.
pub async fn run_readiness_with_deadline(
    config: &ReadinessConfig,
    probes: &impl ReadinessProbes,
    deadline: Duration,
) -> Result<(), String> {
    if config.test_mode {
        return Ok(());
    }
    if !bare_host(&config.falkor_host) {
        return Err(FALKOR_INVALID.to_owned());
    }
    let Some(url) = config.qdrant_url.as_deref() else {
        return Err("Qdrant configuration is missing; run `gobby install`".to_owned());
    };
    let password = config.falkor_password.as_ref();
    if password.is_none_or(RedactedSecret::is_empty) {
        return Err("FalkorDB credentials are missing; run `gobby install`".to_owned());
    }
    let deadline = Instant::now() + deadline;
    loop {
        let Err(message) = attempt(config, url, probes).await else {
            return Ok(());
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(message);
        }
        tokio::time::sleep(remaining.min(RETRY)).await;
        if Instant::now() >= deadline {
            return Err(message);
        }
    }
}

/// One attempt: PostgreSQL, Qdrant, then FalkorDB; the first failure ends it.
async fn attempt(
    config: &ReadinessConfig,
    url: &str,
    probes: &impl ReadinessProbes,
) -> Result<(), String> {
    match probes.postgres().await {
        Ok(true) => {}
        Ok(false) => return Err("Managed PostgreSQL readiness check returned no result".to_owned()),
        Err(error) => return Err(format!("{PG_FAILED}{}", postgres_error_class(&error))),
    }
    if !probes.qdrant(url).await {
        return Err(format!("Qdrant is not healthy at {}", display_url(url)));
    }
    if !probes.falkor(config, &config.graph).await {
        let at = falkor_address(&config.falkor_host, config.falkor_port);
        return Err(format!("FalkorDB authentication or PING failed at {at}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
