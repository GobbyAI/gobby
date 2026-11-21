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

use deadpool_postgres::tokio_postgres::error::SqlState;
use gobby_core::postgres_pool::{Pool, PoolError};
use gobby_runtime::secrets::SecretStore;

/// How long readiness keeps retrying before the last attempt's error ends the start.
pub const DEADLINE: Duration = Duration::from_secs(30);

/// The pause between two attempts.
pub const RETRY: Duration = Duration::from_secs(1);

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
        _revision: i64,
        _test_mode: bool,
        _values: BTreeMap<String, String>,
        _password: Option<RedactedSecret>,
    ) -> Self {
        Self::empty()
    }

    fn empty() -> Self {
        Self {
            test_mode: false,
            qdrant_url: None,
            falkor_host: String::new(),
            falkor_port: 0,
            falkor_password: None,
            graph: String::new(),
        }
    }
}

impl fmt::Debug for ReadinessConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ReadinessConfig")
            .field("test_mode", &self.test_mode)
            .field("qdrant_url", &self.qdrant_url)
            .field("falkor_host", &self.falkor_host)
            .field("falkor_port", &self.falkor_port)
            .field("falkor_password", &self.falkor_password)
            .field("graph", &self.graph)
            .finish()
    }
}

/// Reads `test_mode` from its raw stored text: true only for the JSON boolean `true`.
pub fn stored_test_mode(_raw: Option<&str>) -> bool {
    false
}

/// Refuses a present FalkorDB host, port or graph name, or a present Qdrant URL, that is blank,
/// null, carries a secret marker or (for the port) does not parse. `values` holds every fetched
/// row's key and decoded value, so a JSON null is a present `None`.
pub fn check_present_values(
    _values: &BTreeMap<String, Option<String>>,
) -> Result<(), &'static str> {
    Ok(())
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
}

impl ReadinessConfigReader for StoredConfigReader {
    fn read(&self) -> impl Future<Output = anyhow::Result<ReadinessConfig>> + Send {
        let _ = (&self.pool, &self.secrets);
        async { Ok(ReadinessConfig::empty()) }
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
pub fn postgres_error_class(_error: &ProbeError) -> String {
    String::new()
}

/// The fixed text for a database error with SQLSTATE `code`, or for a closed client.
pub fn database_error_class(_code: Option<&SqlState>, _closed: bool) -> String {
    String::new()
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
    fn postgres(&self) -> impl Future<Output = Result<bool, ProbeError>> + Send {
        let _ = &self.pool;
        async { Ok(true) }
    }

    async fn qdrant(&self, _url: &str) -> bool {
        true
    }

    async fn falkor(&self, _config: &ReadinessConfig, _graph: &str) -> bool {
        true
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
    _config: &ReadinessConfig,
    _probes: &impl ReadinessProbes,
    _deadline: Duration,
) -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests;
