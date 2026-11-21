//! Native datastore readiness: PostgreSQL, Qdrant and FalkorDB answer before the daemon admits.
//!
//! The configuration is read once from `config_store` on the serve pool, and the FalkorDB password
//! reference is opened through the secret store. The check then runs the three probes in order,
//! retrying a failed attempt every [`RETRY`] until [`DEADLINE`]. Every failure is a fixed text that
//! carries no credential, URL userinfo or URL query.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use deadpool_postgres::tokio_postgres::IsolationLevel;
use gobby_core::config::{
    DaemonServedConfig, FalkorConfig, contains_secret_marker, decode_config_value,
    resolve_falkordb_config, resolve_qdrant_config,
};
use gobby_core::falkor::GraphClient;
use gobby_core::postgres_pool::{Pool, PoolError};
use gobby_core::qdrant::{StatusCode, display_url, healthz};
use gobby_runtime::secrets::SecretStore;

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

const DEFAULT_FALKOR_HOST: &str = "127.0.0.1";
const DEFAULT_GRAPH: &str = "gobby_kg";
const SECRET_REFERENCE_PREFIX: &str = "$secret:";

const SCHEMA_UNREADABLE: &str = "hub schema is missing or unreadable; run gobby start";
const READ_FAILED: &str = "configuration read failed; see the daemon log";
const UNSEAL_FAILED: &str = "FalkorDB credentials could not be opened; run `gobby install`";
const FALKOR_INVALID: &str = "FalkorDB configuration is invalid";
const QDRANT_INVALID: &str = "Qdrant configuration is invalid";
const QDRANT_MISSING: &str = "Qdrant configuration is missing; run `gobby install`";
const FALKOR_MISSING: &str = "FalkorDB credentials are missing; run `gobby install`";

/// A plaintext secret that never reaches a formatted output: `Debug` prints `<redacted>`, and there
/// is no `Display`.
pub struct RedactedSecret(String);

impl RedactedSecret {
    /// Wraps a plaintext.
    pub fn new(plaintext: String) -> Self {
        Self(plaintext)
    }

    /// True when the plaintext is empty.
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
    /// Builds the configuration from the decoded non-secret values and the opened password:
    /// absent keys take Python's defaults, and gcore's FalkorDB and Qdrant resolvers run over
    /// the rest.
    pub fn from_values(
        revision: i64,
        test_mode: bool,
        mut values: BTreeMap<String, String>,
        password: Option<RedactedSecret>,
    ) -> Self {
        values.remove(FALKOR_PASSWORD_KEY);
        values.remove(TEST_MODE_KEY);
        // The resolver gives no FalkorDB config for an absent or unusable host. The presence
        // check refuses a present unusable host before this runs, so here it means absent.
        if !usable(
            FALKOR_HOST_KEY,
            values.get(FALKOR_HOST_KEY).map(String::as_str),
        ) {
            values.insert(FALKOR_HOST_KEY.to_owned(), DEFAULT_FALKOR_HOST.to_owned());
        }
        let graph = values
            .get(FALKOR_GRAPH_KEY)
            .cloned()
            .unwrap_or_else(|| DEFAULT_GRAPH.to_owned());
        let mut source = DaemonServedConfig::new(revision, values);
        let qdrant_url = resolve_qdrant_config(&mut source).and_then(|qdrant| qdrant.url);
        // With a usable host the resolver always answers; port 0 would only fail the probe.
        let (falkor_host, falkor_port) = match resolve_falkordb_config(&mut source) {
            Some(FalkorConfig { host, port, .. }) => (host, port),
            None => (DEFAULT_FALKOR_HOST.to_owned(), 0),
        };
        Self {
            test_mode,
            qdrant_url,
            falkor_host,
            falkor_port,
            falkor_password: password,
            graph,
        }
    }
}

impl fmt::Debug for ReadinessConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReadinessConfig")
            .field("test_mode", &self.test_mode)
            .field("qdrant_url", &self.qdrant_url.as_deref().map(display_url))
            .field("falkor_host", &self.falkor_host)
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

