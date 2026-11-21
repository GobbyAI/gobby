//! The no-worker form's hub step: connect with Python's retry delays, apply the schema and
//! verify it, and the schema identity checks `gdaemon schema verify` shares with it.
//!
//! A verify refusal is a [`VerifyRefusal`], matched by type. Its public text is fixed, and its
//! detail, which names versions and drift, belongs in the daemon log only.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use deadpool_postgres::tokio_postgres::error::SqlState;
use gobby_core::schema::{SchemaError, SchemaIdentityContract, SchemaRunner, VerificationReport};

/// Python's startup retry delays (`_POSTGRES_STARTUP_RETRY_DELAYS`): five attempts in all.
pub const STARTUP_RETRY_DELAYS: [Duration; 4] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_millis(1000),
    Duration::from_millis(2000),
];

/// The one public text of every verify refusal. It names no version.
pub const VERIFY_REFUSED: &str = "database schema does not match this binary; see the daemon log";

/// A deliberate refusal from [`verify_database_identity`]: the hub's schema is not this binary's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifyRefusal {
    detail: String,
}

impl VerifyRefusal {
    /// The database head differs from the embedded head.
    pub fn version_mismatch(detail: String) -> Self {
        Self { detail }
    }

    /// The heads match, and the receipts, seed rows or catalog differ.
    pub fn drift(detail: String) -> Self {
        Self { detail }
    }

    /// The versions and drift detail, for the daemon log.
    pub fn detail(&self) -> &str {
        &self.detail
    }

    /// The text a pre-auth body may carry.
    pub fn public_reason(&self) -> &'static str {
        // Stub: a `&'static str` cannot borrow the detail, so this answers empty text.
        ""
    }
}

impl std::fmt::Display for VerifyRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Stub: today's text.
        formatter.write_str(&self.detail)
    }
}

impl std::error::Error for VerifyRefusal {}

/// How one failed attempt ends the hub step.
#[derive(Debug)]
pub enum ConnectError {
    /// The hub is unavailable for now; the next delay applies.
    Transient(String),
    /// PostgreSQL refused the credentials (SQLSTATE class 28), carried as the error's class.
    Credential(String),
    /// Verify refused the schema; its detail was logged where it was built.
    Refused(VerifyRefusal),
    /// Any other failure: the start exits nonzero.
    Exit(anyhow::Error),
}

/// What the hub step's connect loop ends with.
#[derive(Debug)]
pub enum HubOutcome<T> {
    Ready(T),
    Refused(VerifyRefusal),
    Exit(anyhow::Error),
}

/// One attempt of the hub step: connect, the ahead check, apply, verify (C-5 steps 4.1.1-4.1.4).
pub trait HubConnector: Send + Sync + 'static {
    type Client: Send + 'static;

    fn connect_and_apply(&self) -> Result<Self::Client, ConnectError>;
}

/// The production connector, on gobby-core's read-write client.
pub struct PgHubConnector {
    database_url: String,
}

impl PgHubConnector {
    pub fn new(database_url: String) -> Self {
        Self { database_url }
    }
}

impl HubConnector for PgHubConnector {
    type Client = postgres::Client;

    fn connect_and_apply(&self) -> Result<Self::Client, ConnectError> {
        // Stub: no attempt is made.
        let _ = &self.database_url;
        Err(ConnectError::Exit(anyhow::anyhow!("unimplemented")))
    }
}

/// A driver error's class for the retry loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorClass {
    Transient,
    Credential,
    Other,
}

/// Classifies a driver error by its SQLSTATE and whether the connection closed.
pub fn classify(code: Option<&SqlState>, closed: bool) -> ErrorClass {
    // Stub.
    let _ = (code, closed);
    ErrorClass::Other
}

/// Classifies an apply error. Only a driver error can be anything but an exit.
pub fn apply_error_class(error: &SchemaError) -> ErrorClass {
    // Stub.
    let _ = error;
    ErrorClass::Transient
}

/// Maps an error from [`verify_database_identity`] to how the attempt ends.
pub fn verify_disposition(error: &anyhow::Error) -> ConnectError {
    // Stub.
    ConnectError::Exit(anyhow::anyhow!("{error:#}"))
}

/// Runs `connector` until it is ready, refused or past the last delay.
pub async fn connect_with_retry<C: HubConnector>(
    connector: Arc<C>,
    delays: &[Duration],
) -> HubOutcome<C::Client> {
    // Stub: no attempt is made.
    let _ = (connector, delays);
    HubOutcome::Exit(anyhow::anyhow!("unimplemented"))
}

/// Whether `gdaemon schema verify` failed for a reason a later start can clear (exit 75).
pub fn transient_schema_failure(error: &anyhow::Error) -> bool {
    if error.is::<SchemaConnectUnavailable>() {
        return true;
    }
    error
        .downcast_ref::<deadpool_postgres::tokio_postgres::Error>()
        .is_some_and(|error| {
            error.is_closed()
                || error.code().is_none_or(|code| {
                    code.code().starts_with("08")
                        || matches!(code.code(), "57P01" | "57P02" | "57P03")
                })
        })
}

/// The schema commands could not connect to the hub.
#[derive(Debug)]
pub struct SchemaConnectUnavailable(pub String);

impl std::fmt::Display for SchemaConnectUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "failed to connect to the Gobby PostgreSQL hub at {}",
            self.0
        )
    }
}

impl std::error::Error for SchemaConnectUnavailable {}

/// Proves the database's schema identity is this binary's.
///
/// A version mismatch, or a verify failure other than a driver error, is a [`VerifyRefusal`].
pub fn verify_database_identity(
    runner: &mut SchemaRunner<'_>,
    allow_uninitialized: bool,
) -> Result<Option<VerificationReport>> {
    let database_version = runner.current_version()?;
    // Pytest sweeps a fresh isolated database before applying its first worker schema.
    // With no receipts there is no database identity yet, so only sweeping may proceed.
    if allow_uninitialized && database_version == 0 {
        return Ok(None);
    }
    let embedded_version = SchemaIdentityContract::embedded().latest_version;
    if database_version != embedded_version {
        return Err(VerifyRefusal::version_mismatch(format!(
            "binary-embedded schema identity v{embedded_version} does not match database schema v{database_version}"
        ))
        .into());
    }
    runner.verify().map(Some).map_err(|error| {
        let detail = format!(
            "binary-embedded schema identity v{embedded_version} does not match database schema v{database_version}: {error}"
        );
        match error {
            SchemaError::Postgres(_) => anyhow::anyhow!(detail),
            _ => VerifyRefusal::drift(detail).into(),
        }
    })
}

#[cfg(test)]
mod tests;