/// Refuses a present FalkorDB host, port or graph name, or a present Qdrant URL, that is blank,
/// null, carries a secret marker or (for the port) does not parse. `values` holds every fetched
/// row's key and decoded value, so a JSON null is a present `None`.
pub fn check_present_values(values: &BTreeMap<String, Option<String>>) -> Result<(), &'static str> {
    for (key, value) in values {
        let refusal = match key.as_str() {
            FALKOR_HOST_KEY | FALKOR_PORT_KEY | FALKOR_GRAPH_KEY => FALKOR_INVALID,
            QDRANT_URL_KEY => QDRANT_INVALID,
            _ => continue,
        };
        if !usable(key, value.as_deref()) {
            tracing::error!("readiness: the configured value of {key} cannot be used");
            return Err(refusal);
        }
    }
    Ok(())
}

/// A present value the resolvers would use as given: not blank, no secret marker, and for the
/// port a `u16`.
fn usable(key: &str, value: Option<&str>) -> bool {
    value.is_some_and(|text| {
        !text.trim().is_empty()
            && !contains_secret_marker(text)
            && (key != FALKOR_PORT_KEY || text.parse::<u16>().is_ok())
    })
}

/// Reads the configuration readiness checks.
pub trait ReadinessConfigReader {
    fn read(&self) -> impl Future<Output = anyhow::Result<ReadinessConfig>> + Send;
}

/// Reads `config_store` on the serve pool and opens the FalkorDB password reference.
pub struct StoredConfigReader {
    pool: Arc<Pool>,
    secrets: SecretStore,
}

impl StoredConfigReader {
    pub fn new(pool: Arc<Pool>, secrets: SecretStore) -> Self {
        Self { pool, secrets }
    }

    /// The revision and the stored rows of [`KEYS`], in one read-only snapshot. The checkout is
    /// released before this returns.
    async fn stored_rows(&self) -> Result<(Option<i64>, BTreeMap<String, String>), ProbeError> {
        let mut client = self.pool.get().await.map_err(ProbeError::Pool)?;
        let transaction = client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await
            .map_err(ProbeError::Database)?;
        let revision = transaction
            .query_opt("SELECT revision FROM config_state WHERE id = true", &[])
            .await
            .map_err(ProbeError::Database)?
            .map(|row| row.try_get::<_, i64>("revision"))
            .transpose()
            .map_err(ProbeError::Database)?;
        let keys: Vec<&str> = KEYS.to_vec();
        let mut rows = BTreeMap::new();
        for row in transaction
            .query(
                "SELECT key, value FROM config_store WHERE key = ANY($1)",
                &[&keys],
            )
            .await
            .map_err(ProbeError::Database)?
        {
            let key: String = row.try_get("key").map_err(ProbeError::Database)?;
            let value: String = row.try_get("value").map_err(ProbeError::Database)?;
            rows.insert(key, value);
        }
        transaction.commit().await.map_err(ProbeError::Database)?;
        Ok((revision, rows))
    }

    /// Opens the stored password reference: Python's refusals for a value that is no reference,
    /// `None` when no secret row holds it, and a fixed text when the secret cannot be opened.
    async fn password(
        &self,
        stored: Option<Option<String>>,
    ) -> anyhow::Result<Option<RedactedSecret>> {
        let Some(decoded) = stored else {
            return Ok(None);
        };
        let Some(name) = decoded
            .as_deref()
            .and_then(|value| value.strip_prefix(SECRET_REFERENCE_PREFIX))
        else {
            return Err(anyhow!(
                "Secret configuration key '{FALKOR_PASSWORD_KEY}' has no reference"
            ));
        };
        if name.is_empty() {
            return Err(anyhow!(
                "Secret configuration key '{FALKOR_PASSWORD_KEY}' has an empty reference"
            ));
        }
        match self.secrets.secret(name).await {
            Ok(plaintext) => Ok(plaintext.map(RedactedSecret::new)),
            Err(error) => {
                tracing::error!(
                    "readiness: FalkorDB password reference could not be opened ({error})"
                );
                Err(anyhow!(UNSEAL_FAILED))
            }
        }
    }
}

impl ReadinessConfigReader for StoredConfigReader {
    async fn read(&self) -> anyhow::Result<ReadinessConfig> {
        let (revision, mut rows) = match self.stored_rows().await {
            Ok(read) => read,
            Err(error) => {
                let class = postgres_error_class(&error);
                tracing::error!("readiness: configuration read failed ({class})");
                let schema = matches!(&error, ProbeError::Database(source)
                    if source.code().is_some_and(|code| code.code().starts_with("42")));
                return Err(anyhow!(if schema {
                    SCHEMA_UNREADABLE
                } else {
                    READ_FAILED
                }));
            }
        };
        let revision =
            revision.ok_or_else(|| anyhow!("Configuration revision state is missing"))?;
        if !(0..=MAX_CONFIG_REVISION).contains(&revision) {
            return Err(anyhow!(
                "Configuration revision is outside the safe domain: {revision}"
            ));
        }
        let test_mode = stored_test_mode(rows.remove(TEST_MODE_KEY).as_deref());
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
        let values = decoded
            .into_iter()
            .filter_map(|(key, value)| value.map(|value| (key, value)))
            .collect();
        Ok(ReadinessConfig::from_values(
            revision, test_mode, values, password,
        ))
    }
}

/// The error of the PostgreSQL probe and of the configuration read. Its `Debug` prints only the
/// fixed class text.
pub enum ProbeError {
    Pool(PoolError),
    Database(deadpool_postgres::tokio_postgres::Error),
}

impl fmt::Debug for ProbeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("ProbeError")
            .field(&postgres_error_class(self))
            .finish()
    }
}

/// The fixed text for a probe or read error's class, never its Display chain.
pub fn postgres_error_class(error: &ProbeError) -> String {
    match error {
        ProbeError::Database(source) => match source.code() {
            Some(code) => format!("SQLSTATE {}", code.code()),
            None if source.is_closed() => "connection closed".to_owned(),
            None => "database error".to_owned(),
        },
        ProbeError::Pool(PoolError::Unavailable { .. }) => "pool unavailable".to_owned(),
        ProbeError::Pool(PoolError::RuntimeRoleUnavailable { .. }) => {
            "runtime role unavailable".to_owned()
        }
        ProbeError::Pool(PoolError::AcquireTimeout) => "pool timeout".to_owned(),
        ProbeError::Pool(_) => "pool error".to_owned(),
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
        let row = client
            .query_opt("SELECT 1 AS ready", &[])
            .await
            .map_err(ProbeError::Database)?;
        Ok(row.is_some())
    }

    async fn qdrant(&self, url: &str) -> bool {
        let url = url.to_owned();
        // The blocking client is built, used and dropped on the blocking pool; its error is
        // dropped unformatted.
        let status = tokio::task::spawn_blocking(move || healthz(&url, PROBE_TIMEOUT)).await;
        matches!(status, Ok(Ok(StatusCode::OK)))
    }

    async fn falkor(&self, config: &ReadinessConfig, graph: &str) -> bool {
        let falkor = FalkorConfig {
            host: config.falkor_host.clone(),
            port: config.falkor_port,
            password: config
                .falkor_password
                .as_ref()
                .map(|secret| secret.expose().to_owned()),
        };
        let graph = graph.to_owned();
        // The client's error is dropped unformatted.
        let answered = tokio::task::spawn_blocking(move || {
            let mut client = GraphClient::from_config_with_timeouts(
                &falkor,
                &graph,
                PROBE_TIMEOUT,
                PROBE_TIMEOUT,
            )
            .ok()?;
            client.query("RETURN 1 AS ok", None).ok()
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

/// Runs readiness: the skip for `test_mode`, the two pre-checks, then attempts until one passes
/// or `deadline` has passed. The error is always one of the fixed texts.
pub async fn run_readiness_with_deadline(
    config: &ReadinessConfig,
    probes: &impl ReadinessProbes,
    deadline: Duration,
) -> Result<(), String> {
    if config.test_mode {
        return Ok(());
    }
    let Some(url) = config.qdrant_url.as_deref() else {
        return Err(QDRANT_MISSING.to_owned());
    };
    if config
        .falkor_password
        .as_ref()
        .is_none_or(RedactedSecret::is_empty)
    {
        return Err(FALKOR_MISSING.to_owned());
    }
    let deadline = tokio::time::Instant::now() + deadline;
    loop {
        let Err(message) = attempt(config, url, probes).await else {
            return Ok(());
        };
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return Err(message);
        }
        tokio::time::sleep(remaining.min(RETRY)).await;
        if tokio::time::Instant::now() >= deadline {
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
        Err(error) => {
            return Err(format!(
                "Managed PostgreSQL readiness check failed: {}",
                postgres_error_class(&error)
            ));
        }
    }
    if !probes.qdrant(url).await {
        return Err(format!("Qdrant is not healthy at {}", display_url(url)));
    }
    if !probes.falkor(config, &config.graph).await {
        return Err(format!(
            "FalkorDB authentication or PING failed at {}:{}",
            config.falkor_host, config.falkor_port
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
